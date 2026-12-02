//! KMS key ownership. A key's ARN reads the same whether AWS or the account manages
//! it, but only customer-managed keys bill ($1/month each). AWS-managed keys always
//! carry a reserved `alias/aws/<service>` alias that customers can't create, so one
//! ListAliases call per account and region sorts most keys. Every other key gets a
//! DescribeKey, because Resource Explorer's index can outlive a deleted key, and a key
//! scheduled for deletion keeps its aliases though it no longer bills.

use std::collections::HashMap;

use aws_sdk_kms::types::{KeyManagerType, KeyState};

use crate::classify::{classify, classify_owned, Classification};
use crate::registry::Registry;

/// What to do with one KMS key that Resource Explorer listed.
#[derive(Debug)]
pub enum KeyRow {
    /// Show the key under this name, classified like this.
    Show { name: String, class: Classification },
    /// Leave the key out: it no longer exists (a stale index record), or it's
    /// scheduled for deletion, so it no longer bills and goes away on its own.
    Hide,
}

/// What KMS says about one key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyStatus {
    AwsManaged,
    Customer,
    /// Scheduled for deletion.
    Deleting,
    /// DescribeKey can't find it.
    Gone,
}

/// Resolve the KMS keys Resource Explorer listed in one account and region, each
/// given as (key id, owning stack), into one [`KeyRow`] per key, in order. Errs only
/// when ListAliases fails (a role deployed before it was granted); the caller then
/// keeps the AWS-managed default for that region's keys.
pub async fn resolve_keys(
    kms: &aws_sdk_kms::Client,
    keys: &[(&str, Option<&str>)],
    reg: &Registry,
) -> Result<Vec<KeyRow>, Box<aws_sdk_kms::Error>> {
    let aliases = key_aliases(kms).await?;
    let statuses =
        futures::future::join_all(keys.iter().map(|(id, _)| key_status(kms, id, &aliases))).await;
    Ok(keys
        .iter()
        .zip(statuses)
        .map(|((id, stack), status)| key_row(id, &aliases, status, *stack, reg))
        .collect())
}

/// Every aliased key in one account and region: key id -> its alias names, sorted.
async fn key_aliases(
    kms: &aws_sdk_kms::Client,
) -> Result<HashMap<String, Vec<String>>, Box<aws_sdk_kms::Error>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    let mut pages = kms.list_aliases().into_paginator().send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(|e| Box::new(aws_sdk_kms::Error::from(e)))?;
        for a in page.aliases() {
            if let (Some(name), Some(key)) = (a.alias_name(), a.target_key_id()) {
                out.entry(key.to_string())
                    .or_default()
                    .push(name.to_string());
            }
        }
    }
    for names in out.values_mut() {
        names.sort();
    }
    Ok(out)
}

/// A key with an `alias/aws/` alias is AWS-managed without asking. Any other key gets
/// a DescribeKey; one whose key policy won't let us describe it is taken as a live
/// customer-managed key, since every AWS-managed key carries its alias.
async fn key_status(
    kms: &aws_sdk_kms::Client,
    key_id: &str,
    aliases: &HashMap<String, Vec<String>>,
) -> KeyStatus {
    if aws_alias(key_id, aliases).is_some() {
        return KeyStatus::AwsManaged;
    }
    match kms.describe_key().key_id(key_id).send().await {
        Ok(out) => {
            let meta = out.key_metadata();
            status_of(
                meta.and_then(|m| m.key_manager()),
                meta.and_then(|m| m.key_state()),
            )
        }
        Err(e)
            if e.as_service_error()
                .is_some_and(|se| se.is_not_found_exception()) =>
        {
            KeyStatus::Gone
        }
        Err(e) => {
            let e = aws_sdk_kms::Error::from(e);
            tracing::warn!("kms:DescribeKey {key_id} failed ({e}); taking it as customer-managed");
            KeyStatus::Customer
        }
    }
}

/// DescribeKey's manager and state as a [`KeyStatus`]. A disabled key still bills, so
/// only a pending deletion sets it apart from a live customer-managed key.
fn status_of(manager: Option<&KeyManagerType>, state: Option<&KeyState>) -> KeyStatus {
    if matches!(
        state,
        Some(KeyState::PendingDeletion | KeyState::PendingReplicaDeletion)
    ) {
        KeyStatus::Deleting
    } else if manager == Some(&KeyManagerType::Aws) {
        KeyStatus::AwsManaged
    } else {
        KeyStatus::Customer
    }
}

/// The key's reserved `alias/aws/<service>` alias, if AWS manages it.
fn aws_alias<'a>(key_id: &str, aliases: &'a HashMap<String, Vec<String>>) -> Option<&'a str> {
    aliases
        .get(key_id)?
        .iter()
        .map(String::as_str)
        .find(|n| n.starts_with("alias/aws/"))
}

