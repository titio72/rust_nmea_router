use crate::db::operations::vessel_status::storable_speed_kn;
use crate::db::types::VesselDatabase;
use crate::error::AppError;
use mysql::params;
use tracing::info;
use mysql::prelude::Queryable;

// ---------------------------------------------------------------------------
// Typed structs for export serialization.
// Using #[derive(serde::Serialize)] avoids building a serde_json::Value tree
// (~100 K heap-allocated nodes for a long trip), which was the primary
// performance bottleneck on low-power hardware.
// ---------------------------------------------------------------------------

#[derive(serde::Serialize)]
struct ExportTrip {
    id: i64,
    uuid: Option<String>,
    #[serde(rename = "desc")]
    description: String,
    #[serde(rename = "start")]
    start_timestamp: String,
    #[serde(rename = "end")]
    end_timestamp: String,
    #[serde(rename = "dist_sail")]
    total_distance_sailed: f64,
    #[serde(rename = "dist_motor")]
    total_distance_motoring: f64,
    #[serde(rename = "t_sail")]
    total_time_sailing: u64,
    #[serde(rename = "t_motor")]
    total_time_motoring: u64,
    #[serde(rename = "t_moor")]
    total_time_moored: u64,
    #[serde(rename = "ver")]
    version: u64,
}

#[derive(serde::Serialize)]
struct ExportVesselStatus {
    #[serde(rename = "ts")]
    timestamp: String,
    #[serde(rename = "lat")]
    latitude: Option<f64>,
    #[serde(rename = "lon")]
    longitude: Option<f64>,
    #[serde(rename = "sog")]
    average_speed_kn: Option<f64>,
    #[serde(rename = "sog_max")]
    max_speed_kn: Option<f64>,
    #[serde(rename = "moor")]
    is_moored: bool,
    #[serde(rename = "eng")]
    engine_on: u8,
    #[serde(rename = "dist")]
    total_distance_nm: Option<f64>,
    #[serde(rename = "dur")]
    total_time_ms: Option<u64>,
    #[serde(rename = "tws")]
    average_wind_speed_kn: Option<f64>,
    #[serde(rename = "twa")]
    average_wind_angle_deg: Option<f64>,
    #[serde(rename = "aws")]
    average_apparent_wind_speed_kn: Option<f64>,
    #[serde(rename = "awa")]
    average_apparent_wind_angle_deg: Option<f64>,
    #[serde(rename = "cog")]
    cog_deg: Option<f64>,
    #[serde(rename = "hdg")]
    average_heading_deg: Option<f64>,
    /// Wind correction table that corrected this row's wind; omitted for raw wind.
    #[serde(rename = "wct", skip_serializing_if = "Option::is_none")]
    wind_correction_table_id: Option<u32>,
}

/// A wind correction table version referenced by the trip's rows.
#[derive(serde::Serialize)]
struct ExportWindCorrectionTable {
    #[serde(rename = "id")]
    table_id: u32,
    /// The earliest `first_seen` of this table on the exporting side.
    #[serde(rename = "seen")]
    first_seen: String,
    #[serde(rename = "en")]
    enabled: bool,
    /// `rows_json` as stored, embedded as JSON (not a string).
    rows: serde_json::Value,
}

#[derive(serde::Serialize)]
struct ExportEnvMetric {
    #[serde(rename = "ts")]
    timestamp: String,
    #[serde(rename = "mid")]
    metric_id: u8,
    #[serde(rename = "avg")]
    value_avg: Option<f32>,
    #[serde(rename = "max")]
    value_max: Option<f32>,
    #[serde(rename = "min")]
    value_min: Option<f32>,
    unit: Option<String>,
}

#[derive(serde::Serialize)]
struct ExportMetadata {
    #[serde(rename = "at")]
    generated_at: String,
    #[serde(rename = "tid")]
    trip_id: i64,
}

#[derive(serde::Serialize)]
struct ExportData {
    trip: ExportTrip,
    #[serde(rename = "vs")]
    vessel_statuses: Vec<ExportVesselStatus>,
    #[serde(rename = "em")]
    environmental_metrics: Vec<ExportEnvMetric>,
    /// The correction tables the rows' `wct` ids refer to; omitted when the trip has none.
    #[serde(rename = "wct", skip_serializing_if = "Vec::is_empty")]
    wind_correction_tables: Vec<ExportWindCorrectionTable>,
    #[serde(rename = "meta")]
    export_metadata: ExportMetadata,
}

// Converts a mysql::Value::Date (returned for DATETIME(3) columns via prepared
// statements) to an ISO-8601 UTC string without calling DATE_FORMAT in SQL.
// Also handles Value::Bytes for the text-protocol fallback path.
fn mysql_datetime_to_iso(val: &mysql::Value) -> Result<String, AppError> {
    match val {
        mysql::Value::Date(year, month, day, hour, minute, second, micros) => {
            let millis = *micros / 1000;
            Ok(format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
                year, month, day, hour, minute, second, millis
            ))
        }
        mysql::Value::Bytes(b) => {
            // Text-protocol path: "YYYY-MM-DD HH:MM:SS.mmm" → ISO 8601
            let s = std::str::from_utf8(b)?;
            Ok(s.replacen(' ', "T", 1) + "Z")
        }
        other => Err(AppError::Database(format!(
            "Unexpected MySQL value type for timestamp: {:?}",
            other
        ))),
    }
}

