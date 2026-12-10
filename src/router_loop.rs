// RouterLoop — owns all per-loop state and drives the NMEA2000 processing pipeline.
//
// `run()` is the infinite I/O loop (CAN frame read → assemble → process).
// `process_n2k_message()` is the business-logic entry point and is `pub(crate)` so
// tests can call it directly with synthetic N2kFrame values, bypassing the CAN socket.

use std::{
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};
use tracing::{info, warn};

// `CanSocket` comes from nmea2k rather than socketcan directly: off Linux it resolves to the
// crate's no-op mock backend, which keeps this loop platform-independent.
use nmea2k::{CanBus, CanSocket, Identifier, MessageHandler, N2kFrame, N2kStreamReader};

use crate::app_metrics::{AppMetrics, MetricsLogger};
use crate::config::Config;
use crate::db::{HealthCheckManager, VesselDatabase, is_connection_error};
use crate::environmental_monitor::EnvironmentalMonitor;
use crate::environmental_status_handler::EnvironmentalStatusHandler;
use crate::frame_filter::{should_process_frame_by_id, should_process_n2k_message};
use crate::health::{DbKind, HealthHandle, Stream};
use crate::ais_target_cache::AisTargetCache;
use crate::bus_explorer::{BusExplorer, SharedBusRegistry, TxReport};
use crate::signalk_broadcaster::SignalKBroadcaster;
use crate::time_monitor::TimeSyncStatus;
use crate::udp_broadcaster::UdpBroadcaster;
use crate::vessel_monitor::VesselMonitor;
use crate::vessel_status_handler::VesselStatusHandler;
use crate::wind_correction::WindCorrectionTracker;

/// Acquire a read guard on the shared database, logging and recovering from lock poisoning.
/// Implemented as a free function so callers can borrow other `self` fields simultaneously.
fn read_db(vessel_db: &Arc<RwLock<VesselDatabase>>) -> std::sync::RwLockReadGuard<'_, VesselDatabase> {
    vessel_db.read().unwrap_or_else(|poisoned| {
        warn!("VesselDatabase RwLock was poisoned; recovering inner value");
        poisoned.into_inner()
    })
}

/// Minimum spacing between two "CAN write failed" warnings.
const TX_WARN_INTERVAL: Duration = Duration::from_secs(60);

/// Adds one transmit report to the metrics. Backpressure is counted apart from errors: it only
/// delays frames, it never loses them.
fn record_tx(metrics: &mut AppMetrics, report: &TxReport) {
    metrics.can_tx_frames += report.written;
    if report.backpressure {
        metrics.can_tx_backpressure += 1;
    }
    if report.failure.is_some() {
        metrics.can_tx_errors += 1;
    }
}

/// Rate limiter for the transmit-failure warning: true (and records `now`) at most once per
/// [`TX_WARN_INTERVAL`].
fn tx_warn_due(last: &mut Option<Instant>, now: Instant) -> bool {
    if last.is_some_and(|t| now.saturating_duration_since(t) < TX_WARN_INTERVAL) {
        return false;
    }
    *last = Some(now);
    true
}

/// Writes `items` in order and stops at the first failed write. A failed write has already
/// cost a reconnect attempt; carrying on would pay that again for each remaining report and
/// stall the CAN loop. Later reports chain from the last row actually stored, so nothing is
/// miscounted, only the rest of the batch is lost.
fn write_until_failure<T>(items: impl IntoIterator<Item = T>, mut write: impl FnMut(T) -> bool) {
    for item in items {
        if !write(item) {
            break;
        }
    }
}

/// Map an assembled message to the stream the health monitor tracks, if any.
fn stream_of(message: &nmea2k::pgns::N2kMessage) -> Option<Stream> {
    use nmea2k::pgns::N2kMessage;
    match message {
        N2kMessage::PositionRapidUpdate(_) => Some(Stream::Position),
        N2kMessage::CogSogRapidUpdate(_) => Some(Stream::CogSog),
        N2kMessage::NMEASystemTime(_) => Some(Stream::SystemTime),
        N2kMessage::VesselHeading(_) => Some(Stream::Heading),
        N2kMessage::WindData(_) => Some(Stream::Wind),
        _ => None,
    }
}

