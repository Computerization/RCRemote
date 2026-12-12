use rcremote::hub::UsageSample;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

use super::{unix_time, Store};

const RETENTION_DAYS: u64 = 7;
const MINUTE_SECONDS: u64 = 60;
const HOUR_SECONDS: u64 = 60 * MINUTE_SECONDS;
const DAY_SECONDS: u64 = 24 * HOUR_SECONDS;
const MAX_OVERVIEW_HOURS: u32 = 168;
const MAX_OVERVIEW_ROWS: u32 = 500;

impl Store {
    pub(crate) fn init_telemetry(&self) -> rusqlite::Result<()> {
        self.0.execute_batch(
            "CREATE TABLE IF NOT EXISTS telemetry_settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                enabled INTEGER NOT NULL CHECK (enabled IN (0, 1))
             );
             CREATE TABLE IF NOT EXISTS telemetry_samples (
                minute INTEGER NOT NULL,
                platform TEXT NOT NULL,
                version TEXT NOT NULL,
                role TEXT NOT NULL,
                route TEXT NOT NULL,
                codec TEXT NOT NULL,
                samples INTEGER NOT NULL,
                fps_sum INTEGER NOT NULL,
                rtt_ms_sum INTEGER NOT NULL,
                kbps_sum INTEGER NOT NULL,
                drops INTEGER NOT NULL,
                target_fps INTEGER NOT NULL,
                PRIMARY KEY (minute, platform, version, role, route, codec, target_fps)
             ) WITHOUT ROWID;",
        )?;
        self.prune_telemetry(unix_time())
    }

    pub(crate) fn telemetry_enabled(&self) -> rusqlite::Result<bool> {
        self.0
            .query_row(
                "SELECT enabled FROM telemetry_settings WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map(|enabled| enabled.unwrap_or(false))
    }

    pub(crate) fn set_telemetry(&self, enabled: bool) -> rusqlite::Result<()> {
        self.0.execute(
            "INSERT INTO telemetry_settings (id, enabled) VALUES (1, ?)
             ON CONFLICT(id) DO UPDATE SET enabled = excluded.enabled",
            [enabled],
        )?;
        Ok(())
    }

    pub(crate) fn clear_telemetry(&self) -> rusqlite::Result<()> {
        self.0.execute("DELETE FROM telemetry_samples", [])?;
        Ok(())
    }

    pub(crate) fn record_telemetry(&self, s: &UsageSample) -> rusqlite::Result<()> {
        self.record_telemetry_at(s, unix_time())
    }

    fn record_telemetry_at(&self, s: &UsageSample, now: u64) -> rusqlite::Result<()> {
        let minute = now - now % MINUTE_SECONDS;
        self.0.execute(
            "INSERT INTO telemetry_samples
                (minute, platform, version, role, route, codec, samples,
                 fps_sum, rtt_ms_sum, kbps_sum, drops, target_fps)
             SELECT ?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?, ?
             WHERE EXISTS (SELECT 1 FROM telemetry_settings WHERE id = 1 AND enabled = 1)
             ON CONFLICT (minute, platform, version, role, route, codec, target_fps)
             DO UPDATE SET samples = samples + excluded.samples,
                           fps_sum = fps_sum + excluded.fps_sum,
                           rtt_ms_sum = rtt_ms_sum + excluded.rtt_ms_sum,
                           kbps_sum = kbps_sum + excluded.kbps_sum,
                           drops = drops + excluded.drops",
            params![
                minute,
                s.platform,
                s.version,
                s.role,
                s.route,
                s.codec,
                s.fps,
                s.rtt_ms,
                s.kbps,
                s.drops,
                s.target_fps,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn telemetry_overview(&self) -> rusqlite::Result<Value> {
        let (enabled, rows, _) = self.telemetry_rows(24, unix_time())?;
        Ok(json!({
            "enabled": enabled,
            "retention_days": RETENTION_DAYS,
            "rows": rows,
        }))
    }

    pub(crate) fn telemetry_overview_hours(&self, hours: u32) -> rusqlite::Result<Value> {
        let hours = hours.clamp(1, MAX_OVERVIEW_HOURS);
        let (enabled, rows, truncated) = self.telemetry_rows(hours, unix_time())?;
        Ok(json!({
            "enabled": enabled,
            "retention_days": RETENTION_DAYS,
            "hours": hours,
            "truncated": truncated,
            "rows": rows,
        }))
    }

    fn telemetry_rows(&self, hours: u32, now: u64) -> rusqlite::Result<(bool, Vec<Value>, bool)> {
        let minute = now - now % MINUTE_SECONDS;
        let enabled = self.telemetry_enabled()?;
        let oldest = minute as i64 - i64::from(hours) * HOUR_SECONDS as i64;
        let mut statement = self.0.prepare_cached(
            "SELECT ?, platform, version, role, route, codec,
                    SUM(samples), TOTAL(fps_sum) / SUM(samples),
                    TOTAL(rtt_ms_sum) / SUM(samples), TOTAL(kbps_sum) / SUM(samples),
                    SUM(drops), target_fps
             FROM telemetry_samples
             WHERE minute >= ? AND minute <= ?
             GROUP BY platform, version, role, route, codec, target_fps
             ORDER BY platform, version, role, route, codec, target_fps
             LIMIT ?",
        )?;
        let mut rows = Vec::new();
        let mut end = minute as i64;
        // Seek to the next populated hour via the leading primary-key column,
        // skipping empty stretches without running a GROUP BY for every hour.
        let mut latest = self.0.prepare_cached(
            "SELECT minute FROM telemetry_samples WHERE minute > ? AND minute <= ?
             ORDER BY minute DESC LIMIT 1",
        )?;
        while end > oldest && end >= 0 && rows.len() <= MAX_OVERVIEW_ROWS as usize {
            let Some(last) = latest
                .query_row(params![oldest, end], |row| row.get::<_, i64>(0))
                .optional()?
            else {
                break;
            };
            let hour = last - last % HOUR_SECONDS as i64;
            let start = hour.max(oldest + 1);
            let remaining = MAX_OVERVIEW_ROWS as usize + 1 - rows.len();
            let hour_rows = statement.query_map(params![hour, start, end, remaining], |row| {
                Ok(json!({
                    "hour": row.get::<_, i64>(0)?,
                    "platform": row.get::<_, String>(1)?,
                    "version": row.get::<_, String>(2)?,
                    "role": row.get::<_, String>(3)?,
                    "route": row.get::<_, String>(4)?,
                    "codec": row.get::<_, String>(5)?,
                    "samples": row.get::<_, i64>(6)?,
                    "fps": row.get::<_, f64>(7)?,
                    "rtt_ms": row.get::<_, f64>(8)?,
                    "kbps": row.get::<_, f64>(9)?,
                    "drops": row.get::<_, i64>(10)?,
                    "target_fps": row.get::<_, u32>(11)?,
                }))
            })?;
            for row in hour_rows {
                rows.push(row?);
            }
            end = hour - 1;
        }
        let truncated = rows.len() > MAX_OVERVIEW_ROWS as usize;
        rows.truncate(MAX_OVERVIEW_ROWS as usize);
        Ok((enabled, rows, truncated))
    }

    pub(crate) fn prune_telemetry(&self, now: u64) -> rusqlite::Result<()> {
        self.0.execute(
            "DELETE FROM telemetry_samples WHERE minute < ?",
            [(now - now % MINUTE_SECONDS).saturating_sub(RETENTION_DAYS * DAY_SECONDS)],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn sample() -> UsageSample {
        UsageSample {
            offer_id: "test-offer".into(),
            platform: "windows".into(),
            version: "1.2.3".into(),
            role: "host".into(),
            route: "direct".into(),
            codec: "h264".into(),
            fps: 50,
            rtt_ms: 10,
            kbps: 1000,
            drops: 2,
            target_fps: 60,
        }
    }

    #[test]
    fn telemetry_is_opt_in_and_clear_preserves_setting() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        store.init_telemetry().unwrap();
        assert!(!store.telemetry_enabled().unwrap());
        store.record_telemetry(&sample()).unwrap();
        assert_eq!(
            store.telemetry_overview().unwrap(),
            json!({"enabled": false, "retention_days": 7, "rows": []})
        );

        store.set_telemetry(true).unwrap();
        store.record_telemetry(&sample()).unwrap();
        store.set_telemetry(false).unwrap();
        store.record_telemetry(&sample()).unwrap();
        let overview = store.telemetry_overview().unwrap();
        assert_eq!(overview["enabled"], false);
        assert_eq!(overview["rows"][0]["samples"], 1);

        store.set_telemetry(true).unwrap();
        store.clear_telemetry().unwrap();
        assert_eq!(
            store.telemetry_overview().unwrap(),
            json!({"enabled": true, "retention_days": 7, "rows": []})
        );
    }

    #[test]
    fn telemetry_groups_samples_and_prunes_expired_data() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        store.init_telemetry().unwrap();
        store.set_telemetry(true).unwrap();
        let now = unix_time();
        let hour = now - now % 3600 - 3600;
        let mut sample = sample();
        store.record_telemetry_at(&sample, hour).unwrap();
        sample.offer_id = "another-offer".into();
        store.record_telemetry_at(&sample, hour + 1).unwrap();
        sample.fps = 53;
        sample.rtt_ms = 22;
        sample.kbps = 1300;
        sample.drops = 3;
        store.record_telemetry_at(&sample, hour + 60).unwrap();
        sample.target_fps = 30;
        store.record_telemetry_at(&sample, hour + 60).unwrap();
        store
            .record_telemetry_at(&sample, now - 2 * DAY_SECONDS)
            .unwrap();
        store
            .record_telemetry_at(&sample, now - 8 * DAY_SECONDS)
            .unwrap();

        let count = || {
            store
                .0
                .query_row("SELECT COUNT(*) FROM telemetry_samples", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        assert_eq!(count(), 5);
        store.prune_telemetry(now).unwrap();
        assert_eq!(count(), 4);
        let overview = store.telemetry_overview().unwrap();
        let rows = overview["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["target_fps"], 30);
        assert_eq!(rows[0]["samples"], 1);
        assert_eq!(
            rows[1],
            json!({
                "hour": hour, "platform": "windows", "version": "1.2.3",
                "role": "host", "route": "direct", "codec": "h264", "samples": 3,
                "fps": 51.0, "rtt_ms": 14.0, "kbps": 1100.0, "drops": 7, "target_fps": 60,
            })
        );
    }

    #[test]
    fn telemetry_window_filters_large_sql_dataset_and_reports_truncation() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        store.init_telemetry().unwrap();
        let now = 1_800_000_000;
        let minute = now - now % MINUTE_SECONDS;
        store
            .0
            .execute(
                "WITH RECURSIVE offsets(n) AS (
                 SELECT -1 UNION ALL SELECT n + 1 FROM offsets WHERE n < 10080
             )
             INSERT INTO telemetry_samples
                (minute, platform, version, role, route, codec, samples,
                 fps_sum, rtt_ms_sum, kbps_sum, drops, target_fps)
             SELECT ? - n * 60, 'windows', printf('%05d', n), 'host', 'direct', 'h264',
                    1, 50, 10, 1000, 2, 60
             FROM offsets",
                [minute],
            )
            .unwrap();

        let (_, short, truncated) = store.telemetry_rows(1, now).unwrap();
        assert_eq!(short.len(), 60);
        assert!(!truncated);
        assert!(short.iter().all(|row| {
            let offset = row["version"].as_str().unwrap().parse::<u32>().unwrap();
            offset < 60
        }));

        let (_, week, truncated) = store.telemetry_rows(168, now).unwrap();
        assert_eq!(week.len(), MAX_OVERVIEW_ROWS as usize);
        assert!(truncated);
        let expected_offsets: Vec<_> = (0..500).collect();
        let versions: Vec<_> = week
            .iter()
            .map(|row| row["version"].as_str().unwrap().parse::<u32>().unwrap())
            .collect();
        assert_eq!(versions, expected_offsets);

        // Leave exactly 500 eligible groups and keep both out-of-window rows.
        store
            .0
            .execute(
                "DELETE FROM telemetry_samples WHERE minute <= ? AND minute > ?",
                params![minute - 500 * MINUTE_SECONDS, minute - 7 * DAY_SECONDS],
            )
            .unwrap();
        let (_, week, truncated) = store.telemetry_rows(168, now).unwrap();
        assert_eq!(week.len(), MAX_OVERVIEW_ROWS as usize);
        assert!(!truncated);
    }

    #[test]
    fn telemetry_overview_hours_exposes_effective_window() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        store.init_telemetry().unwrap();
        for (requested, effective) in [(0, 1), (24, 24), (169, 168)] {
            assert_eq!(
                store.telemetry_overview_hours(requested).unwrap(),
                json!({
                    "enabled": false,
                    "retention_days": 7,
                    "hours": effective,
                    "truncated": false,
                    "rows": [],
                })
            );
        }
    }
}
