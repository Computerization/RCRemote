use super::policy::{AccountPolicy, Scheduling};
use super::{AdminPolicy, Directory, RelayPolicy};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PolicyPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    admission_percent: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    headroom_percent: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vip_github_users: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    presets_kbps: Option<Vec<u32>>,
}

#[derive(Debug)]
pub(crate) enum PolicyPatchError {
    SelfVipGrant,
    Invalid(String),
    Database(rusqlite::Error),
}

impl Directory {
    /// Load after creating the directory and before serving requests.
    pub(crate) fn load_policy_override(&mut self) -> Result<(), String> {
        if let Some(patch) = self
            .store
            .policy_override()
            .map_err(|error| format!("无法读取中继策略覆盖 / {error}"))?
        {
            self.relay_policy = patch
                .apply_to(&self.relay_policy, self.max_session_kbps)
                .map_err(|error| format!("中继策略覆盖无效 / {error}"))?;
        }
        Ok(())
    }

    /// The caller must have authenticated the organization administrator.
    pub(crate) fn patch_policy(
        &mut self,
        patch: PolicyPatch,
        account: Option<u64>,
        actor: &str,
    ) -> Result<AdminPolicy, PolicyPatchError> {
        if patch.is_empty() {
            return Err(PolicyPatchError::Invalid("请选择需要修改的中继策略".into()));
        }
        let policy = patch
            .apply_to(&self.relay_policy, self.max_session_kbps)
            .map_err(PolicyPatchError::Invalid)?;
        if account.is_some_and(|id| {
            policy.accounts.vip_github_users.contains(&id)
                && !self.relay_policy.accounts.vip_github_users.contains(&id)
        }) {
            return Err(PolicyPatchError::SelfVipGrant);
        }
        self.store
            .save_policy_override(&patch, actor)
            .map_err(PolicyPatchError::Database)?;
        self.relay_policy = policy;
        Ok(self.admin_policy())
    }

    pub(crate) fn policy_presets_kbps(&self) -> &[u32] {
        &self.relay_policy.accounts.presets_kbps
    }
}

impl PolicyPatch {
    pub(super) fn with_vips(ids: &std::collections::HashSet<u64>) -> Self {
        let mut ids: Vec<_> = ids.iter().copied().collect();
        ids.sort_unstable();
        Self {
            vip_github_users: Some(ids.into_iter().map(|id| id.to_string()).collect()),
            admission_percent: None,
            headroom_percent: None,
            presets_kbps: None,
        }
    }

    fn is_empty(&self) -> bool {
        self.admission_percent.is_none()
            && self.headroom_percent.is_none()
            && self.vip_github_users.is_none()
            && self.presets_kbps.is_none()
    }

