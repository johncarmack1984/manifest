//! KMS key ownership. A key's ARN reads the same whether AWS or the account manages
//! it, but only customer-managed keys bill ($1/month each). AWS-managed keys always
//! carry a reserved `alias/aws/<service>` alias that customers can't create, so one
//! ListAliases call per account and region sorts most keys. Every other key gets a
//! DescribeKey, because Resource Explorer's index can outlive a deleted key, and a key
//! scheduled for deletion keeps its aliases though it no longer bills.

use std::collections::{BTreeMap, HashMap};

use aws_sdk_kms::error::ProvideErrorMetadata;
use aws_sdk_kms::types::{KeyManagerType, KeyState};

use crate::classify::{classify, classify_owned, Classification};
use crate::registry::Registry;

/// One KMS key that Resource Explorer listed: its ARN and owning stack, if any.
pub struct ListedKey<'a> {
    pub arn: &'a str,
    pub stack: Option<&'a str>,
}

/// What to do with one listed key.
#[derive(Debug)]
pub enum KeyRow {
    /// Show the key under this name, classified like this.
    Show { name: String, class: Classification },
    /// Scheduled for deletion: it no longer bills, and goes away on its own.
    Deleting,
    /// It no longer exists: a stale Resource Explorer record.
    Gone,
}

/// What KMS says about one key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyStatus {
    AwsManaged,
    Customer,
    Deleting,
    Gone,
    /// DescribeKey failed for a reason that says nothing about the key.
    Unknown,
}

/// Resolve listed keys across accounts and regions, all at once. Keys group by the
/// account and region in their ARNs, and `cfg_for` gives an account's credentials.
/// Returns (index into `keys`, row) for each key resolved. An account without
/// credentials, or a region whose ListAliases fails (a role deployed before it was
/// granted), is logged and skipped: its keys keep the AWS-managed default.
pub async fn resolve(
    keys: &[ListedKey<'_>],
    cfg_for: impl Fn(&str) -> Option<aws_config::SdkConfig>,
    reg: &Registry,
) -> Vec<(usize, KeyRow)> {
    let mut groups: BTreeMap<(&str, &str), Vec<usize>> = BTreeMap::new();
    for (i, k) in keys.iter().enumerate() {
        if let Some(place) = place(k.arn) {
            groups.entry(place).or_default().push(i);
        }
    }

    let mut lookups = Vec::new();
    for ((account, region), idx) in groups {
        let Some(cfg) = cfg_for(account) else {
            tracing::warn!(
                "no credentials for account {account}; its KMS keys in {region} stay AWS-managed"
            );
            continue;
        };
        let kms = aws_sdk_kms::Client::from_conf(
            aws_sdk_kms::config::Builder::from(&cfg)
                .region(aws_sdk_kms::config::Region::new(region.to_string()))
                .build(),
        );
        lookups.push(async move {
            let ids: Vec<(&str, Option<&str>)> = idx
                .iter()
                .map(|&i| (key_id(keys[i].arn), keys[i].stack))
                .collect();
            let rows: Vec<(usize, KeyRow)> = match resolve_region(&kms, &ids, reg).await {
                Ok(rows) => idx.into_iter().zip(rows).collect(),
                Err(e) => {
                    tracing::warn!(
                        "kms:ListAliases failed in {account}/{region} ({e}); its keys stay AWS-managed"
                    );
                    Vec::new()
                }
            };
            rows
        });
    }
    futures::future::join_all(lookups)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// The (account, region) in a KMS key ARN: `arn:aws:kms:<region>:<account>:key/<id>`.
fn place(arn: &str) -> Option<(&str, &str)> {
    let mut parts = arn.split(':');
    let region = parts.nth(3)?;
    let account = parts.next()?;
    Some((account, region))
}

/// The key id at the end of a KMS key ARN.
fn key_id(arn: &str) -> &str {
    arn.rsplit('/').next().unwrap_or(arn)
}

/// Resolve one account and region's keys, each given as (key id, owning stack), into
/// one [`KeyRow`] per key, in order.
async fn resolve_region(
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
/// a DescribeKey.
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
            if e.code() == Some("AccessDeniedException") {
                // A key policy that shuts us out still belongs to a live key, and every
                // AWS-managed key carries its alias, so this one is the account's own.
                KeyStatus::Customer
            } else {
                // Throttling or a timeout says nothing about the key: keep the default.
                tracing::warn!("kms:DescribeKey {key_id} failed ({e}); it stays AWS-managed");
                KeyStatus::Unknown
            }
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
/// AWS-managed key shows its `aws/<service>` alias and stays AWS-managed, as does a
/// key whose status is unknown. A customer-managed key shows its first alias (or its
/// id when it has none) and classifies like any other resource: by owning stack, then
/// name, else unclaimed.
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
    let first = aliases
        .get(key_id)
        .and_then(|v| v.first())
        .map(String::as_str);
    match status {
        KeyStatus::Gone => KeyRow::Gone,
        KeyStatus::Deleting => KeyRow::Deleting,
        KeyStatus::Customer => {
            let name = shown(first);
            let class = classify_owned(&name, "kms:key", stack, reg);
            KeyRow::Show { name, class }
        }
        KeyStatus::AwsManaged | KeyStatus::Unknown => {
            let name = shown(aws_alias(key_id, aliases).or(first));
            let class = classify(&name, "kms:key", "kms", stack, reg);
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
            other => panic!("expected the key to be shown, got {other:?}"),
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
    fn gone_and_deleting_keys_are_told_apart() {
        // A deleted key Resource Explorer still lists, and a key scheduled for deletion
        // that keeps its alias: neither bills, and callers report them differently.
        let a = aliases(&[("k5", "alias/orrery-old")]);
        let gone = key_row("k5", &a, KeyStatus::Gone, None, &registry());
        let deleting = key_row("k5", &a, KeyStatus::Deleting, None, &registry());
        assert!(matches!(gone, KeyRow::Gone));
        assert!(matches!(deleting, KeyRow::Deleting));
    }

    #[test]
    fn unknown_status_keeps_the_aws_managed_default() {
        // A throttled or timed-out DescribeKey must not turn a stale record into a
        // billing customer key.
        let a = aliases(&[("k6", "alias/orrery-maybe")]);
        let (name, c) = shown(key_row("k6", &a, KeyStatus::Unknown, None, &registry()));
        assert_eq!(name, "orrery-maybe");
        assert_eq!(c.category, Category::AwsManaged);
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

    #[test]
    fn arns_give_account_region_and_key_id() {
        let arn = "arn:aws:kms:us-west-1:735853783919:key/4965c82e-e013-40bd-a266-96549b0a9c5a";
        assert_eq!(place(arn), Some(("735853783919", "us-west-1")));
        assert_eq!(key_id(arn), "4965c82e-e013-40bd-a266-96549b0a9c5a");
        assert_eq!(place("not-an-arn"), None);
    }
}
