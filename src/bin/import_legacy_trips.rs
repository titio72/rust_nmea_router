// Imports the pre-2020 trips of the legacy `nmearouter` database (trip/track/meteo
// tables) into the configured database, through VesselDatabase::import_trip.
// Importing again replaces the trips instead of duplicating them.
//
// Usage:
//   import_legacy_trips [--dry-run] [--config <path>]
//                       [--legacy-host H] [--legacy-port P] [--legacy-user U]
//                       [--legacy-password P] [--legacy-database D]
//
// See docs/superpowers/specs/2026-09-04-legacy-trip-import-design.md.
#[path = "../utilities.rs"]
pub mod utilities;

#[path = "../position_utils.rs"]
pub mod position_utils;

#[path = "../config.rs"]
pub mod config;

#[path = "../trip.rs"]
pub mod trip;

#[path = "../environmental_monitor.rs"]
pub mod environmental_monitor;

#[path = "../db/mod.rs"]
pub mod db;

#[path = "../legacy_import/mod.rs"]
pub mod legacy_import;

#[path = "../error.rs"]
pub mod error;

use config::Config;
use db::VesselDatabase;
use error::AppError;
use legacy_import::{source, transform};
use tracing::{error, info};

#[derive(Debug, PartialEq)]
struct CliArgs {
    dry_run: bool,
    config_path: Option<String>,
    legacy_host: String,
    legacy_port: u16,
    legacy_user: String,
    legacy_password: String,
    legacy_database: String,
}

fn parse_args(args: &[String]) -> Result<CliArgs, AppError> {
    let mut parsed = CliArgs {
        dry_run: false,
        config_path: None,
        legacy_host: "localhost".to_string(),
        legacy_port: 3306,
        legacy_user: "nmearouter".to_string(),
        legacy_password: "nmearouter".to_string(),
        legacy_database: "nmearouter".to_string(),
    };

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--dry-run" {
            parsed.dry_run = true;
            continue;
        }
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| AppError::Configuration(format!("{arg} requires a value")))
        };
        match arg.as_str() {
            "--config" => parsed.config_path = Some(value()?),
            "--legacy-host" => parsed.legacy_host = value()?,
            "--legacy-port" => {
                parsed.legacy_port = value()?
                    .parse()
                    .map_err(|_| AppError::Configuration("Invalid --legacy-port".to_string()))?
            }
            "--legacy-user" => parsed.legacy_user = value()?,
            "--legacy-password" => parsed.legacy_password = value()?,
            "--legacy-database" => parsed.legacy_database = value()?,
            other => return Err(AppError::Configuration(format!("Unknown argument: {other}"))),
        }
    }
    Ok(parsed)
}

fn load_config(path: Option<&str>) -> Result<Config, AppError> {
    match path {
        Some(path) => Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?),
        None => Config::load_for_context(None).map_err(|e| AppError::Configuration(e.to_string())),
    }
}

/// Returns the number of trips that could not be imported.
fn run(args: &CliArgs) -> Result<usize, AppError> {
    let connection = load_config(args.config_path.as_deref())?.database.connection;
    let target = if args.dry_run {
        None
    } else {
        let db = VesselDatabase::new(&connection.connection_url(), connection.pool_min, connection.pool_max)
            .map_err(|e| AppError::Database(e.to_string()))?;
        Some(db)
    };
    info!(
        "Target database: {} on {}{}",
        connection.database_name,
        connection.host,
        if args.dry_run { " (DRY RUN, not opened)" } else { "" }
    );

    let legacy = source::legacy_pool(
        &args.legacy_host,
        args.legacy_port,
        &args.legacy_user,
        &args.legacy_password,
        &args.legacy_database,
    )?;
    let trips = source::fetch_legacy_trips(&legacy)?;
    info!("{} legacy trips up to {}", trips.len(), source::LEGACY_CUTOVER_LOCAL);

    let mut imported = 0;
    let mut failed = 0;
    let mut empty = 0;
    let mut total = transform::TransformStats::default();
    for trip in &trips {
        let track = source::fetch_track_rows(&legacy, trip)?;
        if track.is_empty() {
            error!("Trip {} ({:?}): no track rows, skipped", trip.id, trip.description);
            empty += 1;
            continue;
        }
        let meteo = source::fetch_meteo_rows(&legacy, trip)?;
        let (json, stats) = transform::build_trip_json(trip, &track, &meteo);
        info!(
            "Trip {} {} {:?}: {} track rows, {} meteo rows ({} dropped), wind angle on {} of {} underway rows",
            trip.id,
            trip.from_ts,
            trip.description.as_deref().unwrap_or(""),
            stats.track_rows,
            stats.meteo_rows,
            stats.meteo_dropped,
            stats.wind_angle_hits,
            stats.underway_rows,
        );
        total.track_rows += stats.track_rows;
        total.underway_rows += stats.underway_rows;
        total.meteo_rows += stats.meteo_rows;
        total.meteo_dropped += stats.meteo_dropped;
        total.wind_angle_hits += stats.wind_angle_hits;

        if let Some(db) = &target {
            match db.import_trip(&json, false) {
                Ok(_) => imported += 1,
                Err(e) => {
                    error!("Trip {}: import failed: {}", trip.id, e);
                    failed += 1;
                }
            }
        }
    }

    println!();
    println!("=== Legacy Import Report ===");
    println!("Mode            : {}", if args.dry_run { "DRY RUN" } else { "live" });
    println!("Legacy trips    : {}", trips.len());
    println!("Imported        : {}", imported);
    println!("Failed          : {}", failed);
    println!("Skipped (empty) : {}", empty);
    println!("vessel_status   : {} rows", total.track_rows);
    println!("env metrics     : {} rows ({} dropped)", total.meteo_rows, total.meteo_dropped);
    println!("wind angle      : {} of {} underway rows", total.wind_angle_hits, total.underway_rows);
    Ok(failed)
}