/// Run `op` against the database. On a connection error, reconnect once and retry.
/// Returns the successful result, or `None` if both attempts failed.
/// Takes `vessel_db` and `health_check` as explicit parameters so the caller retains the
/// ability to borrow other fields of `self` inside the closure.
fn with_db_retry<T, F>(
    vessel_db: &Arc<RwLock<VesselDatabase>>,
    health_check: &mut crate::db::HealthCheckManager,
    db_url: &str,
    op_name: &str,
    mut op: F,
) -> Option<T>
where
    F: FnMut(&VesselDatabase) -> Result<T, Box<dyn std::error::Error>>,
{
    let first = op(&read_db(vessel_db));
    match first {
        Ok(v) => Some(v),
        Err(e) => {
            warn!("Database error during {}: {}", op_name, e);
            if is_connection_error(e.as_ref()) && health_check.force_reconnect(vessel_db, db_url).is_ok() {
                match op(&read_db(vessel_db)) {
                    Ok(v) => {
                        info!("{} retry succeeded after reconnection", op_name);
                        Some(v)
                    }
                    Err(e) => {
                        warn!("{} retry failed: {}", op_name, e);
                        None
                    }
                }
            } else {
                None
            }
        }
    }
}

pub struct RouterLoop {
    // CAN I/O
    socket: CanSocket,
    // Message assembly
    reader: N2kStreamReader,
    // Static config (needed for frame/message filters)
    config: Config,
    // Monitors
    vessel_monitor: VesselMonitor,
    time_monitor: crate::time_monitor::TimeMonitor,
    env_monitor: EnvironmentalMonitor,
    // Persistence handlers
    vessel_status_handler: VesselStatusHandler,
    environmental_status_handler: EnvironmentalStatusHandler,
    // Broadcasters
    udp_broadcaster: UdpBroadcaster,
    signalk_broadcaster: SignalKBroadcaster,
    ais_target_cache: Arc<Mutex<AisTargetCache>>,
    // Database
    vessel_db: Arc<RwLock<VesselDatabase>>,
    // Metrics & health
    pub(crate) metrics: AppMetrics,
    metrics_logger: MetricsLogger,
    db_health_check: HealthCheckManager,
    // Health monitor (recording side)
    health: HealthHandle,
    // Last observed moored state, used by "Auto On" to detect moored -> moving edges
    last_moored: Option<bool>,
    // Bus explorer: observes every frame, transmits the router's own node traffic
    bus_explorer: BusExplorer,
    // When the last "CAN write failed" warning was logged (rate limit)
    last_tx_warn: Option<Instant>,
    // The masthead wind sensor's current correction table (PGN 130900)
    wind_correction: WindCorrectionTracker,
}

/// Records the latest moored state and reports whether it just flipped from moored to
/// moving. The first observation only seeds the state, so startup never counts as an edge.
fn mooring_departure(last: &mut Option<bool>, moored: bool) -> bool {
    let departed = *last == Some(true) && !moored;
    *last = Some(moored);
    departed
}