impl VesselDatabase {
    /// Serialize a trip and all its data to a compact JSON string (same format as export_trip).
    pub fn export_trip_to_string(&self, trip_id: i64) -> Result<String, AppError> {
        let mut conn = self.pool.get_conn()?;

        // Step 1: Fetch the trip record.
        // Raw DATETIME(3) columns are read directly; mysql_datetime_to_iso formats
        // them in Rust, avoiding DATE_FORMAT() calls on the server side.
        let trip_row: Option<mysql::Row> = conn.exec_first(
            "SELECT id, start_timestamp, end_timestamp,
                    description, total_distance_sailed,
                    total_distance_motoring, total_time_sailing, total_time_motoring,
                    total_time_moored, uuid, version
             FROM trips WHERE id = :id",
            params! { "id" => trip_id },
        )?;

        let trip_row = trip_row.ok_or(AppError::Database("Trip not found".to_string()))?;

        let trip_id_fetched: i64    = trip_row.get(0).ok_or(AppError::Database("Missing id".to_string()))?;
        let start_ts: mysql::Value  = trip_row.get(1).ok_or(AppError::Database("Missing start_timestamp".to_string()))?;
        let end_ts: mysql::Value    = trip_row.get(2).ok_or(AppError::Database("Missing end_timestamp".to_string()))?;
        let description: String     = trip_row.get(3).ok_or(AppError::Database("Missing description".to_string()))?;
        let total_distance_sailed:   f64 = trip_row.get(4).ok_or(AppError::Database("Missing total_distance_sailed".to_string()))?;
        let total_distance_motoring: f64 = trip_row.get(5).ok_or(AppError::Database("Missing total_distance_motoring".to_string()))?;
        let total_time_sailing:  u64 = trip_row.get(6).ok_or(AppError::Database("Missing total_time_sailing".to_string()))?;
        let total_time_motoring: u64 = trip_row.get(7).ok_or(AppError::Database("Missing total_time_motoring".to_string()))?;
        let total_time_moored:   u64 = trip_row.get(8).ok_or(AppError::Database("Missing total_time_moored".to_string()))?;
        let trip_uuid: Option<String> = trip_row.get(9).unwrap_or(None);
        let version: u64 = trip_row.get(10).ok_or(AppError::Database("Missing version".to_string()))?;

        let start_ts_str = mysql_datetime_to_iso(&start_ts)?;
        let end_ts_str   = mysql_datetime_to_iso(&end_ts)?;

        // Release the first connection before acquiring two more for parallel queries.
        drop(conn);

        // Steps 2 & 3: Fetch vessel_status and environmental_data concurrently.
        // Each thread gets its own connection from the pool so both queries run
        // simultaneously instead of sequentially.
        let pool_vs  = self.pool.clone();
        let pool_em  = self.pool.clone();
        let start_vs = start_ts.clone();
        let end_vs   = end_ts.clone();
        let start_em = start_ts.clone();
        let end_em   = end_ts.clone();

        let (vs_result, em_result) = std::thread::scope(|s| {
            let vs = s.spawn(move || -> Result<Vec<mysql::Row>, AppError> {
                let mut conn = pool_vs.get_conn()?;
                Ok(conn.exec(
                    "SELECT timestamp, latitude, longitude, average_speed_kn, max_speed_kn,
                             is_moored, engine_on, total_distance_nm, total_time_ms,
                             average_wind_speed_kn, average_wind_angle_deg, cog_deg,
                             average_heading_deg,
                             average_apparent_wind_speed_kn, average_apparent_wind_angle_deg,
                             wind_correction_table_id
                     FROM vessel_status
                     WHERE timestamp >= :start_ts AND timestamp <= :end_ts
                     ORDER BY timestamp ASC",
                    params! { "start_ts" => start_vs, "end_ts" => end_vs },
                )?)
            });

            let em = s.spawn(move || -> Result<Vec<mysql::Row>, AppError> {
                let mut conn = pool_em.get_conn()?;
                Ok(conn.exec(
                    "SELECT timestamp, metric_id, value_avg, value_max, value_min, unit
                     FROM environmental_data
                     WHERE timestamp >= :start_ts AND timestamp <= :end_ts
                     ORDER BY timestamp ASC",
                    params! { "start_ts" => start_em, "end_ts" => end_em },
                )?)
            });

            (vs.join(), em.join())
        });

        let vessel_rows = vs_result
            .map_err(|_| AppError::Database("vessel_status query thread panicked".to_string()))??;
        let env_rows = em_result
            .map_err(|_| AppError::Database("environmental_data query thread panicked".to_string()))??;

        // Step 4: Map raw rows into typed structs.
        // Struct serialization via serde avoids allocating a serde_json::Value
        // node for every field of every row.
        let mut vessel_statuses: Vec<ExportVesselStatus> = Vec::with_capacity(vessel_rows.len());
        for row in vessel_rows {
            let ts_val: mysql::Value = row.get(0).ok_or(AppError::Database("Missing timestamp in vessel_status".to_string()))?;
            vessel_statuses.push(ExportVesselStatus {
                timestamp:              mysql_datetime_to_iso(&ts_val)?,
                latitude:               row.get_opt(1).and_then(|v| v.ok()).flatten(),
                longitude:              row.get_opt(2).and_then(|v| v.ok()).flatten(),
                average_speed_kn:       row.get_opt(3).and_then(|v| v.ok()).flatten(),
                max_speed_kn:           row.get_opt(4).and_then(|v| v.ok()).flatten(),
                is_moored:              row.get(5).ok_or(AppError::Database("Missing is_moored".to_string()))?,
                engine_on:              row.get(6).ok_or(AppError::Database("Missing engine_on".to_string()))?,
                total_distance_nm:      row.get_opt(7).and_then(|v| v.ok()).flatten(),
                total_time_ms:          row.get_opt(8).and_then(|v| v.ok()).flatten(),
                average_wind_speed_kn:  row.get_opt(9).and_then(|v| v.ok()).flatten(),
                average_wind_angle_deg: row.get_opt(10).and_then(|v| v.ok()).flatten(),
                cog_deg:                row.get_opt(11).and_then(|v| v.ok()).flatten(),
                average_heading_deg:    row.get_opt(12).and_then(|v| v.ok()).flatten(),
                average_apparent_wind_speed_kn:  row.get_opt(13).and_then(|v| v.ok()).flatten(),
                average_apparent_wind_angle_deg: row.get_opt(14).and_then(|v| v.ok()).flatten(),
                wind_correction_table_id: row.get_opt(15).and_then(|v| v.ok()).flatten(),
            });
        }

        // The correction tables the rows refer to (a handful at most per trip). Equal
        // table_ids have equal content (it is a content CRC); the earliest version is exported.
        let mut table_ids: Vec<u32> = vessel_statuses
            .iter()
            .filter_map(|v| v.wind_correction_table_id)
            .collect();
        table_ids.sort_unstable();
        table_ids.dedup();
        let mut wind_correction_tables = Vec::with_capacity(table_ids.len());
        if !table_ids.is_empty() {
            let mut conn = self.pool.get_conn()?;
            for table_id in table_ids {
                let row: Option<(mysql::Value, bool, String)> = conn.exec_first(
                    "SELECT first_seen, enabled, rows_json FROM wind_correction_table
                     WHERE table_id = :table_id ORDER BY first_seen ASC, id ASC LIMIT 1",
                    params! { "table_id" => table_id },
                )?;
                match row {
                    Some((first_seen, enabled, rows_json)) => {
                        wind_correction_tables.push(ExportWindCorrectionTable {
                            table_id,
                            first_seen: mysql_datetime_to_iso(&first_seen)?,
                            enabled,
                            rows: serde_json::from_str(&rows_json)?,
                        })
                    }
                    None => tracing::warn!(
                        "Export of trip {}: wind correction table {:08X} is referenced but not stored",
                        trip_id, table_id
                    ),
                }
            }
        }

        let mut env_metrics: Vec<ExportEnvMetric> = Vec::with_capacity(env_rows.len());
        for row in env_rows {
            let ts_val: mysql::Value = row.get(0).ok_or(AppError::Database("Missing timestamp in environmental_data".to_string()))?;
            env_metrics.push(ExportEnvMetric {
                timestamp: mysql_datetime_to_iso(&ts_val)?,
                metric_id: row.get(1).ok_or(AppError::Database("Missing metric_id".to_string()))?,
                value_avg: row.get_opt(2).and_then(|v| v.ok()).flatten(),
                value_max: row.get_opt(3).and_then(|v| v.ok()).flatten(),
                value_min: row.get_opt(4).and_then(|v| v.ok()).flatten(),
                unit:      row.get_opt(5).and_then(|v| v.ok()).flatten(),
            });
        }

        let export_data = ExportData {
            trip: ExportTrip {
                id: trip_id_fetched,
                uuid: trip_uuid,
                description,
                start_timestamp: start_ts_str,
                end_timestamp: end_ts_str,
                total_distance_sailed,
                total_distance_motoring,
                total_time_sailing,
                total_time_motoring,
                total_time_moored,
                version,
            },
            vessel_statuses,
            environmental_metrics: env_metrics,
            wind_correction_tables,
            export_metadata: ExportMetadata {
                generated_at: chrono::Utc::now().to_rfc3339(),
                trip_id,
            },
        };

        Ok(serde_json::to_string(&export_data)?)
    }

