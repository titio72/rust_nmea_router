use crate::db::types::{TripOperation, VesselDatabase, VesselStatusOperation};
use crate::db::operations::trip_update::exec_trip_update;
use crate::trip::Trip;
use crate::utilities::dirty_instant_to_systemtime;
use chrono::NaiveDateTime;
use mysql::params;
use mysql::prelude::Queryable;
use std::error::Error;
use std::time::SystemTime;

/// Largest value the `vessel_status` speed columns (`DECIMAL(4,2)`) can hold.
const MAX_STORABLE_SPEED_KN: f64 = 99.99;

/// Clamp a speed (knots) into the `DECIMAL(4,2)` range of the `vessel_status` speed
/// columns. Under strict SQL mode an out-of-range value (e.g. a GPS glitch spike)
/// would fail the whole INSERT and its enclosing transaction; clamping keeps the row.
pub(crate) fn storable_speed_kn(speed_kn: f64) -> f64 {
    speed_kn.clamp(-MAX_STORABLE_SPEED_KN, MAX_STORABLE_SPEED_KN)
}

impl VesselDatabase {
    /// Insert vessel status and create/update trip in a single transaction
    /// This ensures atomicity - either both operations succeed or both fail
    pub fn insert_status_and_trip(
        &self,
        status_op: &VesselStatusOperation,
        trip_operation: &TripOperation,
    ) -> Result<Option<i64>, Box<dyn Error>> {
        let mut conn = self.pool.get_conn()?;
        let mut tx = conn.start_transaction(mysql::TxOpts::default())?;

        // Insert vessel status
        let timestamp =
            chrono::DateTime::<chrono::Utc>::from(dirty_instant_to_systemtime(status_op.timestamp));

        tx.exec_drop(
            r"INSERT INTO vessel_status
                (timestamp, latitude, longitude, average_speed_kn, max_speed_kn, is_moored, engine_on, total_distance_nm, total_time_ms, average_wind_speed_kn, average_wind_angle_deg, average_apparent_wind_speed_kn, average_apparent_wind_angle_deg, cog_deg, average_heading_deg, wind_correction_table_id)
                VALUES (:timestamp, :latitude, :longitude, :avg_speed, :max_speed, :is_moored, :engine_on, :total_distance, :total_time, :avg_wind_speed, :avg_wind_angle, :avg_app_wind_speed, :avg_app_wind_angle, :cog_deg, :avg_heading_deg, :wind_correction_table_id)",
            params! {
                "timestamp" => timestamp.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
                "latitude" => status_op.position.latitude,
                "longitude" => status_op.position.longitude,
                "avg_speed" => storable_speed_kn(status_op.average_speed_kn),
                "max_speed" => storable_speed_kn(status_op.max_speed_kn),
                "is_moored" => status_op.is_moored,
                "engine_on" => status_op.engine_on.as_u8(),
                "total_distance" => status_op.total_distance_nm,
                "total_time" => status_op.total_time_ms,
                "avg_wind_speed" => status_op.wind_speed_kn.map(storable_speed_kn),
                "avg_wind_angle" => status_op.wind_angle_deg,
                "avg_app_wind_speed" => status_op.apparent_wind_speed_kn.map(storable_speed_kn),
                "avg_app_wind_angle" => status_op.apparent_wind_angle_deg,
                "cog_deg" => status_op.cog_deg,
                "avg_heading_deg" => status_op.average_heading_deg,
                "wind_correction_table_id" => status_op.wind_correction_table_id,
            },
        )?;

        // Handle trip operation
        let trip_id = match trip_operation {
            TripOperation::CreateTrip(trip) => {
                let start_timestamp = chrono::DateTime::<chrono::Utc>::from(trip.start_timestamp);
                let end_timestamp = chrono::DateTime::<chrono::Utc>::from(trip.end_timestamp);

                tx.exec_drop(
                    r"INSERT INTO trips
                      (description, start_timestamp, end_timestamp,
                       total_distance_sailed, total_distance_motoring,
                       total_time_sailing, total_time_motoring, total_time_moored,
                       total_distance_upwind, total_distance_reaching, total_distance_running,
                       total_time_upwind, total_time_reaching, total_time_running, uuid)
                      VALUES (:description, :start_ts, :end_ts,
                              :distance_sailed, :distance_motoring,
                              :time_sailing, :time_motoring, :time_moored,
                              :distance_upwind, :distance_reaching, :distance_running,
                              :time_upwind, :time_reaching, :time_running, :uuid)",
                    params! {
                        "description" => &trip.description,
                        "start_ts" => start_timestamp.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
                        "end_ts" => end_timestamp.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
                        "distance_sailed" => trip.total_distance_sailed,
                        "distance_motoring" => trip.total_distance_motoring,
                        "time_sailing" => trip.total_time_sailing,
                        "time_motoring" => trip.total_time_motoring,
                        "time_moored" => trip.total_time_moored,
                        "distance_upwind" => trip.total_distance_upwind,
                        "distance_reaching" => trip.total_distance_reaching,
                        "distance_running" => trip.total_distance_running,
                        "time_upwind" => trip.total_time_upwind,
                        "time_reaching" => trip.total_time_reaching,
                        "time_running" => trip.total_time_running,
                        "uuid" => &trip.uuid,
                    },
                )?;

                tx.last_insert_id().map(|id| id as i64)
            }
            TripOperation::UpdateTrip(trip) => {
                if let Some(trip_id) = trip.id {
                    let end_timestamp = chrono::DateTime::<chrono::Utc>::from(trip.end_timestamp);

                    exec_trip_update(
                        &mut tx,
                        r"end_timestamp = :end_ts,
                          total_distance_sailed = :distance_sailed,
                          total_distance_motoring = :distance_motoring,
                          total_time_sailing = :time_sailing,
                          total_time_motoring = :time_motoring,
                          total_time_moored = :time_moored,
                          total_distance_upwind = :distance_upwind,
                          total_distance_reaching = :distance_reaching,
                          total_distance_running = :distance_running,
                          total_time_upwind = :time_upwind,
                          total_time_reaching = :time_reaching,
                          total_time_running = :time_running",
                        params! {
                            "trip_id" => trip_id,
                            "end_ts" => end_timestamp.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
                            "distance_sailed" => trip.total_distance_sailed,
                            "distance_motoring" => trip.total_distance_motoring,
                            "time_sailing" => trip.total_time_sailing,
                            "time_motoring" => trip.total_time_motoring,
                            "time_moored" => trip.total_time_moored,
                            "distance_upwind" => trip.total_distance_upwind,
                            "distance_reaching" => trip.total_distance_reaching,
                            "distance_running" => trip.total_distance_running,
                            "time_upwind" => trip.total_time_upwind,
                            "time_reaching" => trip.total_time_reaching,
                            "time_running" => trip.total_time_running,
                        },
                    )?;
                }
                None
            }
            TripOperation::None => None,
        };

        tx.commit()?;
        Ok(trip_id)
    }

