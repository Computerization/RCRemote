use super::*;
use crate::directory::{Directory, RelayPolicy};
use crate::store::token_hash;
use serde_json::json;
use std::time::Instant;

#[test]
fn backfills_legacy_devices_and_keeps_account_controls_across_restart() {
    const ACCOUNT: u64 = 9_007_199_254_740_993;
    let temp = std::env::temp_dir().join(format!(
        "rcrhub-accounts-{}",
        rcremote::relay::random_secret()
    ));
    std::fs::create_dir(&temp).unwrap();
    let database = temp.join("hub.sqlite");
    let old_token = token_hash("old-token");
    let current_token = token_hash("current-token");
    let filter = PageFilter {
        page: 1,
        page_size: 50,
        offset: 0,
        search: ACCOUNT.to_string(),
        role: None,
    };
    let make_directory = || {
        Directory::new(
            Store::open(&database).unwrap(),
            vec![],
            vec![],
            true,
            30_000,
            RelayPolicy::default(),
        )
    };
    {
        let db = Connection::open(&database).unwrap();
        db.execute_batch(
            "CREATE TABLE devices (
                id TEXT PRIMARY KEY, account INTEGER NOT NULL, login TEXT NOT NULL,
                name TEXT NOT NULL, expires_at INTEGER NOT NULL, token_hash BLOB NOT NULL UNIQUE
             );",
        )
        .unwrap();
        db.execute(
            "INSERT INTO devices VALUES('old',?,'old-login','Old PC',?,?)",
            params![ACCOUNT, unix_time() - 60, old_token],
        )
        .unwrap();
        db.execute(
            "INSERT INTO devices VALUES('current',?,'current-login','New PC',?,?)",
            params![ACCOUNT, unix_time() + 600, current_token],
        )
        .unwrap();
    }
    {
        let mut directory = make_directory();
        let now = Instant::now();
        assert!(directory.store.user(&old_token).unwrap().is_none());
        assert_eq!(
            directory.store.user(&current_token).unwrap().unwrap().login,
            "current-login"
        );
        let devices = directory
            .admin_device_page(
                &filter,
                Some(ACCOUNT as i64),
                Some(DeviceStatus::Expired),
                now,
            )
            .unwrap();
        assert_eq!(devices.total, 1);
        assert_eq!(devices.items[0].id, "old");
        assert!(devices.items[0].last_seen_at.is_none());
        assert!(directory.authorize(42, "another").unwrap().is_some());
        let totals = serde_json::to_value(directory.admin_directory_totals(now).unwrap()).unwrap();
        assert_eq!(
            totals["devices"],
            json!({"total":3,"online":0,"offline":2,"expired":1})
        );

        directory
            .store
            .record_device_activity("current", unix_time());
        directory
            .patch_admin_account(
                ACCOUNT as i64,
                Some(AccountRole::Vip),
                Some(AccountStatus::Suspended),
                now,
                "admin",
            )
            .unwrap();
        assert!(directory.store.user(&current_token).unwrap().is_none());
    }
    {
        let mut directory = make_directory();
        directory.load_policy_override().unwrap();
        let now = Instant::now();
        let users = directory
            .admin_account_page(&filter, None, Some(false), now, |_| false)
            .unwrap();
        assert_eq!(
            serde_json::to_value(users.items).unwrap(),
            json!([{
                "github_id": ACCOUNT.to_string(),
                "login": "current-login",
                "role": "vip",
                "administrator": false,
                "status": "suspended",
                "device_count": 2,
                "online_device_count": 0
            }])
        );
        let devices = directory
            .admin_device_page(
                &filter,
                Some(ACCOUNT as i64),
                Some(DeviceStatus::Offline),
                now,
            )
            .unwrap();
        assert_eq!(devices.total, 1);
        assert!(devices.items[0].last_seen_at.is_some());
        assert!(directory.authorize(ACCOUNT, "denied").unwrap().is_none());
        directory
            .patch_admin_account(ACCOUNT as i64, None, Some(AccountStatus::Active), now, "admin")
            .unwrap();
        assert!(directory.store.user(&current_token).unwrap().is_some());
        assert!(directory.store.revoke("old", "device_revoked").unwrap());
        assert!(directory.store.revoke("current", "device_revoked").unwrap());
    }
    {
        let mut directory = make_directory();
        directory.load_policy_override().unwrap();
        let users = directory
            .admin_account_page(&filter, Some(AccountStatus::Active), None, Instant::now(), |_| false)
            .unwrap();
        assert_eq!(users.total, 1);
        assert_eq!(users.items[0].device_count, 0);
        assert!(matches!(users.items[0].role, AccountRole::Vip));
        assert!(directory.store.user(&current_token).unwrap().is_none());
        let activity: u64 = directory
            .store
            .0
            .query_row("SELECT count(*) FROM device_activity", [], |row| row.get(0))
            .unwrap();
        assert_eq!(activity, 0);
    }
    std::fs::remove_dir_all(temp).unwrap();
}