    pub fn export_trip<P: AsRef<std::path::Path>>(&self, trip_id: i64, output_path: P) -> Result<(), AppError> {
        use std::fs::File;
        use std::io::BufWriter;

        let json = self.export_trip_to_string(trip_id)?;

        if let Some(parent) = std::path::Path::new(output_path.as_ref()).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        // BufWriter batches small writes into fewer syscalls.
        let file = File::create(&output_path)?;
        file.metadata()?; // ensure file is created
        let mut writer = BufWriter::new(file);
        std::io::Write::write_all(&mut writer, json.as_bytes())?;

        info!("Trip {} exported successfully to: {}", trip_id, output_path.as_ref().display());
        Ok(())
    }

    pub fn import_trip(&self, json_data: &str, is_sync: bool) -> Result<i64, AppError> {
        use serde_json::Value;
        
        let json: Value = serde_json::from_str(json_data)?;
        
        let trip = &json["trip"];
        let vessel_statuses = &json["vs"];
        let env_metrics = &json["em"];
        let wind_correction_tables = &json["wct"];
        
        let description = trip["desc"].as_str()
            .ok_or(AppError::Database("Missing or invalid trip.desc".to_string()))?;
        let start_ts_str = trip["start"].as_str()
            .ok_or(AppError::Database("Missing or invalid trip.start".to_string()))?;
        let end_ts_str = trip["end"].as_str()
            .ok_or(AppError::Database("Missing or invalid trip.end".to_string()))?;
        let total_distance_sailed = trip["dist_sail"].as_f64()
            .ok_or(AppError::Database("Missing or invalid trip.dist_sail".to_string()))?;
        let total_distance_motoring = trip["dist_motor"].as_f64()
            .ok_or(AppError::Database("Missing or invalid trip.dist_motor".to_string()))?;
        let total_time_sailing = trip["t_sail"].as_u64()
            .ok_or(AppError::Database("Missing or invalid trip.t_sail".to_string()))?;
        let total_time_motoring = trip["t_motor"].as_u64()
            .ok_or(AppError::Database("Missing or invalid trip.t_motor".to_string()))?;
        let total_time_moored = trip["t_moor"].as_u64()
            .ok_or(AppError::Database("Missing or invalid trip.t_moor".to_string()))?;
        let import_uuid: Option<&str> = trip["uuid"].as_str();

        // Validate the sync-mode version field before any mutation happens (in
        // particular, before the UUID-match delete below). A malformed sync
        // payload must error out with the existing trip left intact, not after
        // it has already been deleted.
        let payload_version: Option<u64> = trip["ver"].as_u64();
        if is_sync && payload_version.is_none() {
            return Err(AppError::Database("Missing or invalid trip.ver in sync payload".to_string()));
        }

        let mut conn = self.pool.get_conn()?;
        
        let new_trip_start = chrono::DateTime::parse_from_rfc3339(start_ts_str)
            .map_err(|e| AppError::Database(format!("Invalid start_timestamp format: {}", e)))?;

        let mut existing_version: Option<u64> = None;
        let mut existing_no_sync = false;
        if let Some(uuid) = import_uuid {
            // UUID present: if a trip with this UUID already exists, delete it first (replace semantics)
            let existing: Option<(u64, u64, bool)> = conn.exec_first(
                "SELECT id, version, no_sync FROM trips WHERE uuid = :uuid LIMIT 1",
                params! { "uuid" => uuid },
            )?;
            if let Some((id, version, no_sync)) = existing {
                existing_version = Some(version);
                existing_no_sync = no_sync;
                info!("Import: deleting existing trip {} with UUID {} before re-import", id, uuid);
                self.delete_trip(id as u32)?;
            }
        } else {
            // No UUID in file: use the old overlap check
            let overlapping_trip: Option<(i64, String)> = conn.exec_first(
                "SELECT id, CAST(end_timestamp AS CHAR) FROM trips WHERE end_timestamp >= :new_start ORDER BY end_timestamp DESC LIMIT 1",
                params! {
                    "new_start" => new_trip_start.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
                },
            )?;
            if let Some((existing_id, existing_end_ts)) = overlapping_trip {
                return Err(AppError::Database(format!(
                    "Trip overlaps with existing trip ID {}. Existing trip ends at {}, new trip starts at {}",
                    existing_id, existing_end_ts, start_ts_str
                )));
            }
        }

        // Re-acquire connection after possible delete_trip (which borrows &self)
        let mut conn = self.pool.get_conn()?;

        // Start transaction for atomic insert
        let mut tx = conn.start_transaction(mysql::TxOpts::default())?;
        
        // The UUID to store: use the one from the file, or generate a new one for legacy files
        let effective_uuid = import_uuid
            .map(|s| s.to_string())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        // Sync receives are authoritative from the boat: adopt its version number
        // verbatim so both sides converge on the exact same value. Manual imports
        // have no authoritative external version to trust — bump from whatever is
        // already stored locally (or start at 1 for a brand-new UUID).
        let new_version: u64 = if is_sync {
            // Already validated as Some above, before the UUID-match delete ran.
            payload_version.unwrap()
        } else {
            existing_version.unwrap_or(0) + 1
        };

        // The "do not sync" mark belongs to this database: a replaced trip keeps it.
        // A file can also ask for it (the legacy importer does), a sync push cannot.
        let no_sync = existing_no_sync
            || (!is_sync && trip["no_sync"].as_bool().unwrap_or(false));

        // Insert trip
        tx.exec_drop(
            "INSERT INTO trips (description, start_timestamp, end_timestamp, total_distance_sailed, total_distance_motoring, total_time_sailing, total_time_motoring, total_time_moored, uuid, version, no_sync)
             VALUES (:desc, :start_ts, :end_ts, :dist_sailed, :dist_motoring, :time_sailing, :time_motoring, :time_moored, :uuid, :version, :no_sync)",
            params! {
                "desc" => description,
                "start_ts" => new_trip_start.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
                "end_ts" => chrono::DateTime::parse_from_rfc3339(end_ts_str)?
                    .format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
                "dist_sailed" => total_distance_sailed,
                "dist_motoring" => total_distance_motoring,
                "time_sailing" => total_time_sailing,
                "time_motoring" => total_time_motoring,
                "time_moored" => total_time_moored,
                "uuid" => &effective_uuid,
                "version" => new_version,
                "no_sync" => no_sync,
            },
        )?;
        
        let new_trip_id = tx.last_insert_id().ok_or(AppError::Database("Failed to get inserted trip ID".to_string()))? as i64;

        // Correction tables the trip's rows refer to: add the ones this database lacks. Equal
        // table_ids have equal content, so an existing one is kept as it is.
        if let Some(tables) = wind_correction_tables.as_array() {
            for table in tables {
                let table_id = table["id"].as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .ok_or(AppError::Database("Missing or invalid wct.id".to_string()))?;
                let seen = table["seen"].as_str()
                    .ok_or(AppError::Database("Missing wct.seen".to_string()))?;
                let first_seen = chrono::DateTime::parse_from_rfc3339(seen)?
                    .format("%Y-%m-%d %H:%M:%S%.3f").to_string();
                let enabled = table["en"].as_bool()
                    .ok_or(AppError::Database("Missing wct.en".to_string()))?;
                if !table["rows"].is_array() {
                    return Err(AppError::Database("Missing or invalid wct.rows".to_string()));
                }
                tx.exec_drop(
                    "INSERT INTO wind_correction_table (first_seen, table_id, enabled, rows_json)
                     SELECT :first_seen, :table_id, :enabled, :rows_json FROM DUAL
                     WHERE NOT EXISTS (SELECT 1 FROM wind_correction_table WHERE table_id = :table_id)",
                    params! {
                        "first_seen" => first_seen,
                        "table_id" => table_id,
                        "enabled" => enabled,
                        "rows_json" => table["rows"].to_string(),
                    },
                )?;
            }
        }
        
        // Insert vessel statuses using bulk multi-row INSERT (500 rows per statement)
        let mut imported_status_count = 0usize;
        if let Some(statuses) = vessel_statuses.as_array() {
            imported_status_count = statuses.len();

            struct VsRow {
                ts: String,
                lat: Option<f64>,
                lon: Option<f64>,
                avg_spd: Option<f64>,
                max_spd: Option<f64>,
                moored: bool,
                engine: u8,
                tot_dist: Option<f64>,
                tot_time: Option<u64>,
                wind_spd: Option<f64>,
                wind_ang: Option<f64>,
                cog: Option<f64>,
                hdg: Option<f64>,
                app_wind_spd: Option<f64>,
                app_wind_ang: Option<f64>,
                wct: Option<u32>,
            }

            let mut vs_rows: Vec<VsRow> = Vec::with_capacity(statuses.len());
            for status in statuses {
                let timestamp = status["ts"].as_str()
                    .ok_or(AppError::Database("Missing ts in vessel_status".to_string()))?;
                let is_moored = status["moor"].as_bool()
                    .ok_or(AppError::Database("Missing moor in vessel_status".to_string()))?;
                let engine_on: u8 = match &status["eng"] {
                    v if v.is_boolean() => if v.as_bool().unwrap_or(false) { 1 } else { 0 },
                    v if v.is_u64() => v.as_u64().unwrap_or(2) as u8,
                    _ => 2,
                };
                let ts_datetime = chrono::DateTime::parse_from_rfc3339(timestamp)?
                    .format("%Y-%m-%d %H:%M:%S%.3f").to_string();
                vs_rows.push(VsRow {
                    ts: ts_datetime,
                    lat: status["lat"].as_f64(),
                    lon: status["lon"].as_f64(),
                    avg_spd: status["sog"].as_f64().map(storable_speed_kn),
                    max_spd: status["sog_max"].as_f64().map(storable_speed_kn),
                    moored: is_moored,
                    engine: engine_on,
                    tot_dist: status["dist"].as_f64(),
                    tot_time: status["dur"].as_u64(),
                    wind_spd: status["tws"].as_f64().map(storable_speed_kn),
                    wind_ang: status["twa"].as_f64(),
                    cog: status["cog"].as_f64(),
                    hdg: status["hdg"].as_f64(),
                    app_wind_spd: status["aws"].as_f64().map(storable_speed_kn),
                    app_wind_ang: status["awa"].as_f64(),
                    wct: status["wct"].as_u64().and_then(|id| u32::try_from(id).ok()),
                });
            }

            const VS_BATCH: usize = 500;
            for chunk in vs_rows.chunks(VS_BATCH) {
                let placeholders = chunk.iter()
                    .map(|_| "(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
                    .collect::<Vec<_>>()
                    .join(",");
                let sql = format!(
                    "INSERT INTO vessel_status (timestamp, latitude, longitude, average_speed_kn, max_speed_kn, is_moored, engine_on, total_distance_nm, total_time_ms, average_wind_speed_kn, average_wind_angle_deg, cog_deg, average_heading_deg, average_apparent_wind_speed_kn, average_apparent_wind_angle_deg, wind_correction_table_id) VALUES {}",
                    placeholders
                );
                let flat: Vec<mysql::Value> = chunk.iter().flat_map(|r| {
                    vec![
                        mysql::Value::from(r.ts.as_str()),
                        mysql::Value::from(r.lat),
                        mysql::Value::from(r.lon),
                        mysql::Value::from(r.avg_spd),
                        mysql::Value::from(r.max_spd),
                        mysql::Value::from(r.moored),
                        mysql::Value::from(r.engine),
                        mysql::Value::from(r.tot_dist),
                        mysql::Value::from(r.tot_time),
                        mysql::Value::from(r.wind_spd),
                        mysql::Value::from(r.wind_ang),
                        mysql::Value::from(r.cog),
                        mysql::Value::from(r.hdg),
                        mysql::Value::from(r.app_wind_spd),
                        mysql::Value::from(r.app_wind_ang),
                        mysql::Value::from(r.wct),
                    ]
                }).collect();
                tx.exec_drop(sql, flat)?;
            }
        }

        // Insert environmental metrics using bulk multi-row INSERT (500 rows per statement)
        if let Some(metrics) = env_metrics.as_array() {
            struct EmRow {
                ts: String,
                metric_id: u8,
                val_avg: Option<f32>,
                val_max: Option<f32>,
                val_min: Option<f32>,
                unit: Option<String>,
            }

            let mut em_rows: Vec<EmRow> = Vec::with_capacity(metrics.len());
            for metric in metrics {
                let timestamp = metric["ts"].as_str()
                    .ok_or(AppError::Database("Missing ts in environmental_data".to_string()))?;
                let metric_id = metric["mid"].as_u64()
                    .ok_or(AppError::Database("Missing mid in environmental_data".to_string()))? as u8;
                let ts_datetime = chrono::DateTime::parse_from_rfc3339(timestamp)?
                    .format("%Y-%m-%d %H:%M:%S%.3f").to_string();
                em_rows.push(EmRow {
                    ts: ts_datetime,
                    metric_id,
                    val_avg: metric["avg"].as_f64().map(|v| v as f32),
                    val_max: metric["max"].as_f64().map(|v| v as f32),
                    val_min: metric["min"].as_f64().map(|v| v as f32),
                    unit: metric["unit"].as_str().map(|s| s.to_string()),
                });
            }

            const EM_BATCH: usize = 500;
            for chunk in em_rows.chunks(EM_BATCH) {
                let placeholders = chunk.iter()
                    .map(|_| "(?,?,?,?,?,?)")
                    .collect::<Vec<_>>()
                    .join(",");
                let sql = format!(
                    "INSERT INTO environmental_data (timestamp, metric_id, value_avg, value_max, value_min, unit) VALUES {}",
                    placeholders
                );
                let flat: Vec<mysql::Value> = chunk.iter().flat_map(|r| {
                    vec![
                        mysql::Value::from(r.ts.as_str()),
                        mysql::Value::from(r.metric_id),
                        mysql::Value::from(r.val_avg),
                        mysql::Value::from(r.val_max),
                        mysql::Value::from(r.val_min),
                        mysql::Value::from(r.unit.as_deref()),
                    ]
                }).collect();
                tx.exec_drop(sql, flat)?;
            }
        }
        
        tx.commit()?;

        let trip_end = chrono::DateTime::parse_from_rfc3339(end_ts_str)
            .map_err(|e| AppError::Database(format!("Invalid end_timestamp format: {}", e)))?;

        // The export format carries only the sailing/motoring trip-level summary, not the
        // point-of-sail breakdown, so recompute every trip aggregate (including the six
        // upwind/reaching/running columns) from the vessel_status rows just imported.
        // Deriving from the raw rows keeps the JSON format unchanged in both directions.
        // Skipped when the file carried no vessel_status rows: there would be nothing to
        // recompute from, and the SUM() aggregates over an empty set come back NULL.
        if imported_status_count > 0 {
            self.recalculate_and_update_trip(
                new_trip_id,
                std::time::SystemTime::from(new_trip_start.with_timezone(&chrono::Utc)),
                std::time::SystemTime::from(trip_end.with_timezone(&chrono::Utc)),
            )?;
        }

        // Invalidate the heatmap cache for every day the imported trip spans so that
        // fetch_heatmap() recomputes those days from the newly inserted vessel_status rows.
        let trip_start_date = new_trip_start.date_naive();
        let trip_end_date = trip_end.date_naive();
        self.invalidate_heatmap_cache(trip_start_date, trip_end_date)?;

        info!("Trip imported successfully with ID: {}", new_trip_id);
        Ok(new_trip_id)
    }
}

#[cfg(test)]
mod tests {
    use crate::db::test_helpers::{assert_approx_equal, setup_db};
    use mysql::params;
    use mysql::prelude::Queryable;

