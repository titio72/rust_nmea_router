use crate::db::types::VesselDatabase;
use std::error::Error;
use std::time::Duration;
use tracing::{info, warn};
use mysql::prelude::Queryable;

impl VesselDatabase {
    /// Create a new database connection
    /// 
    /// Example connection string: "mysql://user:password@localhost:3306/nmea_router"
    /// 
    /// Required table schema:
    /// ```sql
    /// CREATE TABLE vessel_status (
    ///     id BIGINT AUTO_INCREMENT PRIMARY KEY,
    ///     timestamp DATETIME(3) NOT NULL COMMENT 'UTC timezone',
    ///     latitude DOUBLE,
    ///     longitude DOUBLE,
    ///     average_speed_kn DECIMAL(4,2) NOT NULL,
    ///     max_speed_kn DECIMAL(4,2) NOT NULL,
    ///     is_moored BOOLEAN NOT NULL,
    ///     engine_on TINYINT(1) NOT NULL DEFAULT 2, -- 0 = off, 1 = on, 2 = unknown
    ///     total_distance_nm DOUBLE NOT NULL DEFAULT 0,
    ///     total_time_ms BIGINT NOT NULL DEFAULT 0,
    ///     average_wind_speed_kn DECIMAL(4,2),
    ///     average_wind_angle_deg DECIMAL(4,1),
    ///     cog_deg DECIMAL(4,1),
    ///     average_heading_deg DECIMAL(4,1),
    ///     average_apparent_wind_speed_kn DECIMAL(4,2),
    ///     average_apparent_wind_angle_deg DECIMAL(4,1),
    ///     INDEX idx_timestamp (timestamp)
    /// );
    /// ```
    pub fn new(connection_url: &str, pool_min: usize, pool_max: usize) -> Result<Self, crate::error::AppError> {
        use mysql::{Opts, OptsBuilder, Pool, PoolOpts, PoolConstraints};

        let opts = Opts::from_url(connection_url)
            .map_err(|e| crate::error::AppError::Database(e.to_string()))?;

        let pool_opts = PoolOpts::new()
            .with_constraints(
                PoolConstraints::new(pool_min, pool_max)
                    .ok_or_else(|| crate::error::AppError::Database(
                        format!("Invalid pool constraints: min={pool_min}, max={pool_max}")
                    ))?
            );

        let opts_builder = OptsBuilder::from_opts(opts)
            .pool_opts(pool_opts)
            .tcp_connect_timeout(Some(Duration::from_secs(5)))
            .read_timeout(Some(Duration::from_secs(30)))
            .write_timeout(Some(Duration::from_secs(30)))
            .init(vec!["SET time_zone = '+00:00'"]);
        let pool = Pool::new(opts_builder)
            .map_err(|e| crate::error::AppError::Database(e.to_string()))?;
        
        let db = VesselDatabase { 
            pool, 
            system_status_cache: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        };
        
        // Ensure system_status table exists
        if let Ok(mut conn) = db.pool.get_conn() {
            // Create table if it doesn't exist
            let _ = conn.query_drop(
                "CREATE TABLE IF NOT EXISTS system_status (
                    status_key VARCHAR(255) PRIMARY KEY,
                    status_value VARCHAR(255) NOT NULL,
                    INDEX idx_status_key (status_key)
                )"
            );
            
            // Auto On is opt-in; an absent key would otherwise read as enabled
            let _ = conn.query_drop(
                "INSERT IGNORE INTO system_status (status_key, status_value) VALUES ('auto_on_enabled', '0')"
            );

            // Load cache from database
            if let Ok(rows) = conn.query::<(String, String), _>("SELECT status_key, status_value FROM system_status") {
                let mut cache = db.system_status_cache.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for (key, value) in rows {
                    let enabled = value == "1" || value.to_lowercase() == "true";
                    cache.insert(key, enabled);
                }
            }

            // Best-effort migrations for columns and tables added in later versions (same
            // pattern as the trip_legs_cache / heatmap_cache migrations). One statement
            // per column on purpose: a combined multi-column ALTER fails atomically as
            // soon as a single column already exists. Errors are ignored (column already
            // present = MySQL 1060, or a read-only DB user).
            for sql in &[
                "ALTER TABLE trips ADD COLUMN total_distance_upwind DOUBLE NOT NULL DEFAULT 0",
                "ALTER TABLE trips ADD COLUMN total_distance_reaching DOUBLE NOT NULL DEFAULT 0",
                "ALTER TABLE trips ADD COLUMN total_distance_running DOUBLE NOT NULL DEFAULT 0",
                "ALTER TABLE trips ADD COLUMN total_time_upwind BIGINT NOT NULL DEFAULT 0",
                "ALTER TABLE trips ADD COLUMN total_time_reaching BIGINT NOT NULL DEFAULT 0",
                "ALTER TABLE trips ADD COLUMN total_time_running BIGINT NOT NULL DEFAULT 0",
                "ALTER TABLE trips ADD COLUMN version BIGINT UNSIGNED NOT NULL DEFAULT 1 COMMENT 'Bumped on every change to this row; drives remote sync change-detection'",
                "ALTER TABLE trips ADD COLUMN no_sync BOOLEAN NOT NULL DEFAULT FALSE COMMENT 'TRUE = never pushed to the trips viewer by the sync'",
                "ALTER TABLE vessel_status ADD COLUMN average_apparent_wind_speed_kn DECIMAL(4,2) COMMENT 'Average apparent wind speed over reporting period in knots (NULL if no wind data)'",
                "ALTER TABLE vessel_status ADD COLUMN average_apparent_wind_angle_deg DECIMAL(4,1) COMMENT 'Average apparent wind angle (bow-relative, 0-360) over reporting period in degrees (NULL if no wind data)'",
                "ALTER TABLE vessel_status ADD COLUMN wind_correction_table_id INT UNSIGNED NULL COMMENT 'table_id (CRC-32) of the wind correction table that corrected this report''s wind; NULL = uncorrected (raw)'",
                r"CREATE TABLE IF NOT EXISTS wind_correction_table (
                        id BIGINT AUTO_INCREMENT PRIMARY KEY,
                        first_seen DATETIME(3) NOT NULL COMMENT 'UTC time of the broadcast that introduced this version',
                        table_id INT UNSIGNED NOT NULL COMMENT 'CRC-32 from PGN 130900',
                        enabled BOOLEAN NOT NULL,
                        rows_json JSON NOT NULL COMMENT '[{aws_kn, anchors:[{angle_deg, da_deg, ds_kn} x3]}]',
                        INDEX idx_table_id (table_id)
                    ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci
                    COMMENT='History of masthead wind correction tables; one row per change'",
            ] {
                let _ = conn.query_drop(sql);
            }
        }