impl RouterLoop {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        socket: CanSocket,
        reader: N2kStreamReader,
        config: Config,
        vessel_monitor: VesselMonitor,
        time_monitor: crate::time_monitor::TimeMonitor,
        env_monitor: EnvironmentalMonitor,
        vessel_status_handler: VesselStatusHandler,
        environmental_status_handler: EnvironmentalStatusHandler,
        udp_broadcaster: UdpBroadcaster,
        signalk_broadcaster: SignalKBroadcaster,
        ais_target_cache: Arc<Mutex<AisTargetCache>>,
        vessel_db: Arc<RwLock<VesselDatabase>>,
        metrics: AppMetrics,
        metrics_logger: MetricsLogger,
        db_health_check: HealthCheckManager,
        health: HealthHandle,
        bus_explorer: BusExplorer,
    ) -> Self {
        // Seeded from the newest stored table so a restart keeps labelling corrected wind.
        let last_table_id = read_db(&vessel_db)
            .get_last_wind_correction_table_id()
            .unwrap_or_else(|e| {
                warn!("Could not load the last wind correction table: {}", e);
                None
            });
        Self {
            socket,
            reader,
            config,
            vessel_monitor,
            time_monitor,
            env_monitor,
            vessel_status_handler,
            environmental_status_handler,
            udp_broadcaster,
            signalk_broadcaster,
            ais_target_cache,
            vessel_db,
            metrics,
            metrics_logger,
            db_health_check,
            health,
            last_moored: None,
            bus_explorer,
            last_tx_warn: None,
            wind_correction: WindCorrectionTracker::new(last_table_id),
        }
    }

    /// Infinite event loop — reads CAN frames, assembles N2k messages, dispatches to
    /// `process_n2k_message`, and handles periodic tasks (metrics logging, DB health check).
    pub fn run(&mut self) -> ! {
        loop {
            self.health.record_heartbeat(Instant::now());
            // Bus explorer transmit, at the top so it runs on every iteration: the `continue`s
            // below for filtered frames skip the periodic section at the bottom, and the node
            // needs a steady cadence (claim settle timing, stall detection).
            self.transmit_outgoing(Instant::now());
            match CanBus::read_nmea2k_frame(&self.socket) {
                Ok((extended_id, data)) => {
                    self.metrics.can_frames += 1;
                    self.health.record_frame(Instant::now());

                    let id = Identifier::from_can_id(extended_id);
                    let accepted = should_process_frame_by_id(&self.config, id);
                    // The explorer sees every frame, including the ones the filter drops.
                    self.bus_explorer.on_frame(extended_id, &data, accepted, Instant::now());
                    if !accepted {
                        continue;
                    }

                    self.metrics.can_processed_frames += 1;

                    if let Some(n2k_frame) = self.reader.process_frame(extended_id, &data) {
                        self.metrics.nmea_messages += 1;
                        self.bus_explorer.on_decoded(&n2k_frame, Instant::now());

                        if !should_process_n2k_message(&self.config, &n2k_frame.message) {
                            continue;
                        }

                        self.metrics.nmea_processed_messages += 1;

                        let now = Instant::now();
                        self.process_n2k_message(&n2k_frame, now);
                        self.health.record_work(Instant::now(), now.elapsed());
                    }
                }
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut
                    {
                        // Expected timeout — fall through to periodic tasks
                    } else {
                        self.metrics.can_errors += 1;
                        warn!("Error reading CAN frame: {}", e);
                        warn!("CAN bus connection lost. Attempting to reconnect...");

                        self.socket = CanBus::open_can_socket_with_retry(&self.config.can.interface);
                        if let Err(e) = CanBus::configure_nmea2k_socket(&mut self.socket) {
                            eprintln!("Fatal: Failed to configure CAN socket after reconnect: {}", e);
                            eprintln!("CAN interface: {}", self.config.can.interface);
                            std::process::exit(1);
                        }

                        info!("Reconnected to CAN bus. Resuming operation");
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
            }

            // Periodic tasks (run on every iteration, including timeouts)
            self.metrics_logger.check_and_log(&mut self.metrics);

            let db_url = self.config.database.connection.connection_url();
            let health_check_started = Instant::now();
            let health_check_result = self.db_health_check.check_and_reconnect(&self.vessel_db, &db_url);
            self.health.record_work(Instant::now(), health_check_started.elapsed());
            match health_check_result {
                Ok(true) => {
                    // Reconnection occurred — reload trip state
                    let db = read_db(&self.vessel_db);
                    self.vessel_status_handler.load_last_trip(&db);
                }
                Ok(false) => {}
                Err(e) => {
                    eprintln!("Fatal: Database connection lost and reconnection failed: {}", e);
                    std::process::exit(1);
                }
            }
        }
    }

    /// Route a fully-assembled N2k message through all monitors, handlers, and broadcasters.
    ///
    /// This is `pub(crate)` so test code can inject synthetic frames directly without
    /// going through the CAN socket. `now` must be passed by the caller — never call
    /// `Instant::now()` inside business logic.
    pub(crate) fn process_n2k_message(&mut self, frame: &N2kFrame, now: Instant) {
        if let Some(stream) = stream_of(&frame.message) {
            self.health.record_stream(stream, now);
        }

        self.time_monitor.handle_message(frame, now);

        if let Ok(mut cache) = self.ais_target_cache.lock() {
            cache.handle_message(frame, now);
        }

        if self.is_udp_broadcast_enabled() {
            self.udp_broadcaster.handle_message(frame, now);
        }

        if self.is_signalk_enabled() {
            self.signalk_broadcaster.handle_message(frame, now);
        }

        let sync = self.time_monitor.time_sync_status();
        self.metrics.gnss_time_skew = sync.skew;
        self.metrics.gnss_time_skew_status = sync.status;
        self.health.record_time_sync(sync.status, now);

        /* debugging stuff */
        /*
        match &frame.message {
            nmea2k::pgns::N2kMessage::PositionRapidUpdate(pos) => {
                print!("Received Position Rapid Update: lat {:.6}, lon {:.6} at {:?}\n", pos.latitude, pos.longitude, now);
            }
            _ => {} // Ignore messages we're not interested in
        }
        */

        self.update_signalk_time_sync_status(&sync);

        if sync.status == TimeSyncStatus::Synchronized {
            // Independent of the tracking and metrics switches: the current table must be known
            // whenever reports are written, and every change must reach the history.
            if let nmea2k::pgns::N2kMessage::WindCorrectionTable(table) = &frame.message {
                self.handle_wind_correction_table(table, now);
            }

            let tracking_enabled = self.is_vessel_tracking_enabled();
            let auto_on = self.is_auto_on_enabled();
            // The vessel monitor must keep running while tracking is off if Auto On is
            // armed, otherwise it can never see the boat start moving.
            if tracking_enabled || auto_on {
                self.vessel_monitor.handle_message(frame, now);
            }
            if auto_on {
                let moored = self.vessel_monitor.is_moored(now);
                if mooring_departure(&mut self.last_moored, moored) {
                    self.apply_auto_on();
                }
            } else {
                self.last_moored = None;
            }

            if tracking_enabled || self.is_vessel_tracking_enabled() {
                if self.is_signalk_enabled() {
                    let moored = self.vessel_monitor.is_moored(now);
                    self.broadcast_mooring_status(moored, now);
                }
                // Usually one report; a departure also yields the path travelled while it
                // was being detected, oldest first.
                let mut reports = self.vessel_monitor.generate_reports(now);
                for report in &mut reports {
                    report.wind_correction_table_id =
                        self.wind_correction.resolve(report.wind_correction_tag);
                }
                write_until_failure(reports.into_iter().filter(|r| r.is_valid()), |report| {
                    self.handle_vessel_status_write(report, now)
                });
            }

            if self.is_metrics_enabled() {
                self.env_monitor.handle_message(frame, now);
                self.handle_env_status_write(now);
            }
        } else {
            warn!("Skipping message processing - time not synchronized - skew {}", sync);
        }
    }
 
    // ── Private helpers ──────────────────────────────────────────────────────

    /// Writes the bus explorer's outgoing frames. A full transmit queue (`ENOBUFS`/`WouldBlock`)
    /// is backpressure: the explorer keeps the frames and retries on the next iteration. Any other
    /// write error is counted, warned about at most once a minute, and drops the queued frames; it
    /// never reopens the socket. The 10 ms write timeout bounds a write on a full socket buffer.
    fn transmit_outgoing(&mut self, now: Instant) {
        let socket = &self.socket;
        let report = self
            .bus_explorer
            .transmit(now, |f| CanBus::write_nmea2k_frame(socket, f.id, &f.data));
        record_tx(&mut self.metrics, &report);
        if let Some((e, dropped)) = &report.failure {
            if tx_warn_due(&mut self.last_tx_warn, now) {
                warn!(
                    "CAN write failed ({}); dropped {} queued frame(s). Further write errors are \
                     counted in the metrics and logged at most once a minute",
                    e, dropped
                );
            }
        }
    }

    fn update_signalk_time_sync_status(&mut self, sync: &crate::time_monitor::TimeSyncStatusAndSkew) {
        let status_str = match sync.status {
            TimeSyncStatus::Synchronized => "synced".to_string(),
            _ => "not_synced".to_string(),
        };            
        self.signalk_broadcaster.update_time_sync_status(status_str, sync.skew);
    }
    
    /// Returns false when the write failed, even after a reconnect.
    fn handle_vessel_status_write(
        &mut self,
        vessel_status: crate::vessel_monitor::VesselStatus,
        now: Instant,
    ) -> bool {
        let db_url = self.config.database.connection.connection_url();
        let result = with_db_retry(
            &self.vessel_db,
            &mut self.db_health_check,
            &db_url,
            "vessel status write",
            |db| self.vessel_status_handler.handle_vessel_status(db, &vessel_status),
        );
        self.health
            .record_db_result(DbKind::Vessel, result.is_some(), now);
        if let Some(true) = result {
            self.metrics.vessel_reports += 1;
        }
        result.is_some()
    }

    /// Records a PGN 130900 broadcast as the current table and stores it when it changed. A
    /// failed write is not marked stored, so the next broadcast (60 s) retries it.
    fn handle_wind_correction_table(
        &mut self,
        table: &nmea2k::pgns::WindCorrectionTable,
        now: Instant,
    ) {
        if !self.wind_correction.observe(table.table_id) {
            return;
        }
        let first_seen = chrono::DateTime::<chrono::Utc>::from(
            crate::utilities::dirty_instant_to_systemtime(now),
        );
        let db_url = self.config.database.connection.connection_url();
        let stored = with_db_retry(
            &self.vessel_db,
            &mut self.db_health_check,
            &db_url,
            "wind correction table write",
            |db| db.insert_wind_correction_table(table, first_seen),
        );
        if stored.is_some() {
            self.wind_correction.mark_stored(table.table_id);
            info!(
                "Wind correction table {:08X} stored (enabled {}, {} rows)",
                table.table_id,
                table.enabled,
                table.rows.len()
            );
        }
    }

    fn handle_env_status_write(&mut self, now: Instant) {
        let db_url = self.config.database.connection.connection_url();
        let result = with_db_retry(
            &self.vessel_db,
            &mut self.db_health_check,
            &db_url,
            "environmental write",
            |db| self.environmental_status_handler.handle_environment_status(db, &mut self.env_monitor, now),
        );
        // `Some(0)` means nothing was due, i.e. no write was attempted: not evidence of health.
        if result.is_none() || result.is_some_and(|count| count > 0) {
            self.health.record_db_result(DbKind::Env, result.is_some(), now);
        }
        if let Some(count) = result {
            self.metrics.env_reports += count as u64;
        }
    }

    fn is_metrics_enabled(&self) -> bool {
        let db = read_db(&self.vessel_db);
        db.get_system_status("metrics_enabled").unwrap_or(false)
    }

    fn is_vessel_tracking_enabled(&self) -> bool {
        let db = read_db(&self.vessel_db);
        db.get_system_status("tracking_enabled").unwrap_or(false)
    }

    fn is_auto_on_enabled(&self) -> bool {
        let db = read_db(&self.vessel_db);
        db.get_system_status("auto_on_enabled").unwrap_or(false)
    }

    /// Switch position and meteo tracking on after the vessel leaves its mooring.
    fn apply_auto_on(&self) {
        let db = read_db(&self.vessel_db);
        for key in ["tracking_enabled", "metrics_enabled"] {
            if db.get_system_status(key).unwrap_or(false) {
                continue;
            }
            match db.set_system_status(key, true) {
                Ok(()) => info!(key, "Auto On: vessel started moving, enabled"),
                Err(e) => warn!(key, error = %e, "Auto On: failed to enable"),
            }
        }
    }

    fn is_signalk_enabled(&self) -> bool {
        let db = read_db(&self.vessel_db);
        let user_conf = db.get_system_status("signalk_enabled").unwrap_or(false);
        user_conf && self.config.signalk.enabled
    }

    fn is_udp_broadcast_enabled(&self) -> bool {
        let db = read_db(&self.vessel_db);
        let user_conf = db.get_system_status("udp_broadcast_enabled").unwrap_or(false);
        user_conf && self.config.udp.enabled
    }

    fn broadcast_mooring_status(&self, vessel_moored_status: bool, now: Instant) {
        use crate::web::signalk_messages::{SignalKDelta, SignalKUpdate, SignalKValue, vessel_context};
        let channels = crate::web::get_signalk_channels();
        let timestamp = crate::utilities::instant_to_rfc3339(now);
        let mooring_value: u8 = if vessel_moored_status { 1 } else { 0 };
        let delta = SignalKDelta {
            context: vessel_context(&self.config.signalk.vessel_uuid),
            updates: vec![SignalKUpdate {
                source: None,
                timestamp,
                values: vec![SignalKValue {
                    path: "vessel.mooringStatus".to_string(),
                    value: serde_json::json!(mooring_value),
                }],
                source_ref: "router.vesselStatus".to_string(),
            }],
        };
        let _ = channels.send(delta);
    }
}