    /// The export format carries no point-of-sail breakdown, so import must derive it
    /// from the imported vessel_status rows' wind angles.
    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_import_trip_computes_point_of_sail() {
        let db = setup_db();

        // Three sailing rows spanning all three buckets (folded TWA 30 / 90 / 160),
        // plus one motoring row with an upwind angle that must not be counted.
        let json = r#"{
            "trip": {
                "desc": "POS Import",
                "start": "2020-05-01T10:00:00.000Z",
                "end": "2020-05-01T10:05:00.000Z",
                "dist_sail": 0.0,
                "dist_motor": 0.0,
                "t_sail": 0,
                "t_motor": 0,
                "t_moor": 0,
                "uuid": "11111111-2222-3333-4444-555555555555"
            },
            "vs": [
                {"ts":"2020-05-01T10:00:00.000Z","lat":43.0,"lon":11.0,"sog":6.0,"sog_max":6.5,
                 "moor":false,"eng":0,"dist":2.0,"dur":60000,"tws":12.0,"twa":30.0},
                {"ts":"2020-05-01T10:01:00.000Z","lat":43.1,"lon":11.0,"sog":6.0,"sog_max":6.5,
                 "moor":false,"eng":0,"dist":3.0,"dur":60000,"tws":12.0,"twa":90.0},
                {"ts":"2020-05-01T10:02:00.000Z","lat":43.2,"lon":11.0,"sog":6.0,"sog_max":6.5,
                 "moor":false,"eng":0,"dist":1.0,"dur":30000,"tws":12.0,"twa":200.0},
                {"ts":"2020-05-01T10:03:00.000Z","lat":43.3,"lon":11.0,"sog":6.0,"sog_max":6.5,
                 "moor":false,"eng":1,"dist":4.0,"dur":60000,"tws":12.0,"twa":30.0}
            ],
            "em": []
        }"#;

