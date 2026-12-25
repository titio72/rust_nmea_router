//! History of the masthead wind sensor's correction tables (PGN 130900): one row per change.

use crate::db::types::VesselDatabase;
use mysql::params;
use mysql::prelude::Queryable;
use nmea2k::pgns::WindCorrectionTable;
use serde_json::json;
use std::error::Error;

/// The table's rows as stored in `wind_correction_table.rows_json`:
/// `[{"aws_kn", "anchors": [{"angle_deg", "da_deg", "ds_kn"} x3]}]`.
pub fn correction_rows_json(table: &WindCorrectionTable) -> String {
    let rows: Vec<serde_json::Value> = table
        .rows
        .iter()
        .map(|row| {
            json!({
                "aws_kn": row.aws_kn,
                "anchors": row.anchors.iter().map(|a| json!({
                    "angle_deg": a.angle_deg,
                    "da_deg": a.da_deg,
                    "ds_kn": a.ds_kn,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    serde_json::Value::Array(rows).to_string()
}

impl VesselDatabase {
    /// Appends a table version to the history. The caller decides when the table changed.
    pub fn insert_wind_correction_table(
        &self,
        table: &WindCorrectionTable,
        first_seen: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), Box<dyn Error>> {
        let mut conn = self.pool.get_conn()?;
        conn.exec_drop(
            r"INSERT INTO wind_correction_table (first_seen, table_id, enabled, rows_json)
              VALUES (:first_seen, :table_id, :enabled, :rows_json)",
            params! {
                "first_seen" => first_seen.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
                "table_id" => table.table_id,
                "enabled" => table.enabled,
                "rows_json" => correction_rows_json(table),
            },
        )?;
        Ok(())
    }

    /// The `table_id` of the newest stored table version, `None` if none was ever stored.
    /// Newest by `first_seen`: tables added by a trip import are older but get higher ids.
    pub fn get_last_wind_correction_table_id(&self) -> Result<Option<u32>, Box<dyn Error>> {
        let mut conn = self.pool.get_conn()?;
        Ok(conn.query_first(
            "SELECT table_id FROM wind_correction_table ORDER BY first_seen DESC, id DESC LIMIT 1",
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_helpers::setup_db;
    use mysql::prelude::Queryable;

    const A: u32 = 0xA2A00EB5;
    const GOLDEN_HEX: &str = "FE9F0102B50EA0A203023C002DC4FF00005FD8FF000096ECFF0000640028DDFF00005FF6FF00009614000500";

    /// The firmware's shared golden table (`n2k_wind/test/vectors/wind_correction_v2.json`).
    fn golden() -> WindCorrectionTable {
        let bytes: Vec<u8> = (0..GOLDEN_HEX.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&GOLDEN_HEX[i..i + 2], 16).unwrap())
            .collect();
        WindCorrectionTable::from_bytes(&bytes).unwrap()
    }

    fn with_id(table_id: u32) -> WindCorrectionTable {
        WindCorrectionTable { table_id, ..golden() }
    }

    #[test]
    fn rows_json_shape() {
        let v: serde_json::Value = serde_json::from_str(&correction_rows_json(&golden())).unwrap();
        assert_eq!(v[0]["aws_kn"], 6.0);
        assert!(v[0].get("tws_kn").is_none());
        assert_eq!(
            v[1]["anchors"][2],
            serde_json::json!({"angle_deg": 150, "da_deg": 2.0, "ds_kn": 0.5})
        );
        assert_eq!(v.as_array().unwrap().len(), 2);
    }

    #[test]
    #[ignore]
    fn last_table_id_empty_then_newest() {
        let db = setup_db();
        assert_eq!(db.get_last_wind_correction_table_id().unwrap(), None);
        let now = chrono::Utc::now();
        for id in [A, 0x41D912FF, A] {
            db.insert_wind_correction_table(&with_id(id), now).unwrap();
        }
        assert_eq!(db.get_last_wind_correction_table_id().unwrap(), Some(A));
        let mut conn = db.pool.get_conn().unwrap();
        let count: Option<u64> = conn.query_first("SELECT COUNT(*) FROM wind_correction_table").unwrap();
        assert_eq!(count, Some(3));
    }

    /// Imported (older) tables get higher ids than the ones the router stored itself, so the
    /// current table is the newest by `first_seen`, not by `id`.
    #[test]
    #[ignore]
    fn last_table_id_is_newest_by_first_seen() {
        let db = setup_db();
        let now = chrono::Utc::now();
        db.insert_wind_correction_table(&with_id(A), now).unwrap();
        db.insert_wind_correction_table(&with_id(0x41D912FF), now - chrono::Duration::days(30))
            .unwrap();
        assert_eq!(db.get_last_wind_correction_table_id().unwrap(), Some(A));
    }

    #[test]
    #[ignore]
    fn stored_rows_json_round_trips() {
        let db = setup_db();
        db.insert_wind_correction_table(&golden(), chrono::Utc::now()).unwrap();
        let mut conn = db.pool.get_conn().unwrap();
        let ds: Option<f64> = conn
            .query_first("SELECT JSON_EXTRACT(rows_json, '$[1].anchors[2].ds_kn') FROM wind_correction_table")
            .unwrap();
        assert_eq!(ds, Some(0.5));
        let enabled: Option<bool> = conn.query_first("SELECT enabled FROM wind_correction_table").unwrap();
        assert_eq!(enabled, Some(true));
    }
}