/// Open the configured CAN interface, build every monitor and handler the pipeline needs,
/// and hand control to [`RouterLoop::run`]. Never returns.
///
/// Called by `main` once the database and web server are up and `can.enabled` is true.
pub fn run_can_pipeline(
    config: Config,
    vessel_db: Arc<RwLock<VesselDatabase>>,
    ais_target_cache: Arc<Mutex<AisTargetCache>>,
    udp_broadcaster: UdpBroadcaster,
    health: HealthHandle,
    bus_registry: SharedBusRegistry,
) -> ! {
    let interface = &config.can.interface;
    info!("Opening CAN interface: {}", interface);

    let mut socket = CanBus::open_can_socket_with_retry(interface);
    if let Err(e) = CanBus::configure_nmea2k_socket(&mut socket) {
        eprintln!("Fatal: Failed to configure CAN socket: {}", e);
        eprintln!("CAN interface: {}", interface);
        std::process::exit(1);
    }

    info!("Listening for NMEA2000 messages");

    // Create NMEA2000 stream reader
    let reader = N2kStreamReader::new();

    // Create vessel monitor with config
    info!(
        "Creating vessel monitor with underway interval: {} seconds",
        config.database.vessel_status.interval_underway_seconds
    );
    let vessel_monitor = VesselMonitor::new(
        config.database.vessel_status.interval_underway(),
        config.database.vessel_status.interval_moored(),
    );

    // Create time monitor
    let time_monitor = crate::time_monitor::TimeMonitor::new(
        config.time.skew_threshold_ms,
        config.time.set_system_time,
    );

    // Create environmental monitor with config
    let env_monitor = EnvironmentalMonitor::new();

    // Create vessel status handler
    let mut vessel_status_handler = VesselStatusHandler::new();

    // Create environmental status handler
    let environmental_status_handler =
        EnvironmentalStatusHandler::new(&config.database.environmental);

    // Load the last trip from database
    {
        let db = read_db(&vessel_db);
        vessel_status_handler.load_last_trip(&db);
        vessel_status_handler.load_last_vessel_status(&db);
    }

    // Application metrics tracking
    let metrics = AppMetrics::new();
    let metrics_logger = MetricsLogger::new(Duration::from_secs(60));

    // Database health check manager
    let db_health_check = HealthCheckManager::new(
        Duration::from_secs(60),
        config.database.connection.pool_min,
        config.database.connection.pool_max,
    );

    // Create SignalK broadcaster (if enabled)
    let signalk_broadcaster = SignalKBroadcaster::new(
        config.signalk.rate_limit_ms,
        config.signalk.vessel_uuid.clone(),
    );

    // Created last, right before the loop starts reading: the node's 2 s listen window starts here.
    let bus_explorer = BusExplorer::new(bus_registry, &config.can.node, Instant::now());

    RouterLoop::new(
        socket,
        reader,
        config,
        vessel_monitor,
        time_monitor,
        env_monitor,
        vessel_status_handler,
        environmental_status_handler,
        udp_broadcaster,
        signalk_broadcaster,
        ais_target_cache,
        vessel_db,
        metrics,
        metrics_logger,
        db_health_check,
        health,
        bus_explorer,
    )
    .run()
}