    /// Get the most recent trip from the database
    /// Required table schema:
    /// ```sql
    /// CREATE TABLE trips (
    ///     id BIGINT AUTO_INCREMENT PRIMARY KEY,
    ///     description VARCHAR(255) NOT NULL,
    ///     start_timestamp DATETIME(3) NOT NULL COMMENT 'UTC timezone',
    ///     end_timestamp DATETIME(3) NOT NULL COMMENT 'UTC timezone',
    ///     total_distance_sailed DOUBLE NOT NULL DEFAULT 0 COMMENT 'nautical miles',
    ///     total_distance_motoring DOUBLE NOT NULL DEFAULT 0 COMMENT 'nautical miles',
    ///     total_time_sailing BIGINT NOT NULL DEFAULT 0,
    ///     total_time_motoring BIGINT NOT NULL DEFAULT 0,
    ///     total_time_moored BIGINT NOT NULL DEFAULT 0,
    ///     INDEX idx_end_timestamp (end_timestamp)
    /// );
    /// ```
    pub fn get_last_trip(&self) -> Result<Option<Trip>, Box<dyn Error>> {
        let mut conn = self.pool.get_conn()?;

        let row: Option<mysql::Row> = conn.exec_first(
            r"SELECT id, description,
                     DATE_FORMAT(start_timestamp, '%Y-%m-%dT%H:%i:%S.%fZ') as start_ts,
                     DATE_FORMAT(end_timestamp, '%Y-%m-%dT%H:%i:%S.%fZ') as end_ts,
                     total_distance_sailed, total_distance_motoring,
                     total_time_sailing, total_time_motoring, total_time_moored,
                     total_distance_upwind, total_distance_reaching, total_distance_running,
                     total_time_upwind, total_time_reaching, total_time_running, uuid
              FROM trips
              ORDER BY end_timestamp DESC
              LIMIT 1",
            (),
        )?;

        if let Some(mut row) = row {
            let id: i64 = row.take("id").ok_or("Missing id")?;
            let description: String = row.take("description").ok_or("Missing description")?;
            let start_ts: String = row.take("start_ts").ok_or("Missing start_ts")?;
            let end_ts: String = row.take("end_ts").ok_or("Missing end_ts")?;
            let total_distance_sailed: f64 = row
                .take("total_distance_sailed")
                .ok_or("Missing total_distance_sailed")?;
            let total_distance_motoring: f64 = row
                .take("total_distance_motoring")
                .ok_or("Missing total_distance_motoring")?;
            let total_time_sailing: u64 = row
                .take("total_time_sailing")
                .ok_or("Missing total_time_sailing")?;
            let total_time_motoring: u64 = row
                .take("total_time_motoring")
                .ok_or("Missing total_time_moored")?;
            let total_time_moored: u64 = row
                .take("total_time_moored")
                .ok_or("Missing total_time_moored")?;
            let total_distance_upwind: f64 = row
                .take("total_distance_upwind")
                .ok_or("Missing total_distance_upwind")?;
            let total_distance_reaching: f64 = row
                .take("total_distance_reaching")
                .ok_or("Missing total_distance_reaching")?;
            let total_distance_running: f64 = row
                .take("total_distance_running")
                .ok_or("Missing total_distance_running")?;
            let total_time_upwind: u64 = row
                .take("total_time_upwind")
                .ok_or("Missing total_time_upwind")?;
            let total_time_reaching: u64 = row
                .take("total_time_reaching")
                .ok_or("Missing total_time_reaching")?;
            let total_time_running: u64 = row
                .take("total_time_running")
                .ok_or("Missing total_time_running")?;
            let uuid: Option<String> = row.take("uuid").unwrap_or(None);

            // Parse timestamps - remove 'Z' suffix and parse ISO 8601 format
            let start_ts_clean = start_ts.trim_end_matches('Z');
            let end_ts_clean = end_ts.trim_end_matches('Z');
            let start_dt = NaiveDateTime::parse_from_str(start_ts_clean, "%Y-%m-%dT%H:%M:%S%.f")?;
            let end_dt = NaiveDateTime::parse_from_str(end_ts_clean, "%Y-%m-%dT%H:%M:%S%.f")?;

            // Convert to SystemTime then to Instant (approximate)
            let start_datetime =
                chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(start_dt, chrono::Utc);
            let end_datetime =
                chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(end_dt, chrono::Utc);
            let start_timestamp = SystemTime::from(start_datetime);
            let end_timestamp = SystemTime::from(end_datetime);

            Ok(Some(Trip {
                id: Some(id),
                uuid: uuid.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                description,
                start_timestamp,
                end_timestamp,
                total_distance_sailed,
                total_distance_motoring,
                total_time_sailing,
                total_time_motoring,
                total_time_moored,
                total_distance_upwind,
                total_distance_reaching,
                total_distance_running,
                total_time_upwind,
                total_time_reaching,
                total_time_running,
            }))
        } else {
            Ok(None)
        }
    }