/// The row for one key, given its region's aliases and what KMS says about it. An
/// AWS-managed key shows its `aws/<service>` alias and stays AWS-managed. A
/// customer-managed key shows its first alias (or its id when it has none) and
/// classifies like any other resource: by owning stack, then name, else unclaimed.
fn key_row(
    key_id: &str,
    aliases: &HashMap<String, Vec<String>>,
    status: KeyStatus,
    stack: Option<&str>,
    reg: &Registry,
) -> KeyRow {
    let shown = |alias: Option<&str>| {
        alias.map_or_else(
            || key_id.to_string(),
            |a| a.trim_start_matches("alias/").to_string(),
        )
    };
    match status {
        KeyStatus::Gone | KeyStatus::Deleting => KeyRow::Hide,
        KeyStatus::AwsManaged => {
            let name = shown(aws_alias(key_id, aliases));
            let class = classify(&name, "kms:key", "kms", stack, reg);
            KeyRow::Show { name, class }
        }
        KeyStatus::Customer => {
            let first = aliases.get(key_id).and_then(|v| v.first());
            let name = shown(first.map(String::as_str));
            let class = classify_owned(&name, "kms:key", stack, reg);
            KeyRow::Show { name, class }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::Category;

    fn registry() -> Registry {
        toml::from_str(
            r#"
            [[project]]
            repo = "orrery"
            patterns = ["orrery"]
            "#,
        )
        .unwrap()
    }

    fn aliases(pairs: &[(&str, &str)]) -> HashMap<String, Vec<String>> {
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        for (key, alias) in pairs {
            out.entry((*key).to_string())
                .or_default()
                .push((*alias).to_string());
        }
        out
    }

    fn shown(row: KeyRow) -> (String, Classification) {
        match row {
            KeyRow::Show { name, class } => (name, class),
            KeyRow::Hide => panic!("expected the key to be shown"),
        }
    }

    #[test]
    fn aws_managed_key_keeps_its_service_alias() {
        let a = aliases(&[("k1", "alias/aws/ebs")]);
        let (name, c) = shown(key_row("k1", &a, KeyStatus::AwsManaged, None, &registry()));
        assert_eq!(name, "aws/ebs");
        assert_eq!(c.category, Category::AwsManaged);
    }

    #[test]
    fn customer_key_without_alias_is_unclaimed() {
        let row = key_row(
            "4965c82e",
            &aliases(&[]),
            KeyStatus::Customer,
            None,
            &registry(),
        );
        let (name, c) = shown(row);
        assert_eq!(name, "4965c82e");
        assert_eq!(c.category, Category::Unclaimed);
        assert!(!c.protected);
    }

    #[test]
    fn customer_key_classifies_by_alias_then_stack() {
        let a = aliases(&[("k2", "alias/orrery-archive")]);
        let (name, c) = shown(key_row("k2", &a, KeyStatus::Customer, None, &registry()));
        assert_eq!(name, "orrery-archive");
        assert_eq!(
            (c.category, c.app.as_deref()),
            (Category::App, Some("orrery"))
        );

        let stack = Some("OrreryApiStack");
        let row = key_row("k3", &aliases(&[]), KeyStatus::Customer, stack, &registry());
        let (name, c) = shown(row);
        assert_eq!(name, "k3");
        assert_eq!(
            (c.category, c.app.as_deref()),
            (Category::App, Some("orrery"))
        );
    }

    #[test]
    fn names_that_read_like_plumbing_still_classify_as_owned() {
        // classify() would file a "default…" name as AWS-managed; a key KMS says is
        // customer-managed is the account's own regardless of what it's called.
        let a = aliases(&[("k4", "alias/default-signing")]);
        let (_, c) = shown(key_row("k4", &a, KeyStatus::Customer, None, &registry()));
        assert_eq!(c.category, Category::Unclaimed);
    }

    #[test]
    fn gone_and_deleting_keys_are_hidden() {
        // A deleted key Resource Explorer still lists, and a key scheduled for deletion
        // that keeps its alias: neither bills, so neither is flagged.
        let a = aliases(&[("k5", "alias/orrery-old")]);
        for status in [KeyStatus::Gone, KeyStatus::Deleting] {
            assert!(matches!(
                key_row("k5", &a, status, None, &registry()),
                KeyRow::Hide
            ));
        }
    }

    #[test]
    fn describe_key_states_map_to_statuses() {
        use KeyManagerType::{Aws, Customer};
        let cases = [
            (Some(Customer), Some(KeyState::Enabled), KeyStatus::Customer),
            // Disabled keys still bill.
            (
                Some(Customer),
                Some(KeyState::Disabled),
                KeyStatus::Customer,
            ),
            (
                Some(Customer),
                Some(KeyState::PendingDeletion),
                KeyStatus::Deleting,
            ),
            (
                Some(Customer),
                Some(KeyState::PendingReplicaDeletion),
                KeyStatus::Deleting,
            ),
            (Some(Aws), Some(KeyState::Enabled), KeyStatus::AwsManaged),
            (None, None, KeyStatus::Customer),
        ];
        for (manager, state, want) in cases {
            assert_eq!(
                status_of(manager.as_ref(), state.as_ref()),
                want,
                "{manager:?} {state:?}"
            );
        }
    }
}
