use crate::db::types::VesselDatabase;
use mysql::params;
use mysql::prelude::Queryable;
use serde::{Deserialize, Serialize};
use std::error::Error;
use tracing::{info, warn};

/// Payload sent from boat to viewer's `/api/sync/manifest` endpoint: the UUID
/// and current version of every local trip not marked `no_sync`. Replaces the old UUID-list-plus-
/// timestamp-cursor exchange — the receiving side diffs this directly
/// against its own stored versions.
#[derive(Debug, Serialize, Deserialize)]
pub struct SyncManifestPayload {
    pub trip_versions: std::collections::HashMap<String, u64>,
    /// Preview mode: compute what would change without writing anything —
    /// no orphan deletion, no trip push, no last_synced_at update.
    #[serde(default)]
    pub dry_run: bool,
}

/// Minimal human-readable identity for a trip, used in dry-run reports.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TripInfo {
    pub uuid: String,
    pub description: String,
    pub start: String,
    pub end: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SyncManifestResult {
    pub deleted_count: usize,
    /// UUIDs the boat should push: unknown to the remote, or known at a
    /// lower version than the boat just reported. Populated in both real
    /// and dry-run mode (real mode: what will be pushed; dry-run: what
    /// would be pushed).
    pub uuids_to_push: Vec<String>,
    /// Dry-run only: `uuids_to_push` split by reason — unknown to the remote.
    #[serde(default)]
    pub to_add: Vec<String>,
    /// Dry-run only: `uuids_to_push` split by reason — known at a lower version.
    #[serde(default)]
    pub to_update: Vec<String>,
    /// Dry-run only: full identity of the trips that would be deleted
    /// (real mode only reports the count, via `deleted_count`).
    #[serde(default)]
    pub to_delete: Vec<TripInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SyncResult {
    pub deleted_count: usize,
    pub upserted_count: usize,
    pub synced_at: String,
    #[serde(default)]
    pub dry_run: bool,
    /// Dry-run only: trips unknown to the remote.
    #[serde(default)]
    pub to_add: Vec<TripInfo>,
    /// Dry-run only: trips known to the remote at a lower version.
    #[serde(default)]
    pub to_update: Vec<TripInfo>,
    /// Dry-run only: trips the remote would delete as orphans.
    #[serde(default)]
    pub to_delete: Vec<TripInfo>,
}

#[derive(Debug, Serialize)]
pub struct SyncStatus {
    pub last_synced_at: Option<String>,
}

impl VesselDatabase {
    /// Returns export-format JSON values for the trips whose UUID is in the given list.
    /// Trips marked `no_sync` are skipped even when listed.
    pub fn get_trips_by_uuids(
        &self,
        uuids: &[String],
    ) -> Result<Vec<serde_json::Value>, Box<dyn Error>> {
        if uuids.is_empty() {
            return Ok(vec![]);
        }

        let valid_uuids: Vec<&String> = uuids.iter().filter(|u| is_valid_uuid(u)).collect();
        if valid_uuids.is_empty() {
            return Ok(vec![]);
        }

        let uuid_list = valid_uuids
            .iter()
            .map(|u| format!("'{}'", u))
            .collect::<Vec<_>>()
            .join(",");

        let mut conn = self.pool.get_conn()?;
        let ids: Vec<i64> = conn.exec(
            format!(
                "SELECT id FROM trips WHERE uuid IN ({}) AND no_sync = FALSE ORDER BY end_timestamp ASC",
                uuid_list
            ),
            (),
        )?;
        drop(conn);

        let mut trips = Vec::with_capacity(ids.len());
        for id in ids {
            let json_str = self.export_trip_to_string(id)?;
            let value: serde_json::Value = serde_json::from_str(&json_str)?;
            trips.push(value);
        }
        Ok(trips)
    }

    /// Delete all trips whose UUID is not in keep_uuids, cascading to vessel_status
    /// and environmental_data. All deletions run inside a single transaction.
    /// Returns the number of trips deleted.
    pub fn delete_trips_not_in_uuids(
        &self,
        keep_uuids: &[String],
    ) -> Result<usize, Box<dyn Error>> {
        // Validate UUIDs to prevent any SQL injection risk before embedding in literal.
        let valid_uuids: Vec<&String> = keep_uuids.iter().filter(|u| is_valid_uuid(u)).collect();

        if valid_uuids.len() != keep_uuids.len() {
            warn!(
                "Sync: {} of {} UUIDs failed validation and were ignored",
                keep_uuids.len() - valid_uuids.len(),
                keep_uuids.len()
            );
        }

        let mut conn = self.pool.get_conn()?;

        // Find trips to delete and their time ranges.
        let orphan_rows: Vec<mysql::Row> = if valid_uuids.is_empty() {
            conn.exec(
                "SELECT id, DATE_FORMAT(start_timestamp, '%Y-%m-%d %H:%i:%S.%f'), \
                        DATE_FORMAT(end_timestamp, '%Y-%m-%d %H:%i:%S.%f') FROM trips",
                (),
            )?
        } else {
            let uuid_list = valid_uuids
                .iter()
                .map(|u| format!("'{}'", u))
                .collect::<Vec<_>>()
                .join(",");
            conn.exec(
                format!(
                    "SELECT id, DATE_FORMAT(start_timestamp, '%Y-%m-%d %H:%i:%S.%f'), \
                            DATE_FORMAT(end_timestamp, '%Y-%m-%d %H:%i:%S.%f') \
                     FROM trips WHERE uuid IS NULL OR uuid NOT IN ({})",
                    uuid_list
                ),
                (),
            )?
        };

        if orphan_rows.is_empty() {
            return Ok(0);
        }

        let orphans: Vec<(u64, String, String)> = orphan_rows
            .into_iter()
            .map(|row| {
                let id: u64 = row.get(0).unwrap_or(0);
                let start: String = row.get(1).unwrap_or_default();
                let end: String = row.get(2).unwrap_or_default();
                (id, start, end)
            })
            .collect();

        let count = orphans.len();
        let mut tx = conn.start_transaction(mysql::TxOpts::default())?;

        for (id, start_ts, end_ts) in &orphans {
            tx.exec_drop(
                "DELETE FROM environmental_data WHERE timestamp >= :start AND timestamp <= :end",
                params! { "start" => start_ts, "end" => end_ts },
            )?;
            tx.exec_drop(
                "DELETE FROM vessel_status WHERE timestamp >= :start AND timestamp <= :end",
                params! { "start" => start_ts, "end" => end_ts },
            )?;
            tx.exec_drop("DELETE FROM trips WHERE id = :id", params! { "id" => id })?;
        }

        tx.commit()?;
        info!("Sync: deleted {} orphan trip(s)", count);
        Ok(count)
    }

    /// Dry-run counterpart to `delete_trips_not_in_uuids`: same orphan
    /// selection, but read-only — returns the trips' identity instead of
    /// deleting them.
    pub fn find_orphan_trip_details(
        &self,
        keep_uuids: &[String],
    ) -> Result<Vec<TripInfo>, Box<dyn Error>> {
        let valid_uuids: Vec<&String> = keep_uuids.iter().filter(|u| is_valid_uuid(u)).collect();

        let mut conn = self.pool.get_conn()?;

        let orphan_rows: Vec<(String, Option<String>, String, String)> = if valid_uuids.is_empty()
        {
            conn.exec(
                "SELECT COALESCE(uuid, ''), description, \
                        DATE_FORMAT(start_timestamp, '%Y-%m-%d %H:%i:%S.%f'), \
                        DATE_FORMAT(end_timestamp, '%Y-%m-%d %H:%i:%S.%f') FROM trips",
                (),
            )?
        } else {
            let uuid_list = valid_uuids
                .iter()
                .map(|u| format!("'{}'", u))
                .collect::<Vec<_>>()
                .join(",");
            conn.exec(
                format!(
                    "SELECT COALESCE(uuid, ''), description, \
                            DATE_FORMAT(start_timestamp, '%Y-%m-%d %H:%i:%S.%f'), \
                            DATE_FORMAT(end_timestamp, '%Y-%m-%d %H:%i:%S.%f') \
                     FROM trips WHERE uuid IS NULL OR uuid NOT IN ({})",
                    uuid_list
                ),
                (),
            )?
        };

        Ok(orphan_rows
            .into_iter()
            .map(|(uuid, description, start, end)| TripInfo {
                uuid,
                description: description.unwrap_or_default(),
                start,
                end,
            })
            .collect())
    }

    /// Lightweight trip identity lookup by UUID — just enough for a dry-run
    /// report (unlike `get_trips_by_uuids`, does not fetch vessel_status or
    /// environmental_data).
    pub fn get_trip_summaries_by_uuids(
        &self,
        uuids: &[String],
    ) -> Result<Vec<TripInfo>, Box<dyn Error>> {
        if uuids.is_empty() {
            return Ok(vec![]);
        }
        let valid_uuids: Vec<&String> = uuids.iter().filter(|u| is_valid_uuid(u)).collect();
        if valid_uuids.is_empty() {
            return Ok(vec![]);
        }

        let uuid_list = valid_uuids
            .iter()
            .map(|u| format!("'{}'", u))
            .collect::<Vec<_>>()
            .join(",");

        let mut conn = self.pool.get_conn()?;
        let rows: Vec<(String, String, String, String)> = conn.exec(
            format!(
                "SELECT uuid, description, \
                        DATE_FORMAT(start_timestamp, '%Y-%m-%d %H:%i:%S.%f'), \
                        DATE_FORMAT(end_timestamp, '%Y-%m-%d %H:%i:%S.%f') \
                 FROM trips WHERE uuid IN ({})",
                uuid_list
            ),
            (),
        )?;

        Ok(rows
            .into_iter()
            .map(|(uuid, description, start, end)| TripInfo {
                uuid,
                description,
                start,
                end,
            })
            .collect())
    }

    /// Read last sync timestamp from system_status.
    pub fn get_sync_status(&self) -> Result<SyncStatus, Box<dyn Error>> {
        let last_synced_at = self.get_system_status_string("last_synced_at")?;
        Ok(SyncStatus { last_synced_at })
    }

    /// Returns `{uuid: version}` for every trip with a non-null UUID, marked
    /// `no_sync` or not. The receiving side diffs the manifest against this.
    pub fn get_trip_versions(&self) -> Result<std::collections::HashMap<String, u64>, Box<dyn Error>> {
        let mut conn = self.pool.get_conn()?;
        let rows: Vec<(String, u64)> = conn.exec(
            "SELECT uuid, version FROM trips WHERE uuid IS NOT NULL",
            (),
        )?;
        Ok(rows.into_iter().collect())
    }

    /// Returns `{uuid: version}` for every trip to push: those with a non-null
    /// UUID that are not marked `no_sync`. Sent as the manifest payload, so the
    /// receiving side deletes its copy of any trip missing here.
    pub fn get_trip_versions_to_sync(
        &self,
    ) -> Result<std::collections::HashMap<String, u64>, Box<dyn Error>> {
        let mut conn = self.pool.get_conn()?;
        let rows: Vec<(String, u64)> = conn.exec(
            "SELECT uuid, version FROM trips WHERE uuid IS NOT NULL AND no_sync = FALSE",
            (),
        )?;
        Ok(rows.into_iter().collect())
    }
}

/// Diff two version maps and return the UUIDs from `payload_versions` that
/// the receiving side (whose own state is `local_versions`) needs pushed:
/// UUIDs it doesn't have at all, or has at a lower version than the payload.
/// Pure and DB-free so it's fully unit-testable without a live database.
pub(crate) fn compute_uuids_to_push(
    local_versions: &std::collections::HashMap<String, u64>,
    payload_versions: &std::collections::HashMap<String, u64>,
) -> Vec<String> {
    payload_versions
        .iter()
        .filter(|(uuid, &payload_version)| match local_versions.get(*uuid) {
            None => true,
            Some(&local_version) => local_version < payload_version,
        })
        .map(|(uuid, _)| uuid.clone())
        .collect()
}

/// Dry-run counterpart to `compute_uuids_to_push`: same comparison, but
/// splits the result by reason instead of returning one flat list — the
/// two are always in sync since both compare `local_versions` against
/// `payload_versions` the same way, just partitioned differently.
pub(crate) fn classify_uuids_to_push(
    local_versions: &std::collections::HashMap<String, u64>,
    payload_versions: &std::collections::HashMap<String, u64>,
) -> (Vec<String>, Vec<String>) {
    let mut to_add = Vec::new();
    let mut to_update = Vec::new();
    for (uuid, &payload_version) in payload_versions {
        match local_versions.get(uuid) {
            None => to_add.push(uuid.clone()),
            Some(&local_version) if local_version < payload_version => {
                to_update.push(uuid.clone())
            }
            Some(_) => {}
        }
    }
    (to_add, to_update)
}

fn is_valid_uuid(s: &str) -> bool {
    // UUID v4: xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx (36 chars, hex + hyphens)
    if s.len() != 36 {
        return false;
    }
    s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_helpers::{
        add_test_env, add_test_trip, add_test_vessel_status, reset_test_db, setup_db,
    };
    use crate::utilities::EngineStatus;
    use mysql::prelude::Queryable;
    use std::collections::HashMap;
    use std::ops::Add;
    use std::time::{Duration, SystemTime};

    const ONE_HOUR_S: u64 = 3600;

    // Insert a trip and return (trip_id, uuid).
    fn make_trip(db: &VesselDatabase, desc: &str, start: SystemTime, hours: u64) -> (u32, String) {
        let end = start.add(Duration::from_secs(hours * ONE_HOUR_S));
        let id = add_test_trip(
            db,
            desc.to_string(),
            start,
            end,
            10.0,
            2.0,
            hours * ONE_HOUR_S * 1000,
            0,
            0,
        )
        .expect("add_test_trip failed");
        let uuid = db
            .fetch_trip(id)
            .expect("fetch_trip failed")
            .expect("trip not found")
            .uuid
            .expect("trip has no uuid");
        (id, uuid)
    }

    fn count_rows(db: &VesselDatabase, table: &str) -> u64 {
        let mut conn = db.pool.get_conn().unwrap();
        let sql = format!("SELECT COUNT(*) FROM {}", table);
        conn.exec_first::<u64, _, _>(&sql, ()).unwrap().unwrap_or(0)
    }

    // -------------------------------------------------------------------------
    // Unit tests — no database required
    // -------------------------------------------------------------------------

    #[test]
    fn test_is_valid_uuid_accepts_valid() {
        assert!(is_valid_uuid("550e8400-e29b-41d4-a716-446655440000"));
        assert!(is_valid_uuid("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"));
        assert!(is_valid_uuid("00000000-0000-0000-0000-000000000000"));
    }

    #[test]
    fn test_is_valid_uuid_rejects_invalid() {
        assert!(!is_valid_uuid(""));
        assert!(!is_valid_uuid("not-a-uuid"));
        assert!(!is_valid_uuid("550e8400-e29b-41d4-a716"));
        assert!(!is_valid_uuid("550e8400-e29b-41d4-a716-4466554400001"));
        assert!(!is_valid_uuid("550e8400-e29b-41d4-a716-44665544000g"));
        assert!(!is_valid_uuid("'; DROP TABLE trips; --00000000000"));
    }

    // -------------------------------------------------------------------------
    // Database tests — require running MySQL and test_config.json
    // -------------------------------------------------------------------------

    #[test]
    #[ignore]
    fn test_get_trips_by_uuids_returns_matching() {
        let db = setup_db();
        let t = SystemTime::now();
        let (_, uuid1) = make_trip(&db, "Trip A", t, 2);
        let (_, uuid2) = make_trip(&db, "Trip B", t.add(Duration::from_secs(3 * ONE_HOUR_S)), 2);

        let trips = db
            .get_trips_by_uuids(&[uuid1.clone(), uuid2.clone()])
            .expect("should succeed");
        assert_eq!(trips.len(), 2);
        for trip in &trips {
            assert!(trip["trip"].is_object());
            assert!(trip["vs"].is_array());
            assert!(trip["em"].is_array());
            assert!(trip["meta"].is_object());
        }
    }

    #[test]
    #[ignore]
    fn test_get_trips_by_uuids_partial_match() {
        let db = setup_db();
        let t = SystemTime::now();
        let (_, uuid1) = make_trip(&db, "Trip A", t, 2);
        make_trip(&db, "Trip B", t.add(Duration::from_secs(3 * ONE_HOUR_S)), 2);

        let trips = db
            .get_trips_by_uuids(std::slice::from_ref(&uuid1))
            .expect("should succeed");
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0]["trip"]["desc"].as_str(), Some("Trip A"));
    }

    #[test]
    #[ignore]
    fn test_get_trips_by_uuids_empty_input() {
        let db = setup_db();
        let t = SystemTime::now();
        make_trip(&db, "Trip A", t, 2);

        let trips = db.get_trips_by_uuids(&[]).expect("should succeed");
        assert_eq!(trips.len(), 0, "empty input → empty output");
    }

    #[test]
    #[ignore]
    fn test_delete_trips_not_in_uuids_empty_keep_deletes_all() {
        let db = setup_db();
        let t = SystemTime::now();
        make_trip(&db, "Trip 1", t, 2);
        make_trip(&db, "Trip 2", t.add(Duration::from_secs(3 * ONE_HOUR_S)), 2);

        let deleted = db.delete_trips_not_in_uuids(&[]).expect("should succeed");
        assert_eq!(deleted, 2);
        assert_eq!(count_rows(&db, "trips"), 0);
    }

    #[test]
    #[ignore]
    fn test_delete_trips_not_in_uuids_keeps_specified() {
        let db = setup_db();
        let t = SystemTime::now();
        let (_, uuid1) = make_trip(&db, "Keep 1", t, 2);
        let (_, uuid2) = make_trip(&db, "Keep 2", t.add(Duration::from_secs(3 * ONE_HOUR_S)), 2);
        make_trip(&db, "Delete", t.add(Duration::from_secs(6 * ONE_HOUR_S)), 2);

        let deleted = db
            .delete_trips_not_in_uuids(&[uuid1.clone(), uuid2.clone()])
            .expect("should succeed");
        assert_eq!(deleted, 1, "one orphan deleted");
        assert_eq!(count_rows(&db, "trips"), 2);

        let remaining = db.get_trip_versions().expect("should succeed");
        assert!(remaining.contains_key(&uuid1));
        assert!(remaining.contains_key(&uuid2));
    }

    #[test]
    #[ignore]
    fn test_delete_trips_not_in_uuids_all_kept() {
        let db = setup_db();
        let t = SystemTime::now();
        let (_, uuid1) = make_trip(&db, "Trip 1", t, 2);

        let deleted = db
            .delete_trips_not_in_uuids(&[uuid1])
            .expect("should succeed");
        assert_eq!(deleted, 0, "no orphans when all UUIDs are kept");
        assert_eq!(count_rows(&db, "trips"), 1);
    }

    #[test]
    #[ignore]
    fn test_delete_trips_not_in_uuids_cascades_to_related_data() {
        let db = setup_db();
        let t = SystemTime::now();
        let end = t.add(Duration::from_secs(2 * ONE_HOUR_S));

        // Trip we keep — add some vessel_status inside its time window
        let (_, uuid_keep) = make_trip(&db, "Keep", t, 2);
        add_test_vessel_status(
            &db,
            t.add(Duration::from_secs(ONE_HOUR_S)),
            43.0,
            10.0,
            5.0,
            6.0,
            None,
            None,
            false,
            EngineStatus::Off,
            0.1,
            30000,
            None,
            None,
        )
        .expect("add vessel_status failed");

        // Trip we delete — in a later time window; add vessel_status + env data
        let t2 = end.add(Duration::from_secs(ONE_HOUR_S));
        make_trip(&db, "Delete", t2, 2);
        add_test_vessel_status(
            &db,
            t2.add(Duration::from_secs(ONE_HOUR_S)),
            44.0,
            11.0,
            3.0,
            4.0,
            None,
            None,
            false,
            EngineStatus::Off,
            0.2,
            30000,
            None,
            None,
        )
        .expect("add vessel_status failed");
        add_test_env(
            &db,
            t2.add(Duration::from_secs(ONE_HOUR_S)),
            1,
            Some(101325.0),
            Some(101500.0),
            Some(101100.0),
            "Pa",
        )
        .expect("add env failed");

        let vs_before = count_rows(&db, "vessel_status");
        let em_before = count_rows(&db, "environmental_data");
        assert_eq!(vs_before, 2);
        assert_eq!(em_before, 1);

        db.delete_trips_not_in_uuids(&[uuid_keep])
            .expect("should succeed");

        // vessel_status and env_data for the deleted trip should be gone;
        // the row belonging to the kept trip must remain.
        assert_eq!(count_rows(&db, "trips"), 1);
        assert_eq!(
            count_rows(&db, "vessel_status"),
            1,
            "cascade should remove deleted-trip VS row"
        );
        assert_eq!(
            count_rows(&db, "environmental_data"),
            0,
            "cascade should remove deleted-trip env row"
        );
    }

    #[test]
    #[ignore]
    fn test_sync_status_never_synced() {
        let db = setup_db();
        let status = db.get_sync_status().expect("should succeed");
        assert!(
            status.last_synced_at.is_none(),
            "fresh DB has no sync timestamp"
        );
    }

    #[test]
    #[ignore]
    fn test_sync_status_reflects_synced_at() {
        let db = setup_db();
        let ts = "2026-04-25T10:00:00+00:00";
        db.set_system_status_string("last_synced_at", ts)
            .expect("should succeed");
        let status = db.get_sync_status().expect("should succeed");
        assert_eq!(status.last_synced_at.as_deref(), Some(ts));
    }

    #[test]
    fn test_compute_uuids_to_push_flags_missing_uuid() {
        let local: HashMap<String, u64> = HashMap::new();
        let mut payload = HashMap::new();
        payload.insert("uuid-1".to_string(), 1u64);

        let result = compute_uuids_to_push(&local, &payload);
        assert_eq!(result, vec!["uuid-1".to_string()]);
    }

    #[test]
    fn test_compute_uuids_to_push_flags_stale_local_version() {
        let mut local = HashMap::new();
        local.insert("uuid-1".to_string(), 3u64);
        let mut payload = HashMap::new();
        payload.insert("uuid-1".to_string(), 5u64);

        let result = compute_uuids_to_push(&local, &payload);
        assert_eq!(result, vec!["uuid-1".to_string()]);
    }

    #[test]
    fn test_compute_uuids_to_push_skips_up_to_date_trip() {
        let mut local = HashMap::new();
        local.insert("uuid-1".to_string(), 5u64);
        let mut payload = HashMap::new();
        payload.insert("uuid-1".to_string(), 5u64);

        let result = compute_uuids_to_push(&local, &payload);
        assert!(result.is_empty(), "equal versions must not be re-pushed");
    }

    #[test]
    fn test_compute_uuids_to_push_skips_when_local_is_ahead() {
        // Should not happen in the boat-authoritative one-way flow, but the
        // function must not treat "local newer than payload" as needing a push.
        let mut local = HashMap::new();
        local.insert("uuid-1".to_string(), 9u64);
        let mut payload = HashMap::new();
        payload.insert("uuid-1".to_string(), 5u64);

        let result = compute_uuids_to_push(&local, &payload);
        assert!(result.is_empty());
    }

    #[test]
    fn test_classify_uuids_to_push_splits_add_and_update() {
        let mut local = HashMap::new();
        local.insert("uuid-stale".to_string(), 3u64);
        let mut payload = HashMap::new();
        payload.insert("uuid-new".to_string(), 1u64);
        payload.insert("uuid-stale".to_string(), 5u64);
        payload.insert("uuid-current".to_string(), 2u64);
        local.insert("uuid-current".to_string(), 2u64);

        let (to_add, to_update) = classify_uuids_to_push(&local, &payload);
        assert_eq!(to_add, vec!["uuid-new".to_string()]);
        assert_eq!(to_update, vec!["uuid-stale".to_string()]);
    }

    #[test]
    fn test_classify_uuids_to_push_matches_compute_uuids_to_push() {
        // The two functions must always agree: classify's to_add+to_update,
        // as a set, equals compute_uuids_to_push's flat result.
        let mut local = HashMap::new();
        local.insert("uuid-stale".to_string(), 1u64);
        local.insert("uuid-current".to_string(), 2u64);
        local.insert("uuid-ahead".to_string(), 9u64);
        let mut payload = HashMap::new();
        payload.insert("uuid-new".to_string(), 1u64);
        payload.insert("uuid-stale".to_string(), 2u64);
        payload.insert("uuid-current".to_string(), 2u64);
        payload.insert("uuid-ahead".to_string(), 5u64);

        let flat = compute_uuids_to_push(&local, &payload);
        let (to_add, to_update) = classify_uuids_to_push(&local, &payload);
        let mut combined: Vec<String> = to_add.into_iter().chain(to_update).collect();
        combined.sort();
        let mut flat_sorted = flat;
        flat_sorted.sort();
        assert_eq!(combined, flat_sorted);
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_find_orphan_trip_details_returns_identity_without_deleting() {
        let db = setup_db();
        let t = SystemTime::now();
        let (_, uuid_keep) = make_trip(&db, "Keep", t, 2);
        make_trip(&db, "Orphan", t.add(Duration::from_secs(6 * ONE_HOUR_S)), 2);

        let orphans = db
            .find_orphan_trip_details(&[uuid_keep.clone()])
            .expect("find_orphan_trip_details failed");
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].description, "Orphan");

        // Nothing was actually deleted.
        assert_eq!(count_rows(&db, "trips"), 2);
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_get_trip_summaries_by_uuids_returns_identity() {
        let db = setup_db();
        let t = SystemTime::now();
        let (_, uuid1) = make_trip(&db, "Trip A", t, 2);
        make_trip(&db, "Trip B", t.add(Duration::from_secs(3 * ONE_HOUR_S)), 2);

        let summaries = db
            .get_trip_summaries_by_uuids(&[uuid1.clone()])
            .expect("get_trip_summaries_by_uuids failed");
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].uuid, uuid1);
        assert_eq!(summaries[0].description, "Trip A");
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_get_trip_versions_returns_all() {
        let db = setup_db();
        let t = SystemTime::now();
        let (_, uuid1) = make_trip(&db, "Trip 1", t, 2);
        let (_, uuid2) = make_trip(&db, "Trip 2", t.add(Duration::from_secs(3 * ONE_HOUR_S)), 2);

        let versions = db.get_trip_versions().expect("get_trip_versions failed");
        assert_eq!(versions.len(), 2);
        assert_eq!(versions.get(&uuid1), Some(&1));
        assert_eq!(versions.get(&uuid2), Some(&1));
    }

    /// Two trips, A and B, as `[(id, uuid); 2]`.
    fn make_two_trips(db: &VesselDatabase) -> [(u32, String); 2] {
        let t = SystemTime::now();
        [
            make_trip(db, "Trip A", t, 2),
            make_trip(db, "Trip B", t.add(Duration::from_secs(3 * ONE_HOUR_S)), 2),
        ]
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_no_sync_trip_is_left_out_of_the_push() {
        let db = setup_db();
        let [(id_a, uuid_a), (_, uuid_b)] = make_two_trips(&db);
        db.set_trip_no_sync(id_a as i64, true).unwrap();

        let to_sync = db.get_trip_versions_to_sync().unwrap();
        assert_eq!(to_sync.keys().collect::<Vec<_>>(), vec![&uuid_b]);
        assert_eq!(
            db.get_trip_versions().unwrap().len(),
            2,
            "the receiving side's own list stays complete"
        );

        let sent = db.get_trips_by_uuids(&[uuid_a.clone(), uuid_b.clone()]).unwrap();
        assert_eq!(sent.len(), 1, "a marked trip is never exported, even if asked for");
        assert_eq!(sent[0]["trip"]["uuid"], uuid_b.as_str());

        db.update_trip_description(id_a as i64, "Edited").unwrap();
        assert!(
            !db.get_trip_versions_to_sync().unwrap().contains_key(&uuid_a),
            "an edit does not bring it back"
        );
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_marking_a_synced_trip_removes_it_and_unmarking_pushes_it_again() {
        let db = setup_db();
        let [(id_a, uuid_a), (_, uuid_b)] = make_two_trips(&db);
        // What the viewer holds after a full sync of A and B.
        let viewer = db.get_trip_versions().unwrap();

        db.set_trip_no_sync(id_a as i64, true).unwrap();
        let manifest = db.get_trip_versions_to_sync().unwrap();
        let keep: Vec<String> = manifest.keys().cloned().collect();
        let orphans = db.find_orphan_trip_details(&keep).unwrap();
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].uuid, uuid_a);
        assert!(compute_uuids_to_push(&viewer, &manifest).is_empty());

        db.set_trip_no_sync(id_a as i64, false).unwrap();
        let after_removal = HashMap::from([(uuid_b.clone(), viewer[&uuid_b])]);
        assert_eq!(
            compute_uuids_to_push(&after_removal, &db.get_trip_versions_to_sync().unwrap()),
            vec![uuid_a]
        );
    }

    /// Regression test for the original bug: a trip edited locally after its
    /// first successful sync must be flagged for re-push on the next manifest
    /// diff, with no cursor/timestamp bookkeeping involved at all.
    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_edit_after_initial_sync_is_flagged_by_version_diff() {
        let boat = setup_db();
        let remote = setup_db();
        let t = SystemTime::now();
        let (trip_id, uuid) = make_trip(&boat, "Round Trip", t, 2);

        // Initial sync: remote adopts the boat's export verbatim (is_sync = true).
        let json = boat.export_trip_to_string(trip_id as i64).unwrap();
        remote.import_trip(&json, true).expect("initial sync import failed");

        let boat_versions = boat.get_trip_versions().expect("boat versions failed");
        let remote_versions = remote.get_trip_versions().expect("remote versions failed");
        assert!(
            compute_uuids_to_push(&remote_versions, &boat_versions).is_empty(),
            "freshly synced trip must not need re-push"
        );

        // Boat edits the trip locally (any exec_trip_update-backed write bumps version).
        //
        // Note: `boat` and `remote` share the single physical test schema (there is
        // no two-database test harness in this codebase), and `import_trip`'s
        // is_sync replace semantics delete-and-reinsert the row on UUID match, so
        // the original numeric `trip_id` no longer resolves after the "remote"
        // import above. Re-resolve it by UUID before editing — a real, physically
        // separate boat DB would never have had its own row's id touched by a
        // remote's import in the first place.
        let current_trip_id = boat
            .fetch_trip_by_uuid(&uuid)
            .expect("fetch_trip_by_uuid failed")
            .expect("trip not found by uuid")
            .id;
        boat.update_trip_description(current_trip_id as i64, "Round Trip (edited)")
            .expect("update_trip_description failed");

        let boat_versions = boat.get_trip_versions().expect("boat versions failed");
        let to_push = compute_uuids_to_push(&remote_versions, &boat_versions);
        assert_eq!(
            to_push,
            vec![uuid],
            "an edit after the initial sync must be flagged for push, with no \
             timestamp cursor involved"
        );
    }

    #[test]
    #[ignore]
    fn test_sync_round_trip_per_trip() {
        let db = setup_db();
        let t = SystemTime::now();

        let (_, uuid1) = make_trip(&db, "Trip Alpha", t, 2);
        let (_, uuid2) = make_trip(
            &db,
            "Trip Beta",
            t.add(Duration::from_secs(3 * ONE_HOUR_S)),
            2,
        );
        add_test_vessel_status(
            &db,
            t.add(Duration::from_secs(ONE_HOUR_S)),
            43.5,
            10.5,
            5.5,
            6.5,
            Some(12.0),
            Some(45.0),
            false,
            EngineStatus::On,
            0.5,
            30000,
            Some(90.0),
            None,
        )
        .expect("add vessel_status failed");

        let all_uuids: Vec<String> = db
            .get_trip_versions()
            .expect("get trip versions")
            .into_keys()
            .collect();
        let updated_trips = db.get_trips_by_uuids(&all_uuids).expect("get trips");
        assert_eq!(updated_trips.len(), 2);

        // Simulate what trips_viewer does: process manifest then each trip
        reset_test_db(&db).expect("reset failed");
        assert_eq!(count_rows(&db, "trips"), 0);

        // Manifest step: no orphans to delete on empty DB
        let deleted = db
            .delete_trips_not_in_uuids(&all_uuids)
            .expect("delete orphans");
        assert_eq!(deleted, 0);
        db.set_system_status_string("last_synced_at", "2026-04-25T10:00:00+00:00")
            .expect("set ts");

        // Per-trip step
        for trip_value in &updated_trips {
            let json_str = serde_json::to_string(trip_value).unwrap();
            db.import_trip(&json_str, true).expect("import_trip failed");
        }

        assert_eq!(count_rows(&db, "trips"), 2);
        assert_eq!(
            count_rows(&db, "vessel_status"),
            1,
            "vessel_status row restored"
        );

        let uuids_after = db.get_trip_versions().expect("get UUIDs after");
        assert!(uuids_after.contains_key(&uuid1));
        assert!(uuids_after.contains_key(&uuid2));

        let status = db.get_sync_status().expect("get sync status");
        assert_eq!(
            status.last_synced_at.as_deref(),
            Some("2026-04-25T10:00:00+00:00")
        );
    }

    #[test]
    #[ignore]
    fn test_sync_manifest_deletes_orphans() {
        let db = setup_db();
        let t = SystemTime::now();

        let (_, uuid1) = make_trip(&db, "Trip 1", t, 2);
        let (_, uuid2) = make_trip(&db, "Trip 2", t.add(Duration::from_secs(3 * ONE_HOUR_S)), 2);
        make_trip(
            &db,
            "Trip 3 deleted",
            t.add(Duration::from_secs(6 * ONE_HOUR_S)),
            2,
        );

        // Manifest only lists trips 1 & 2 — trip 3 is orphan
        let deleted = db
            .delete_trips_not_in_uuids(&[uuid1.clone(), uuid2.clone()])
            .expect("delete orphans");
        assert_eq!(deleted, 1, "trip 3 should be deleted");
        assert_eq!(count_rows(&db, "trips"), 2, "only 2 trips remain");

        let remaining = db.get_trip_versions().expect("get UUIDs");
        assert!(remaining.contains_key(&uuid1));
        assert!(remaining.contains_key(&uuid2));
    }

    #[test]
    #[ignore]
    fn test_sync_trip_idempotent() {
        let db = setup_db();
        let t = SystemTime::now();
        let (trip_id, uuid) = make_trip(&db, "Idempotent Trip", t, 2);

        let trip_json: serde_json::Value =
            serde_json::from_str(&db.export_trip_to_string(trip_id as i64).unwrap()).unwrap();
        let json_str = serde_json::to_string(&trip_json).unwrap();

        // Import twice — second call must produce the same DB state
        db.import_trip(&json_str, true).expect("first import failed");
        db.import_trip(&json_str, true).expect("second import failed");
        assert_eq!(count_rows(&db, "trips"), 1, "still exactly one trip");

        let uuids: Vec<String> = db.get_trip_versions().expect("get UUIDs").into_keys().collect();
        assert_eq!(uuids, vec![uuid]);
    }
}