        let trip_id = db.import_trip(json, false).expect("import_trip should succeed");

        let mut conn = db.pool.get_conn().unwrap();
        let row: (f64, f64, f64, f64, f64, u64, u64, u64) = conn
            .exec_first(
                "SELECT total_distance_sailed, total_distance_motoring,
                        total_distance_upwind, total_distance_reaching, total_distance_running,
                        total_time_upwind, total_time_reaching, total_time_running
                 FROM trips WHERE id = :id",
                params! { "id" => trip_id },
            )
            .unwrap()
            .expect("imported trip should exist");

        assert_approx_equal(row.0, 6.0, 0.001, "total_distance_sailed");
        assert_approx_equal(row.1, 4.0, 0.001, "total_distance_motoring");
        assert_approx_equal(row.2, 2.0, 0.001, "total_distance_upwind");
        assert_approx_equal(row.3, 3.0, 0.001, "total_distance_reaching");
        assert_approx_equal(row.4, 1.0, 0.001, "total_distance_running");
        assert_eq!(row.5, 60_000, "total_time_upwind");
        assert_eq!(row.6, 60_000, "total_time_reaching");
        assert_eq!(row.7, 30_000, "total_time_running");
    }

    const TABLE_A: u32 = 0x5330A1DE;
    const TABLE_B: u32 = 0x41D912FF;