#[cfg(test)]
mod transmit_tests {
    use super::{record_tx, tx_warn_due, TX_WARN_INTERVAL};
    use crate::app_metrics::AppMetrics;
    use crate::bus_explorer::TxReport;
    use std::time::{Duration, Instant};

    #[test]
    fn backpressure_is_not_an_error() {
        let mut metrics = AppMetrics::new();
        record_tx(&mut metrics, &TxReport { written: 5, backpressure: true, failure: None });
        assert_eq!((metrics.can_tx_frames, metrics.can_tx_backpressure, metrics.can_tx_errors), (5, 1, 0));
    }

    #[test]
    fn failure_is_counted_as_error() {
        let mut metrics = AppMetrics::new();
        let failure = Some((std::io::Error::from_raw_os_error(100), 15));
        record_tx(&mut metrics, &TxReport { written: 5, backpressure: false, failure });
        assert_eq!((metrics.can_tx_frames, metrics.can_tx_backpressure, metrics.can_tx_errors), (5, 0, 1));
    }

    #[test]
    fn tx_warning_rate_limited_to_once_a_minute() {
        let t0 = Instant::now();
        let mut last = None;
        assert!(tx_warn_due(&mut last, t0));
        assert!(!tx_warn_due(&mut last, t0 + Duration::from_secs(1)));
        assert!(!tx_warn_due(&mut last, t0 + TX_WARN_INTERVAL - Duration::from_millis(1)));
        assert!(tx_warn_due(&mut last, t0 + TX_WARN_INTERVAL));
        assert!(!tx_warn_due(&mut last, t0 + TX_WARN_INTERVAL + Duration::from_secs(1)));
    }
}