        Ok(db)
    }
    
    /// Check database connection health using a simple query
    /// Returns Ok(()) if the connection is healthy, Err otherwise
    pub fn health_check(&self) -> Result<(), Box<dyn Error>> {
        let mut conn = self.pool.get_conn()?;
        conn.query_drop("SELECT 1")?;
        Ok(())
    }
    
    /// Attempt to reconnect to the database with exponential backoff
    /// Returns Some(VesselDatabase) if successful, None if all retries fail
    pub fn reconnect_with_retry(db_url: &str, max_retries: u32, pool_min: usize, pool_max: usize) -> Option<Self> {
        for attempt in 1..=max_retries {
            warn!("Attempting to reconnect to database (attempt {}/{})...", attempt, max_retries);
            match Self::new(db_url, pool_min, pool_max) {
                Ok(db) => {
                    info!("Database reconnection successful");
                    return Some(db);
                }
                Err(e) => {
                    warn!("Database reconnection attempt {} failed: {}", attempt, e);
                    if attempt < max_retries {
                        let wait_time = std::cmp::min(2_u64.pow(attempt - 1), 30); // Exponential backoff, max 30s
                        warn!("Waiting {} seconds before retry...", wait_time);
                        std::thread::sleep(Duration::from_secs(wait_time));
                    }
                }
            }
        }
        warn!("Failed to reconnect to database after {} attempts", max_retries);
        None
    }
}