fn main() {
    tracing_subscriber::fmt().with_max_level(tracing::Level::INFO).init();

    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    let args = parse_args(&cli_args).unwrap_or_else(|e| {
        eprintln!("Error: {e}");
        eprintln!("Usage: import_legacy_trips [--dry-run] [--config <path>] [--legacy-host H] [--legacy-port P] [--legacy-user U] [--legacy-password P] [--legacy-database D]");
        std::process::exit(1);
    });
    match run(&args) {
        Ok(0) => {}
        Ok(_) => std::process::exit(1),
        Err(e) => {
            eprintln!("Import failed: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db::test_helpers::setup_db;
    use mysql::prelude::Queryable;

    fn args(list: &[&str]) -> Result<CliArgs, AppError> {
        parse_args(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn test_parse_args_defaults() {
        let a = args(&["--dry-run"]).unwrap();
        assert!(a.dry_run);
        assert_eq!(a.config_path, None);
        assert_eq!((a.legacy_host.as_str(), a.legacy_port), ("localhost", 3306));
        assert_eq!(a.legacy_database, "nmearouter");
    }

    #[test]
    fn test_parse_args_overrides() {
        let a = args(&[
            "--config", "/tmp/c.json", "--legacy-host", "h", "--legacy-port", "3307",
            "--legacy-user", "bob", "--legacy-password", "secret", "--legacy-database", "old",
        ])
        .unwrap();
        assert_eq!(
            a,
            CliArgs {
                dry_run: false,
                config_path: Some("/tmp/c.json".into()),
                legacy_host: "h".into(),
                legacy_port: 3307,
                legacy_user: "bob".into(),
                legacy_password: "secret".into(),
                legacy_database: "old".into(),
            }
        );
    }

    #[test]
    fn test_parse_args_rejects_bad_input() {
        assert!(args(&["--nonsense"]).is_err());
        assert!(args(&["--legacy-host"]).is_err());
        assert!(args(&["--legacy-port", "abc"]).is_err());
    }

    fn legacy() -> mysql::Pool {
        source::legacy_pool("localhost", 3306, "nmearouter", "nmearouter", "nmearouter").unwrap()
    }

    #[test]
    #[ignore] // Requires the legacy `nmearouter` database.
    fn test_fetch_legacy_trips() {
        let pool = legacy();
        let trips = source::fetch_legacy_trips(&pool).unwrap();
        assert_eq!(trips.len(), 106);
        let first = &trips[0];
        assert_eq!((first.id, first.description.as_deref()), (14, Some("Agosto 2016 - Isole")));
        let track = source::fetch_track_rows(&pool, first).unwrap();
        assert_eq!(track.len(), 4895);
        assert_eq!(track[0].ts, first.from_ts);
        assert!(track.iter().all(|r| (42.0..45.0).contains(&r.lat) && (8.0..11.0).contains(&r.lon)));
    }

    #[test]
    #[ignore] // Requires the legacy `nmearouter` database and the test database.
    fn test_import_real_trip_twice_does_not_duplicate() {
        let pool = legacy();
        let db = setup_db();
        // Trip 86 crosses the spring 2019 DST night.
        let trip = source::fetch_legacy_trips(&pool).unwrap().into_iter().find(|t| t.id == 86).unwrap();
        let track = source::fetch_track_rows(&pool, &trip).unwrap();
        let meteo = source::fetch_meteo_rows(&pool, &trip).unwrap();
        let (json, stats) = transform::build_trip_json(&trip, &track, &meteo);

        db.import_trip(&json, false).unwrap();
        db.import_trip(&json, false).unwrap();

        let mut conn = db.pool.get_conn().unwrap();
        let count = |conn: &mut mysql::PooledConn, sql: &str| conn.query_first::<usize, _>(sql).unwrap().unwrap();
        assert_eq!(count(&mut conn, "SELECT COUNT(*) FROM trips"), 1);
        assert_eq!(count(&mut conn, "SELECT COUNT(*) FROM vessel_status"), stats.track_rows);
        assert_eq!(count(&mut conn, "SELECT COUNT(*) FROM environmental_data"), stats.meteo_rows);
        let start: String = conn.query_first("SELECT CAST(start_timestamp AS CHAR) FROM trips").unwrap().unwrap();
        assert_eq!(start, "2019-03-30 09:05:10.000");
        let total: f64 = conn
            .query_first("SELECT total_distance_sailed + total_distance_motoring FROM trips")
            .unwrap()
            .unwrap();
        let expected: f64 = track.iter().filter(|r| r.anchor == 0).filter_map(|r| r.dist).sum();
        assert!((total - expected).abs() < 0.01, "{total} vs {expected}");
    }
}