    /// A synced trip with one corrected row (table A), one raw row, and table A's content.
    fn corrected_trip_json() -> String {
        trip_json(true)
    }

    /// The same trip; with `corrected == false` neither the rows nor the payload carry `wct`.
    fn trip_json(corrected: bool) -> String {
        let json = format!(
            r#"{{
            "trip": {{
                "desc": "Corrected wind", "start": "2026-12-01T10:00:00.000Z",
                "end": "2026-12-01T10:05:00.000Z", "dist_sail": 0.0, "dist_motor": 0.0,
                "t_sail": 0, "t_motor": 0, "t_moor": 0,
                "uuid": "cccccccc-1111-2222-3333-444444444444", "ver": 3
            }},
            "vs": [
                {{"ts":"2026-12-01T10:00:00.000Z","lat":43.0,"lon":11.0,"sog":6.0,"sog_max":6.5,
                  "moor":false,"eng":0,"dist":0.1,"dur":30000,"aws":12.0,"awa":40.0,"wct":{a}}},
                {{"ts":"2026-12-01T10:00:30.000Z","lat":43.0,"lon":11.0,"sog":6.0,"sog_max":6.5,
                  "moor":false,"eng":0,"dist":0.1,"dur":30000,"aws":12.0,"awa":40.0}}
            ],
            "em": [],
            "wct": [
                {{"id":{a},"seen":"2026-11-30T08:00:00.000Z","en":true,
                  "rows":[{{"aws_kn":6.0,"anchors":[{{"angle_deg":45,"da_deg":-6.0,"ds_kn":0.0}},
                    {{"angle_deg":95,"da_deg":-4.0,"ds_kn":0.0}},{{"angle_deg":150,"da_deg":-2.0,"ds_kn":0.0}}]}}]}}
            ]
        }}"#,
            a = TABLE_A
        );
        if corrected {
            return json;
        }
        let mut v: serde_json::Value = serde_json::from_str(&json).unwrap();
        v.as_object_mut().unwrap().remove("wct");
        for row in v["vs"].as_array_mut().unwrap() {
            row.as_object_mut().unwrap().remove("wct");
        }
        v.to_string()
    }

    fn stored_table_ids(conn: &mut mysql::PooledConn) -> Vec<u32> {
        conn.query("SELECT table_id FROM wind_correction_table ORDER BY id").unwrap()
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn import_stores_wind_correction_ids_and_missing_tables_once() {
        let db = setup_db();
        db.import_trip(&corrected_trip_json(), true).expect("first import");
        db.import_trip(&corrected_trip_json(), true).expect("re-import (sync replace)");

        let mut conn = db.pool.get_conn().unwrap();
        let ids: Vec<Option<u32>> = conn
            .query("SELECT wind_correction_table_id FROM vessel_status ORDER BY timestamp")
            .unwrap();
        assert_eq!(ids, vec![Some(TABLE_A), None]);
        assert_eq!(stored_table_ids(&mut conn), vec![TABLE_A], "table stored once");
        let (seen, enabled, da): (String, bool, f64) = conn
            .query_first(
                "SELECT CAST(first_seen AS CHAR), enabled,
                        JSON_EXTRACT(rows_json, '$[0].anchors[1].da_deg')
                 FROM wind_correction_table",
            )
            .unwrap()
            .unwrap();
        assert_eq!(seen, "2026-11-30 08:00:00.000");
        assert!(enabled);
        assert_eq!(da, -4.0);
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn import_keeps_a_table_the_target_already_has() {
        let db = setup_db();
        let mut conn = db.pool.get_conn().unwrap();
        conn.exec_drop(
            "INSERT INTO wind_correction_table (first_seen, table_id, enabled, rows_json)
             VALUES ('2026-11-01 00:00:00.000', :id, 1, '[]')",
            params! { "id" => TABLE_A },
        )
        .unwrap();
        db.import_trip(&corrected_trip_json(), true).expect("import");
        let seen: Vec<String> = conn
            .query("SELECT CAST(first_seen AS CHAR) FROM wind_correction_table")
            .unwrap();
        assert_eq!(seen, vec!["2026-11-01 00:00:00.000".to_string()]);
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn export_carries_wind_correction_ids_and_only_the_tables_used() {
        let db = setup_db();
        let trip_id = db.import_trip(&corrected_trip_json(), true).expect("import");
        let mut conn = db.pool.get_conn().unwrap();
        conn.exec_drop(
            "INSERT INTO wind_correction_table (first_seen, table_id, enabled, rows_json)
             VALUES ('2026-12-02 00:00:00.000', :id, 0, '[]')",
            params! { "id" => TABLE_B },
        )
        .unwrap();

        let v: serde_json::Value =
            serde_json::from_str(&db.export_trip_to_string(trip_id).unwrap()).unwrap();
        assert_eq!(v["vs"][0]["wct"], TABLE_A);
        assert!(v["vs"][1].get("wct").is_none(), "raw rows carry no wct");
        let tables = v["wct"].as_array().expect("wct tables");
        assert_eq!(tables.len(), 1, "only the tables the trip's rows use");
        assert_eq!(tables[0]["id"], TABLE_A);
        assert_eq!(tables[0]["en"], true);
        assert_eq!(tables[0]["seen"], "2026-11-30T08:00:00.000Z");
        assert_eq!(tables[0]["rows"][0]["anchors"][2]["da_deg"], -2.0);
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn apparent_wind_rows_survive_import_and_export() {
        let db = setup_db();
        let trip_id = db.import_trip(&corrected_trip_json(), true).expect("import");
        let v: serde_json::Value =
            serde_json::from_str(&db.export_trip_to_string(trip_id).unwrap()).unwrap();
        assert_eq!(v["wct"][0]["rows"][0]["aws_kn"], 6.0);
        assert!(v["wct"][0]["rows"][0].get("tws_kn").is_none());
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn export_of_a_raw_trip_has_no_wct() {
        let db = setup_db();
        let trip_id = db.import_trip(&trip_json(false), true).expect("import");
        let v: serde_json::Value =
            serde_json::from_str(&db.export_trip_to_string(trip_id).unwrap()).unwrap();
        assert!(v.get("wct").is_none());
    }

    /// A minimal trip file with a fixed UUID; `extra` is spliced into its `trip` object.
    fn no_sync_payload(extra: &str) -> String {
        format!(
            r#"{{"trip": {{"desc": "No Sync", "start": "2018-05-01T10:00:00.000Z",
            "end": "2018-05-01T10:05:00.000Z", "dist_sail": 0.0, "dist_motor": 0.0,
            "t_sail": 0, "t_motor": 0, "t_moor": 0,
            "uuid": "ffffffff-1111-2222-3333-444444444444", "ver": 1{extra}}},
            "vs": [], "em": []}}"#
        )
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_import_keeps_the_no_sync_mark() {
        let db = setup_db();
        let no_sync = |id: i64| db.fetch_trip(id as u32).unwrap().unwrap().no_sync;

        let id = db.import_trip(&no_sync_payload(""), false).unwrap();
        assert!(!no_sync(id));
        db.set_trip_no_sync(id, true).unwrap();
        let id = db.import_trip(&no_sync_payload(""), false).unwrap();
        assert!(no_sync(id), "manual re-import");
        let id = db.import_trip(&no_sync_payload(""), true).unwrap();
        assert!(no_sync(id), "sync receive");
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_import_reads_no_sync_except_on_a_sync_receive() {
        let db = setup_db();
        let no_sync = |id: i64| db.fetch_trip(id as u32).unwrap().unwrap().no_sync;
        let marked = no_sync_payload(r#", "no_sync": true"#);

        let id = db.import_trip(&marked, true).unwrap();
        assert!(!no_sync(id), "ignored on a sync receive");
        let id = db.import_trip(&marked, false).unwrap();
        assert!(no_sync(id));

        // The mark belongs to this database, so exports leave it out.
        let json: serde_json::Value =
            serde_json::from_str(&db.export_trip_to_string(id).unwrap()).unwrap();
        assert!(json["trip"].get("no_sync").is_none());
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_import_trip_manual_new_uuid_starts_at_version_one() {
        let db = setup_db();
        let json = r#"{
            "trip": {
                "desc": "Manual Import", "start": "2020-05-01T10:00:00.000Z",
                "end": "2020-05-01T10:05:00.000Z", "dist_sail": 0.0, "dist_motor": 0.0,
                "t_sail": 0, "t_motor": 0, "t_moor": 0,
                "uuid": "aaaaaaaa-1111-2222-3333-444444444444"
            }, "vs": [], "em": []
        }"#;

        let trip_id = db.import_trip(json, false).expect("import_trip should succeed");

        let mut conn = db.pool.get_conn().unwrap();
        let version: u64 = conn
            .exec_first(
                "SELECT version FROM trips WHERE id = :id",
                mysql::params! { "id" => trip_id },
            )
            .unwrap()
            .unwrap();
        assert_eq!(version, 1, "a brand-new manually-imported trip starts at version 1");
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_import_trip_sync_adopts_payload_version_verbatim() {
        let db = setup_db();
        let json = r#"{
            "trip": {
                "desc": "Synced Trip", "start": "2020-05-01T10:00:00.000Z",
                "end": "2020-05-01T10:05:00.000Z", "dist_sail": 0.0, "dist_motor": 0.0,
                "t_sail": 0, "t_motor": 0, "t_moor": 0,
                "uuid": "bbbbbbbb-1111-2222-3333-444444444444", "ver": 7
            }, "vs": [], "em": []
        }"#;

        let trip_id = db.import_trip(json, true).expect("import_trip should succeed");

        let mut conn = db.pool.get_conn().unwrap();
        let version: u64 = conn
            .exec_first(
                "SELECT version FROM trips WHERE id = :id",
                mysql::params! { "id" => trip_id },
            )
            .unwrap()
            .unwrap();
        assert_eq!(version, 7, "is_sync=true must adopt the payload's version verbatim");
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_import_trip_sync_missing_version_is_an_error() {
        let db = setup_db();
        let json = r#"{
            "trip": {
                "desc": "No Version", "start": "2020-05-01T10:00:00.000Z",
                "end": "2020-05-01T10:05:00.000Z", "dist_sail": 0.0, "dist_motor": 0.0,
                "t_sail": 0, "t_motor": 0, "t_moor": 0,
                "uuid": "cccccccc-1111-2222-3333-444444444444"
            }, "vs": [], "em": []
        }"#;

        let result = db.import_trip(json, true);
        assert!(result.is_err(), "is_sync=true with no 'ver' field must fail, not guess");
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_import_trip_manual_reimport_bumps_from_existing_version() {
        let db = setup_db();
        let fixed_uuid = "dddddddd-1111-2222-3333-444444444444";
        let make_payload = |desc: &str| {
            format!(
                r#"{{"trip": {{"desc": "{desc}", "start": "2020-05-01T10:00:00.000Z",
                "end": "2020-05-01T10:05:00.000Z", "dist_sail": 0.0, "dist_motor": 0.0,
                "t_sail": 0, "t_motor": 0, "t_moor": 0, "uuid": "{fixed_uuid}"}},
                "vs": [], "em": []}}"#
            )
        };

        db.import_trip(&make_payload("Original"), false)
            .expect("first import should succeed");
        let second_id = db
            .import_trip(&make_payload("Re-imported"), false)
            .expect("second import should succeed");

        let mut conn = db.pool.get_conn().unwrap();
        let version: u64 = conn
            .exec_first(
                "SELECT version FROM trips WHERE id = :id",
                mysql::params! { "id" => second_id },
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            version, 2,
            "manual re-import of the same UUID must bump from the prior stored version, \
             not reset to 1 — this is the exact scenario that silently failed to \
             re-sync before this feature"
        );
    }

    #[test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    fn test_import_trip_sync_missing_version_does_not_delete_existing_trip() {
        let db = setup_db();
        let fixed_uuid = "eeeeeeee-1111-2222-3333-444444444444";
        let original_payload = format!(
            r#"{{"trip": {{"desc": "Original", "start": "2020-05-01T10:00:00.000Z",
            "end": "2020-05-01T10:05:00.000Z", "dist_sail": 0.0, "dist_motor": 0.0,
            "t_sail": 0, "t_motor": 0, "t_moor": 0, "uuid": "{fixed_uuid}", "ver": 1}},
            "vs": [], "em": []}}"#
        );

        db.import_trip(&original_payload, true)
            .expect("initial sync import should succeed");

        // Same UUID, but no 'ver' field — a malformed sync payload.
        let malformed_payload = format!(
            r#"{{"trip": {{"desc": "Malformed Resync", "start": "2020-05-01T10:00:00.000Z",
            "end": "2020-05-01T10:05:00.000Z", "dist_sail": 0.0, "dist_motor": 0.0,
            "t_sail": 0, "t_motor": 0, "t_moor": 0, "uuid": "{fixed_uuid}"}},
            "vs": [], "em": []}}"#
        );

        let result = db.import_trip(&malformed_payload, true);
        assert!(
            result.is_err(),
            "is_sync=true with no 'ver' field must fail, not delete-then-fail"
        );

        let mut conn = db.pool.get_conn().unwrap();
        let count: u64 = conn
            .exec_first(
                "SELECT COUNT(*) FROM trips WHERE uuid = :uuid",
                mysql::params! { "uuid" => fixed_uuid },
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            count, 1,
            "the original trip must still exist after a malformed sync payload errors out — \
             validation of trip.ver must happen before the existing-trip delete, not after"
        );
    }
}