#[cfg(test)]
mod auto_on_tests {
    use super::mooring_departure;

    #[test]
    fn first_observation_is_never_an_edge() {
        let mut last = None;
        assert!(!mooring_departure(&mut last, false));
        assert_eq!(last, Some(false));
    }

    #[test]
    fn moored_to_moving_fires_once() {
        let mut last = Some(true);
        assert!(mooring_departure(&mut last, false));
        assert!(!mooring_departure(&mut last, false));
    }

    #[test]
    fn staying_moored_or_arriving_does_not_fire() {
        let mut last = Some(false);
        assert!(!mooring_departure(&mut last, true));
        assert!(!mooring_departure(&mut last, true));
    }
}

#[cfg(test)]
mod report_batch_tests {
    use super::write_until_failure;

    #[test]
    fn stops_at_the_first_failed_write() {
        let mut attempted = Vec::new();
        write_until_failure([1, 2, 3, 4], |n| {
            attempted.push(n);
            n != 2
        });
        assert_eq!(attempted, vec![1, 2]);
    }

    #[test]
    fn writes_everything_when_all_succeed() {
        let mut attempted = Vec::new();
        write_until_failure([1, 2, 3], |n| {
            attempted.push(n);
            true
        });
        assert_eq!(attempted, vec![1, 2, 3]);
    }
}