    fn apply_to(
        &self,
        current: &RelayPolicy,
        max_session_kbps: u32,
    ) -> Result<RelayPolicy, String> {
        let vip_github_users = match &self.vip_github_users {
            Some(ids) => ids
                .iter()
                .map(|id| {
                    id.parse::<u64>()
                        .ok()
                        .filter(|value| *value > 0 && id.bytes().all(|byte| byte.is_ascii_digit()))
                        .ok_or_else(|| "VIP 名单须使用正十进制 GitHub ID 字符串".to_string())
                })
                .collect::<Result<_, _>>()?,
            None => current.accounts.vip_github_users.clone(),
        };
        let policy = RelayPolicy {
            scheduling: Scheduling {
                admission_percent: self
                    .admission_percent
                    .unwrap_or(current.scheduling.admission_percent),
                headroom_percent: self
                    .headroom_percent
                    .unwrap_or(current.scheduling.headroom_percent),
                ..current.scheduling
            },
            accounts: AccountPolicy {
                vip_github_users,
                presets_kbps: self
                    .presets_kbps
                    .clone()
                    .unwrap_or_else(|| current.accounts.presets_kbps.clone()),
                owner_github_user: current.accounts.owner_github_user,
            },
            media: current.media.clone(),
        };
        policy.validate(max_session_kbps)?;
        Ok(policy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directory::{Node, State};
    use crate::store::{token_hash, Store};
    use rcremote::hub::{ConnectRequest, ConnectionMethod, SyncRequest};
    use rcremote::relay::{random_secret, ManagedHealth};
    use serde_json::{json, Value};
    use std::path::Path;
    use std::time::Instant;

    fn patch(value: Value) -> PolicyPatch {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn sparse_policy_and_audit_survive_restart_with_static_caps_and_owner() {
        let database =
            std::env::temp_dir().join(format!("rcrhub-policy-{}.sqlite", random_secret()));
        let open = |member_ceiling, owner| {
            let mut policy = RelayPolicy::default();
            policy.accounts.owner_github_user = Some(owner);
            Directory::new(
                Store::open(&database).unwrap(),
                vec![],
                vec![],
                true,
                member_ceiling,
                policy,
            )
        };
        {
            let mut directory = open(24_000, 42);
            directory.load_policy_override().unwrap();
            assert_eq!(
                directory.policy_presets_kbps(),
                &[100_000, 30_000, 20_000, 10_000]
            );
            directory
                .patch_policy(patch(json!({
                    "admission_percent": 81,
                    "vip_github_users": ["9007199254740993"]
                })), None, "admin")
                .unwrap();
            directory
                .patch_policy(patch(json!({"presets_kbps": [80_000, 15_000]})), None, "admin")
                .unwrap();
            for invalid in [
                json!({}),
                json!({"headroom_percent":101}),
                json!({"vip_github_users":["0"]}),
            ] {
                assert!(matches!(
                    directory.patch_policy(patch(invalid), None, "admin"),
                    Err(PolicyPatchError::Invalid(_))
                ));
            }
            for forbidden in [
                "owner_github_user",
                "max_session_mbps",
                "member_max_mbps",
                "vip_max_mbps",
            ] {
                assert!(serde_json::from_value::<PolicyPatch>(json!({(forbidden): 30})).is_err());
            }
            assert!(
                serde_json::from_value::<PolicyPatch>(json!({"vip_github_users": [123]})).is_err()
            );
        }
        {
            let mut directory = open(18_000, 43);
            directory.relay_policy.scheduling.headroom_percent = 25;
            directory.load_policy_override().unwrap();
            assert_eq!(
                serde_json::to_value(directory.admin_policy()).unwrap(),
                json!({
                    "admission_percent": 81,
                    "headroom_percent": 25,
                    "member_max_kbps": 18_000,
                    "vip_max_kbps": 100_000,
                    "owner_github_user": "43",
                    "vip_github_users": ["9007199254740993"]
                })
            );
            assert_eq!(directory.policy_presets_kbps(), &[80_000, 15_000]);
            let audit = directory.store.recent_audit().unwrap();
            assert_eq!(audit.len(), 2);
            assert!(audit.iter().all(
                |entry| entry["action"] == "relay_policy_updated" && entry["actor"] == "admin"
            ));
            directory
                .patch_policy(patch(json!({"vip_github_users": []})), None, "admin")
                .unwrap();
        }
        let mut directory = open(18_000, 43);
        directory.load_policy_override().unwrap();
        assert!(directory.relay_policy.accounts.vip_github_users.is_empty());
        drop(directory);
        std::fs::remove_file(database).unwrap();
    }

    #[test]
    fn hot_policy_applies_only_to_new_reservations() {
        let node = Node {
            config: serde_json::from_value(json!({
                "id": "test-relay", "address": "relay.example.org:9100", "region": "CN-EAST",
                "country": "CN", "city": "上海", "key_file": "unused", "capacity": 4,
                "ingress_mbps": 100, "egress_mbps": 100
            }))
            .unwrap(),
            root_key: random_secret(),
            health: Some(ManagedHealth {
                capacity: 4,
                active: 0,
                waiting: 0,
                version: "test".into(),
            }),
        };
        let mut directory = Directory::new(
            Store::open(Path::new(":memory:")).unwrap(),
            vec![node],
            vec![],
            true,
            30_000,
            RelayPolicy::default(),
        );
        let now = Instant::now();
        let mut enroll = |can_host| {
            let token = directory.authorize(42, "test").unwrap().unwrap();
            directory
                .sync(
                    &token,
                    SyncRequest {
                        can_host,
                        protocol: rcremote::quic::VERSION,
                        ..Default::default()
                    },
                    now,
                    |_| true,
                )
                .unwrap();
            directory
                .store
                .user(&token_hash(&token))
                .unwrap()
                .unwrap()
                .id
        };
        let controller = enroll(false);
        let first = enroll(true);
        let second = enroll(true);
        let reserve = |directory: &mut Directory, host: &str, bitrate_kbps| {
            let request = ConnectRequest {
                target: host.into(),
                target_epoch: None,
                public_key: [1; 32],
                bitrate_kbps,
                relay_only: true,
                connection_method: ConnectionMethod::Relay,
                relay_node: Some("test-relay".into()),
            };
            directory.allocate(&controller, host.into(), request, vec![], now);
        };
        reserve(&mut directory, &first, 20_000);
        directory.links[0].state = State::Active;
        let active_id = directory.links[0].offer.id.clone();
        assert_eq!(directory.reserved("test-relay"), (1, 24_000));

        directory
            .patch_policy(patch(
                json!({"admission_percent": 30, "headroom_percent": 50}),
            ), None, "admin")
            .unwrap();
        reserve(&mut directory, &second, 10_000);
        assert_eq!(directory.reserved("test-relay"), (1, 24_000));

        directory
            .patch_policy(patch(json!({"admission_percent": 50})), None, "admin")
            .unwrap();
        reserve(&mut directory, &second, 10_000);
        assert_eq!(directory.reserved("test-relay"), (2, 39_000));
        assert_eq!(directory.links[0].offer.id, active_id);
        assert!(directory.links[0].state == State::Active);
        assert_eq!(directory.links[0].offer.bitrate_kbps, 20_000);
    }
}
