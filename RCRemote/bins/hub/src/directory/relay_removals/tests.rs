use super::*;
use crate::relay_updates::catalog::{Asset, Catalog};
use crate::store::{relay_revocation, QueueError, Store};
use crate::{load_nodes, Config};
use rcremote::relay_update::{RelayPlatform, RelayUpdateRequest};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

const OLD: &str = "11111111111111111111111111111111";
const OTHER: &str = "22222222222222222222222222222222";
const NEW: &str = "33333333333333333333333333333333";

struct Fixture {
    root: PathBuf,
    config: Config,
}

fn node(id: &str, port: u32, key_file: &str) -> Value {
    json!({
        "id": id, "address": format!("127.0.0.1:{port}"), "key_file": key_file,
        "region": "CN-SH", "country": "CN", "city": "Shanghai", "capacity": 4,
        "ingress_mbps": 200, "egress_mbps": 200, "allow_updates": true
    })
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("rcrhub-removals-{}", random_secret()));
        fs::create_dir(&root).unwrap();
        for (name, key) in [("old.key", OLD), ("other.key", OTHER), ("new.key", NEW)] {
            fs::write(root.join(name), key).unwrap();
        }
        let config = serde_json::from_value(json!({
            "listen": "127.0.0.1:9100", "github_client_id": "test", "database": "hub.sqlite",
            "allow_any_github_user": true, "max_session_mbps": 150,
            "relays": [node("old", 9101, "old.key"), node("other", 9102, "other.key")]
        }))
        .unwrap();
        Self { root, config }
    }

    fn database(&self) -> PathBuf {
        self.root.join(&self.config.database)
    }

    fn open(&self) -> Directory {
        let store = Store::open(&self.database()).unwrap();
        let mut nodes = load_nodes(
            &self.root,
            &self.config,
            &store.relay_revocations().unwrap(),
        )
        .unwrap();
        for node in &mut nodes {
            node.health = Some(rcremote::relay::ManagedHealth {
                capacity: 4,
                active: 0,
                waiting: 0,
                version: "1.8.11".into(),
            });
        }
        let mut directory = Directory::new(store, nodes, vec![], true, 150_000, Default::default());
        directory.load_relay_overrides().unwrap();
        directory.load_relay_removals().unwrap();
        directory
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn confirmation_expires_is_bound_to_node_and_cannot_be_reused_after_failure() {
    let fixture = Fixture::new();
    let mut directory = fixture.open();
    let now = Instant::now();
    for (node, key) in [("old", OLD), ("other", OTHER)] {
        assert_eq!(
            directory
                .relay_removal(node, key, RemovalAction::Poll, now)
                .unwrap(),
            None
        );
    }
    let first = directory.prepare_relay_removal("old", now).unwrap();
    assert!(matches!(
        directory.queue_relay_removal("other", &first, now, "admin"),
        Err(RemovalError::Confirmation)
    ));
    assert!(matches!(
        directory.queue_relay_removal("old", &first, now + POLL_FRESHNESS, "admin"),
        Err(RemovalError::NotReady)
    ));
    let expired = now + CONFIRMATION_LIFETIME;
    directory
        .relay_removal("old", OLD, RemovalAction::Poll, expired)
        .unwrap();
    assert!(matches!(
        directory.queue_relay_removal("old", &first, expired, "admin"),
        Err(RemovalError::Confirmation)
    ));
    let confirmation = directory.prepare_relay_removal("old", expired).unwrap();
    directory
        .queue_relay_removal("old", &confirmation, expired, "admin")
        .unwrap();
    let job = directory
        .relay_removal("old", OLD, RemovalAction::Poll, expired)
        .unwrap()
        .unwrap();
    for _ in 0..2 {
        let action = RemovalAction::Failed {
            job: job.clone(),
            detail: "hook could not start".into(),
        };
        assert_eq!(
            directory
                .relay_removal("old", OLD, action, expired)
                .unwrap(),
            None
        );
    }
    let status = serde_json::to_value(directory.node_status()).unwrap();
    assert_eq!(status[0]["removal_state"], "failed");
    assert_eq!(status[0]["removal_detail"], "hook could not start");
    assert_eq!(status[0]["accepting"], true);
    assert!(matches!(
        directory.queue_relay_removal("old", &confirmation, expired, "admin"),
        Err(RemovalError::Confirmation)
    ));
    let retry = directory.prepare_relay_removal("old", expired).unwrap();
    directory
        .queue_relay_removal("old", &retry, expired, "admin")
        .unwrap();
    let action = RemovalAction::Claim { job };
    assert!(matches!(
        directory.relay_removal("old", OLD, action, expired),
        Err(RemovalError::WrongJob)
    ));
    drop(directory);
}

fn poll_update(
    store: &mut Store,
    node: &str,
    key: &str,
) -> Option<rcremote::relay_update::RelayUpdateCommand> {
    store
        .poll_relay_update(
            node,
            &relay_revocation(node, key),
            RelayUpdateRequest {
                version: "1.8.11".into(),
                platform: RelayPlatform::LinuxX64,
                report: None,
            },
            [1, 8, 11],
        )
        .unwrap()
}

#[test]
fn jobs_and_receipts_survive_restart_purging_only_the_removed_credential() {
    let now = Instant::now();
    let mut fixture = Fixture::new();
    let database = fixture.database();
    let credential = relay_revocation("old", OLD);
    let catalog = Catalog {
        version: "1.8.12".into(),
        version_parts: [1, 8, 12],
        assets: [(
            RelayPlatform::LinuxX64.asset(),
            Asset {
                sha256: "a".repeat(64),
                size: 1024,
            },
        )]
        .into(),
    };
    {
        let mut directory = fixture.open();
        for (node, key) in [("old", OLD), ("other", OTHER)] {
            assert!(poll_update(&mut directory.store, node, key).is_none());
            directory
                .store
                .queue_relay_update(node, &relay_revocation(node, key), &catalog)
                .unwrap();
            directory
                .patch_relay(
                    node,
                    serde_json::from_value(json!({"capacity": 2})).unwrap(),
                    "admin",
                )
                .unwrap();
        }
        directory
            .store
            .enroll("device", 7, "member", "test")
            .unwrap();
        directory
            .relay_removal("old", OLD, RemovalAction::Poll, now)
            .unwrap();
        let confirmation = directory.prepare_relay_removal("old", now).unwrap();
        directory
            .queue_relay_removal("old", &confirmation, now, "admin")
            .unwrap();
        let updates = serde_json::to_value(directory.store.relay_updates().unwrap()).unwrap();
        assert_eq!(updates[0]["state"], "cancelled");
        assert_eq!(updates[1]["state"], "queued");
    }

    let job = {
        let mut directory = fixture.open();
        let status = serde_json::to_value(directory.node_status()).unwrap();
        assert_eq!(status[0]["removal_ready"], false);
        assert_eq!(status[0]["removal_state"], "queued");
        assert_eq!(status[0]["accepting"], false);
        let mut cli = Store::open(&database).unwrap();
        assert!(matches!(
            cli.check_relay_update_target("old", &credential, [1, 8, 12]),
            Err(QueueError::Removing)
        ));
        assert!(matches!(
            cli.queue_relay_update("old", &credential, &catalog),
            Err(QueueError::Removing)
        ));
        assert!(matches!(
            cli.cancel_relay_update("old", &credential),
            Err(QueueError::Removing)
        ));
        assert!(poll_update(&mut directory.store, "old", OLD).is_none());
        let job = directory
            .relay_removal("old", OLD, RemovalAction::Poll, now)
            .unwrap()
            .unwrap();
        let claim = RemovalAction::Claim { job: job.clone() };
        assert_eq!(
            directory.relay_removal("old", OLD, claim, now).unwrap(),
            Some(job.clone())
        );
        job
    };
    let completed = || RemovalAction::Completed { job: job.clone() };
    {
        let mut directory = fixture.open();
        assert_eq!(
            serde_json::to_value(directory.node_status()).unwrap()[0]["removal_state"],
            "cleaning"
        );
        assert_eq!(
            directory
                .relay_removal("old", OLD, completed(), now)
                .unwrap(),
            None
        );
        assert!(directory.store.relay_override("old").unwrap().is_none());
        assert!(directory.store.relay_override("other").unwrap().is_some());
        let audit = directory.store.recent_audit().unwrap();
        assert_eq!(audit.len(), 2);
        assert!(audit.iter().all(|event| event["node"] != "old"));
        assert!(audit.iter().any(|event| event["node"] == "other"));
        assert!(directory.store.user(&token_hash("test")).unwrap().is_some());
        assert!(poll_update(&mut directory.store, "other", OTHER).is_some());
    }

    let revoked = Store::read_relay_revocations(&database).unwrap();
    assert_eq!(revoked, [credential].into());
    assert_eq!(
        load_nodes(&fixture.root, &fixture.config, &revoked)
            .unwrap()
            .len(),
        1
    );
    fixture
        .config
        .relays
        .push(serde_json::from_value(node("old", 9101, "new.key")).unwrap());
    let mut directory = fixture.open();
    assert_eq!(directory.nodes.len(), 2);
    assert_eq!(
        directory
            .relay_removal("old", OLD, completed(), now)
            .unwrap(),
        None
    );
    assert!(matches!(
        directory.relay_removal("old", OLD, RemovalAction::Poll, now),
        Err(RemovalError::Unauthorized)
    ));
    assert!(matches!(
        directory.relay_removal("old", NEW, completed(), now),
        Err(RemovalError::WrongJob)
    ));
    assert_eq!(
        directory
            .relay_removal("old", NEW, RemovalAction::Poll, now)
            .unwrap(),
        None
    );
    assert!(poll_update(&mut directory.store, "old", NEW).is_none());
    directory
        .store
        .queue_relay_update("old", &relay_revocation("old", NEW), &catalog)
        .unwrap();
    assert!(matches!(
        directory
            .store
            .queue_relay_update("old", &credential, &catalog),
        Err(QueueError::Removing)
    ));
    drop(directory);
}