    /// Get the last written record from vessel_status table
    /// Returns the most recent vessel status record as a VesselStatusOperation
    pub fn get_last_vessel_status(&self) -> Result<Option<VesselStatusOperation>, Box<dyn Error>> {
        use crate::position_utils::Position;

        let mut conn = self.pool.get_conn()?;

        let row: Option<mysql::Row> = conn.query_first(
            r"SELECT
                timestamp,
                latitude,
                longitude,
                average_speed_kn,
                max_speed_kn,
                is_moored,
                engine_on,
                total_distance_nm,
                total_time_ms,
                average_wind_speed_kn,
                average_wind_angle_deg,
                cog_deg,
                average_heading_deg,
                average_apparent_wind_speed_kn,
                average_apparent_wind_angle_deg
             FROM vessel_status
             ORDER BY timestamp DESC
             LIMIT 1",
        )?;

        if let Some(row) = row {
            let timestamp_str: String = row.get(0).ok_or("Failed to get timestamp")?;
            let latitude: Option<f64> = row.get_opt(1).and_then(|v| v.ok()).flatten();
            let longitude: Option<f64> = row.get_opt(2).and_then(|v| v.ok()).flatten();
            let average_speed_kn: Option<f64> = row.get_opt(3).and_then(|v| v.ok()).flatten();
            let max_speed_kn: Option<f64> = row.get_opt(4).and_then(|v| v.ok()).flatten();
            let is_moored: bool = row.get(5).ok_or("Failed to get is_moored")?;
            let engine_on_u8: u8 = row.get(6).ok_or("Failed to get engine_on")?;
            let engine_on = crate::utilities::EngineStatus::from_u8(engine_on_u8);
            let total_distance_nm: Option<f64> = row.get_opt(7).and_then(|v| v.ok()).flatten();
            let total_time_ms: u64 = row.get(8).ok_or("Failed to get total_time_ms")?;
            let wind_speed_kn: Option<f64> = row.get_opt(9).and_then(|v| v.ok()).flatten();
            let wind_angle_deg: Option<f64> = row.get_opt(10).and_then(|v| v.ok()).flatten();
            let cog_deg: Option<f64> = row.get_opt(11).and_then(|v| v.ok()).flatten();
            let average_heading_deg: Option<f64> = row.get_opt(12).and_then(|v| v.ok()).flatten();
            let apparent_wind_speed_kn: Option<f64> = row.get_opt(13).and_then(|v| v.ok()).flatten();
            let apparent_wind_angle_deg: Option<f64> = row.get_opt(14).and_then(|v| v.ok()).flatten();

            // Convert timestamp string to Instant via SystemTime
            let ts_clean = timestamp_str.trim_end_matches('Z');
            let dt = NaiveDateTime::parse_from_str(ts_clean, "%Y-%m-%d %H:%M:%S%.f")?;
            let datetime =
                chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(dt, chrono::Utc);
            let system_time = SystemTime::from(datetime);
            let timestamp = system_time
                .elapsed()
                .map(|d| std::time::Instant::now() - d)
                .unwrap_or_else(|_| std::time::Instant::now());

            Ok(Some(VesselStatusOperation {
                timestamp,
                position: Position {
                    latitude: latitude.unwrap_or(0.0),
                    longitude: longitude.unwrap_or(0.0),
                },
                average_speed_kn: average_speed_kn.unwrap_or(0.0),
                max_speed_kn: max_speed_kn.unwrap_or(0.0),
                is_moored,
                engine_on,
                total_distance_nm: total_distance_nm.unwrap_or(0.0),
                total_time_ms,
                wind_speed_kn,
                wind_speed_variance: None,
                wind_angle_deg,
                wind_angle_variance: None,
                apparent_wind_speed_kn,
                apparent_wind_angle_deg,
                cog_deg,
                average_heading_deg,
                wind_correction_table_id: None,
            }))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_helpers::{
        add_test_trip, assert_approx_equal, fetch_vessel_status_by_timestamp, setup_db,
    };
    use crate::db::types::TripOperation;
    use crate::position_utils::Position;
    use crate::trip::Trip;
    use crate::utilities::EngineStatus;
    use mysql::prelude::Queryable;

    #[test]
    fn test_storable_speed_kn_clamps_to_decimal_4_2_range() {
        assert_eq!(storable_speed_kn(6.5), 6.5);
        assert_eq!(storable_speed_kn(99.99), 99.99);
        assert_eq!(storable_speed_kn(150.0), 99.99);
        assert_eq!(storable_speed_kn(-150.0), -99.99);
    }
    use std::ops::Add;
    use std::time::{Duration, Instant, SystemTime};

    fn make_status_op() -> VesselStatusOperation {
        let ts = Instant::now() - Duration::from_secs(3600);
        VesselStatusOperation {
            timestamp: ts,
            position: Position {
                latitude: 51.5,
                longitude: -0.1,
            },
            average_speed_kn: 6.5,
            max_speed_kn: 8.2,
            is_moored: false,
            engine_on: EngineStatus::Off,
            total_distance_nm: 1.2,
            total_time_ms: 600_000,
            wind_speed_kn: Some(12.0),
            wind_speed_variance: None,
            wind_angle_deg: Some(45.0),
            wind_angle_variance: None,
            apparent_wind_speed_kn: None,
            apparent_wind_angle_deg: None,
            cog_deg: Some(90.0),
            average_heading_deg: Some(92.0),
            wind_correction_table_id: None,
        }
    }

    #[test]
    #[ignore]
    fn status_writes_wind_correction_table_id() {
        let db = setup_db();
        for table_id in [Some(0x5330A1DE_u32), None] {
            let mut op = make_status_op();
            op.timestamp += Duration::from_secs(if table_id.is_some() { 0 } else { 30 });
            op.wind_correction_table_id = table_id;
            db.insert_status_and_trip(&op, &TripOperation::None).unwrap();
            let ts = chrono::DateTime::<chrono::Utc>::from(dirty_instant_to_systemtime(op.timestamp));
            let mut conn = db.pool.get_conn().unwrap();
            let stored: Option<Option<u32>> = conn
                .exec_first(
                    "SELECT wind_correction_table_id FROM vessel_status WHERE timestamp = :ts",
                    params! { "ts" => ts.format("%Y-%m-%d %H:%M:%S%.3f").to_string() },
                )
                .unwrap();
            assert_eq!(stored, Some(table_id));
        }
    }

    #[test]
    #[ignore]
    fn test_insert_status_no_trip_operation() {
        let db = setup_db();
        let op = make_status_op();
        let result = db
            .insert_status_and_trip(&op, &TripOperation::None)
            .unwrap();
        assert!(result.is_none());
        // vessel_status row was inserted
        let ts_sys = dirty_instant_to_systemtime(op.timestamp);
        let record = fetch_vessel_status_by_timestamp(&db, ts_sys).unwrap();
        assert!(record.is_some(), "vessel_status row should exist");
        // trips table stays empty
        let mut conn = db.pool.get_conn().unwrap();
        let count: u64 = conn
            .query_first("SELECT COUNT(*) FROM trips")
            .unwrap()
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    #[ignore]
    fn test_insert_status_creates_trip() {
        let db = setup_db();
        let op = make_status_op();
        let ts_sys = dirty_instant_to_systemtime(op.timestamp);
        let trip = Trip::new(ts_sys, "Test Create".to_string());
        let result = db
            .insert_status_and_trip(&op, &TripOperation::CreateTrip(trip))
            .unwrap();
        let trip_id = result.expect("CreateTrip should return Some(id)");
        assert!(trip_id > 0);
        // Both rows exist
        let record = fetch_vessel_status_by_timestamp(&db, ts_sys).unwrap();
        assert!(record.is_some(), "vessel_status row should exist");
        let mut conn = db.pool.get_conn().unwrap();
        let count: u64 = conn
            .query_first("SELECT COUNT(*) FROM trips")
            .unwrap()
            .unwrap();
        assert_eq!(count, 1);
        let desc: String = conn
            .exec_first(
                "SELECT description FROM trips WHERE id = :id",
                mysql::params! { "id" => trip_id },
            )
            .unwrap()
            .unwrap();
        assert_eq!(desc, "Test Create");
    }

    #[test]
    #[ignore]
    fn test_insert_status_creates_trip_persists_point_of_sail() {
        let db = setup_db();
        let op = make_status_op(); // wind_angle_deg: Some(45.0) -> upwind (folded 45 <= 60)
        let ts_sys = dirty_instant_to_systemtime(op.timestamp);
        let mut trip = Trip::new(ts_sys, "POS Test".to_string());
        trip.update(
            ts_sys,
            op.total_distance_nm,
            op.total_time_ms,
            op.engine_on,
            op.is_moored,
            op.wind_angle_deg,
        );
        let result = db
            .insert_status_and_trip(&op, &TripOperation::CreateTrip(trip))
            .unwrap();
        let trip_id = result.expect("CreateTrip should return Some(id)");

        let mut conn = db.pool.get_conn().unwrap();
        let row: (f64, f64, f64, u64, u64, u64) = conn
            .exec_first(
                "SELECT total_distance_upwind, total_distance_reaching, total_distance_running,
                        total_time_upwind, total_time_reaching, total_time_running
                 FROM trips WHERE id = :id",
                mysql::params! { "id" => trip_id },
            )
            .unwrap()
            .unwrap();
        assert_approx_equal(row.0, 1.2, 0.001, "total_distance_upwind");
        assert_approx_equal(row.1, 0.0, 0.001, "total_distance_reaching");
        assert_approx_equal(row.2, 0.0, 0.001, "total_distance_running");
        assert_eq!(row.3, 600_000, "total_time_upwind");
        assert_eq!(row.4, 0, "total_time_reaching");
        assert_eq!(row.5, 0, "total_time_running");
    }

    #[test]
    #[ignore]
    fn test_insert_status_updates_trip() {
        let db = setup_db();
        let now = SystemTime::now();
        let trip_id = add_test_trip(
            &db,
            "Original".to_string(),
            now,
            now.add(Duration::from_secs(3600)),
            1.0,
            0.0,
            3600000,
            0,
            0,
        )
        .unwrap();
        let op = make_status_op();
        let mut trip = Trip::new(now, "Updated".to_string());
        trip.id = Some(trip_id as i64);
        trip.total_distance_sailed = 5.5;
        trip.end_timestamp = now.add(Duration::from_secs(7200));
        let result = db
            .insert_status_and_trip(&op, &TripOperation::UpdateTrip(trip))
            .unwrap();
        assert!(result.is_none(), "UpdateTrip should return None");
        // Still exactly 1 trip row — no duplicate
        let mut conn = db.pool.get_conn().unwrap();
        let count: u64 = conn
            .query_first("SELECT COUNT(*) FROM trips")
            .unwrap()
            .unwrap();
        assert_eq!(count, 1);
        // Distance was updated
        let dist: f64 = conn
            .exec_first(
                "SELECT total_distance_sailed FROM trips WHERE id = :id",
                mysql::params! { "id" => trip_id },
            )
            .unwrap()
            .unwrap();
        assert_approx_equal(dist, 5.5, 0.001, "total_distance_sailed should be updated");
    }

    #[test]
    #[ignore]
    fn test_insert_status_fields_persisted() {
        let db = setup_db();
        let op = make_status_op();
        let ts_sys = dirty_instant_to_systemtime(op.timestamp);
        db.insert_status_and_trip(&op, &TripOperation::None)
            .unwrap();
        let rec = fetch_vessel_status_by_timestamp(&db, ts_sys)
            .unwrap()
            .unwrap();
        assert_approx_equal(rec.latitude.unwrap_or(0.0), 51.5, 0.001, "latitude");
        assert_approx_equal(rec.longitude.unwrap_or(0.0), -0.1, 0.001, "longitude");
        assert_approx_equal(rec.average_speed_kn, 6.5, 0.001, "average_speed_kn");
        assert_approx_equal(rec.total_distance_nm, 1.2, 0.001, "total_distance_nm");
        assert!(!rec.is_moored, "is_moored should be false");
    }

    #[test]
    #[ignore]
    fn test_insert_status_and_trip_update_bumps_version() {
        let db = setup_db();
        let t = SystemTime::now();
        let trip_id: u32 = add_test_trip(
            &db,
            "Live Trip".to_string(),
            t,
            t.add(Duration::from_secs(1800)),
            0.0,
            0.0,
            0,
            0,
            0,
        )
        .expect("add_test_trip failed");

        let status_op = VesselStatusOperation {
            timestamp: std::time::Instant::now(),
            position: Position {
                latitude: 43.0,
                longitude: 11.0,
            },
            average_speed_kn: 5.0,
            max_speed_kn: 6.0,
            is_moored: false,
            engine_on: EngineStatus::Off,
            total_distance_nm: 1.0,
            total_time_ms: 1800,
            wind_speed_kn: None,
            wind_speed_variance: None,
            wind_angle_deg: None,
            wind_angle_variance: None,
            apparent_wind_speed_kn: None,
            apparent_wind_angle_deg: None,
            cog_deg: None,
            average_heading_deg: None,
            wind_correction_table_id: None,
        };
        let trip = Trip {
            id: Some(trip_id as i64),
            uuid: uuid::Uuid::new_v4().to_string(),
            description: "Live Trip".to_string(),
            start_timestamp: t,
            end_timestamp: t.add(Duration::from_secs(2400)),
            total_distance_sailed: 1.0,
            total_distance_motoring: 0.0,
            total_time_sailing: 2400,
            total_time_motoring: 0,
            total_time_moored: 0,
            total_distance_upwind: 0.0,
            total_distance_reaching: 0.0,
            total_distance_running: 0.0,
            total_time_upwind: 0,
            total_time_reaching: 0,
            total_time_running: 0,
        };
        let trip_operation = TripOperation::UpdateTrip(trip);

        db.insert_status_and_trip(&status_op, &trip_operation)
            .expect("insert_status_and_trip failed");

        let mut conn = db.pool.get_conn().unwrap();
        let version: u64 = conn
            .exec_first(
                "SELECT version FROM trips WHERE id = :id",
                mysql::params! { "id" => trip_id },
            )
            .unwrap()
            .unwrap();
        assert_eq!(version, 2, "advancing the live trip must bump version");
    }
}
