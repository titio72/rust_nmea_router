use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Json, Response},
    routing::delete,
    routing::get,
    routing::post,
    routing::put,
    Router,
};
use serde::{Deserialize, Serialize};
use std::{
    backtrace::Backtrace,
    sync::atomic::{AtomicBool, Ordering},
    sync::Arc,
    sync::RwLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn, Span};

use crate::ais_target_cache::{AisTargetCache, AisTargetData};
use crate::bus_explorer::snapshot::{build_snapshot, BusSnapshot};
use crate::bus_explorer::SharedBusRegistry;
use crate::config::Config;
use crate::db::operations::sync::{
    classify_uuids_to_push, compute_uuids_to_push, SyncManifestPayload, SyncManifestResult,
    SyncResult,
};
use crate::db::{
    CompassDeviationBucket, HeatmapData, LastPosition, MultiMetricData, NavAnalysisRow,
    SpeedDistributionData, TrackPoint, TripLegsData, TripSummary, TwaDistributionData,
    VesselDatabase, WebMetricData, WindStatisticsData,
};
use crate::web::auth::JwtSecret;
use crate::web::broadcast_manager::SignalKBroadcastChannels;
use chrono::{DateTime, NaiveDate, Utc};

const MAX_IMPORT_TRIP_UPLOAD_BYTES: usize = 100 * 1024 * 1024; // 100 MiB
const MAX_POINTS_LIMIT: usize = 10_000;

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<RwLock<VesselDatabase>>,
    pub config: Arc<Config>,
    pub signalk_broadcast: Arc<SignalKBroadcastChannels>,
    pub backup_in_progress: Arc<AtomicBool>,
    pub jwt_secret: Arc<JwtSecret>,
    pub ais_cache: Arc<std::sync::Mutex<AisTargetCache>>,
    pub poller_status: Arc<std::sync::Mutex<crate::forecast_poller::ForecastPollerStatus>>,
    pub polars: Option<std::sync::Arc<crate::polars::PolarTable>>,
    pub land_mask: Option<std::sync::Arc<crate::land_mask::LandMask>>,
    /// Whether the UDP broadcaster actually initialized at startup (config-enabled AND socket
    /// bind succeeded). Distinct from `config.udp.enabled`, which only reflects the config file.
    pub udp_broadcast_available: bool,
    /// Shared health monitor; evaluated on every `/api/health` request.
    pub health: crate::health::HealthHandle,
    /// NMEA2000 device registry written by the CAN loop; read by `/api/bus/devices`.
    pub bus_registry: SharedBusRegistry,
}

impl AppState {
    /// Get a read guard for the database. Handles poisoned locks gracefully.
    pub fn db(&self) -> std::sync::RwLockReadGuard<'_, VesselDatabase> {
        self.db.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn polars(&self) -> Option<&crate::polars::PolarTable> {
        self.polars.as_deref()
    }

    pub fn land_mask(&self) -> Option<&crate::land_mask::LandMask> {
        self.land_mask.as_deref()
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ApiResponse<T> {
    pub status: String,
    pub data: Option<T>,
    pub error: Option<String>,
}

impl<T> ApiResponse<T> {
    pub fn ok(data: T) -> Self {
        Self {
            status: "ok".to_string(),
            data: Some(data),
            error: None,
        }
    }

    pub fn error(message: String) -> Self {
        Self {
            status: "error".to_string(),
            data: None,
            error: Some(message),
        }
    }
}

// Query parameters
#[derive(Debug, Deserialize)]
pub struct TripIdQuery {
    pub id: u32,
}

#[derive(Debug, Deserialize)]
pub struct TripLegQuery {
    pub trip_id: u32,
    pub leg_number: u32,
}

#[derive(Debug, Deserialize)]
pub struct SetNavWindowBody {
    pub nav_start: Option<String>,
    pub nav_end: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct NavAnalysisQuery {
    pub trip_id: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct TripUuidQuery {
    pub uuid: String,
}

// Query parameters
#[derive(Debug, Deserialize)]
pub struct TripDescriptionQuery {
    pub id: u32,
    pub description: String,
}

#[derive(Debug, Deserialize)]
pub struct TripNoSyncQuery {
    pub id: u32,
    pub no_sync: bool,
}

#[derive(Debug, Deserialize)]
pub struct CorrectEngineStatusQuery {
    pub trip_id: u32,
    pub start_timestamp: String,
    pub end_timestamp: String,
    pub engine_on: bool,
}

#[derive(Debug, Deserialize)]
pub struct FixMooringStatusQuery {
    pub start_timestamp: String,
    pub end_timestamp: String,
    pub is_moored: bool,
}

#[derive(Debug, Deserialize)]
pub struct TrackQuery {
    pub trip_id: Option<u32>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub max_points: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct MetricsQuery {
    pub metric: String,
    pub trip_id: Option<u32>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub max_points: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct BatchMetricsQuery {
    pub metrics: String, // comma-separated metric_id values, e.g. "1,2,4,5,6"
    pub trip_id: Option<u32>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub max_points: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct TripsQuery {
    pub year: Option<i32>,
    pub last_months: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct TimeRangeQuery {
    pub id: Option<u32>,
    pub start: Option<String>,
    pub end: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CompassDeviationQuery {
    pub start: String,
    pub end: String,
    #[serde(default = "default_min_speed_kn")]
    pub min_speed_kn: f64,
}

fn default_min_speed_kn() -> f64 {
    5.0
}

#[derive(Debug, Deserialize)]
pub struct ExportTripQuery {
    pub id: u32,
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct HeatmapQuery {
    pub date: String, // Date in YYYY-MM-DD format
}

#[derive(Debug, Serialize)]
pub struct ExportFileInfo {
    pub name: String,
    pub size: u64,
    pub modified: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TrackingStatusRequest {
    pub enabled: bool,
}

#[derive(Debug, Serialize)]
pub struct TrackingStatusResponse {
    pub enabled: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct MetricsStatusRequest {
    pub enabled: bool,
}

#[derive(Debug, Serialize)]
pub struct MetricsStatusResponse {
    pub enabled: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct AutoOnStatusRequest {
    pub enabled: bool,
}

#[derive(Debug, Serialize)]
pub struct AutoOnStatusResponse {
    pub enabled: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SignalKStatusRequest {
    pub enabled: bool,
}

#[derive(Debug, Serialize)]
pub struct SignalKStatusResponse {
    pub enabled: bool,
}

#[derive(Debug, Serialize)]
pub struct BackupResponse {
    pub file: String,
}

#[derive(Debug, Serialize)]
pub struct BackupFileInfo {
    pub name: String,
    pub size: u64,
    pub modified: String,
}

#[derive(Debug, Deserialize)]
pub struct DeleteBackupQuery {
    pub file: Option<String>,
    pub all: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct DownloadBackupQuery {
    pub file: String,
}

#[derive(Debug, Deserialize)]
pub struct ForecastAreaIdQuery {
    pub id: u32,
}

#[derive(Debug, Deserialize)]
pub struct ForecastGridPointsQuery {
    pub timestamp: String,
}

#[derive(Debug, Deserialize)]
pub struct ForecastRouteQuery {
    pub waypoints: String, // "lat1,lon1;lat2,lon2;…" — at least 2 pairs
    pub departure: String,
    pub motoring_speed_kn: f64,
    /// Fraction of raw polar speed to use (0–1). Default 1.0 (full polar speed).
    #[serde(default = "default_polar_efficiency")]
    pub polar_efficiency: f64,
    /// Motor instead of sail when effective polar speed is below this threshold (kn). Default 0.
    #[serde(default)]
    pub min_sail_speed_kn: f64,
    /// Motor instead of sail when the true wind angle is tighter (closer to the wind) than
    /// this, regardless of what the polar table would otherwise report. Default 60°.
    #[serde(default = "default_min_twa_deg")]
    pub min_twa_deg: f64,
}

fn default_polar_efficiency() -> f64 {
    1.0
}
fn default_min_twa_deg() -> f64 {
    60.0
}

#[derive(Debug, Deserialize)]
pub struct OptimalRouteQuery {
    pub from_lat: f64,
    pub from_lon: f64,
    pub to_lat: f64,
    pub to_lon: f64,
    pub departure: String, // ISO 8601 UTC, e.g. "2026-06-01T06:00:00Z"
    pub motoring_speed_kn: f64,
    #[serde(default = "default_polar_efficiency")]
    pub polar_efficiency: f64,
    #[serde(default)]
    pub min_sail_speed_kn: f64,
    /// Motor instead of sail when the true wind angle is tighter (closer to the wind) than
    /// this, regardless of what the polar table would otherwise report. Default 60°.
    #[serde(default = "default_min_twa_deg")]
    pub min_twa_deg: f64,
    #[serde(default)]
    pub sail_weight_kn: f64,
    /// Whether to route around land/islands using the configured land mask. Default true.
    /// Omitted from older clients, so it must default on to preserve existing behavior.
    #[serde(default = "default_avoid_land")]
    pub avoid_land: bool,
}

fn default_avoid_land() -> bool {
    true
}

#[derive(Debug, Serialize)]
pub struct ForecastStatusResponse {
    pub online: bool,
    pub last_fetch: Option<String>,
    pub next_fetch: Option<String>,
    pub area_count: u64,
    pub point_count: u64,
}

fn parse_datetime_str(s: &str) -> Result<DateTime<Utc>, StatusCode> {
    // Try RFC3339 first (e.g. "2026-01-20T10:00:00Z")
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Utc));
    }
    // Fall back to SQL-style UTC datetime (e.g. "2026-01-20 10:00:00")
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .map(|ndt| DateTime::from_naive_utc_and_offset(ndt, Utc))
        .map_err(|_| StatusCode::BAD_REQUEST)
}

fn parse_optional_datetime(s: &Option<String>) -> Result<Option<DateTime<Utc>>, StatusCode> {
    match s {
        None => Ok(None),
        Some(s) => parse_datetime_str(s).map(Some),
    }
}

fn parse_required_datetime(s: &str) -> Result<DateTime<Utc>, StatusCode> {
    parse_datetime_str(s)
}

pub async fn get_trips(
    State(state): State<AppState>,
    Query(params): Query<TripsQuery>,
) -> Result<Json<ApiResponse<Vec<TripSummary>>>, StatusCode> {
    match state.db().fetch_trips(params.year, params.last_months) {
        Ok(trips) => Ok(Json(ApiResponse::ok(trips))),
        Err(e) => {
            error!(error = %e, "Failed to fetch trips");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

/// A trip summary plus the ids of its chronological neighbours, for prev/next navigation.
#[derive(Serialize)]
pub struct TripWithNeighbours {
    #[serde(flatten)]
    trip: TripSummary,
    prev_trip_id: Option<u32>,
    next_trip_id: Option<u32>,
}

pub async fn get_trip(
    State(state): State<AppState>,
    Query(params): Query<TripIdQuery>,
) -> Result<Json<ApiResponse<TripWithNeighbours>>, StatusCode> {
    let db = state.db();
    match db.fetch_trip(params.id) {
        Ok(res_trip) => {
            if let Some(trip) = res_trip {
                let (prev_trip_id, next_trip_id) =
                    db.fetch_trip_neighbours(params.id).unwrap_or_else(|e| {
                        warn!(error = %e, trip_id = params.id, "Failed to fetch trip neighbours");
                        (None, None)
                    });
                Ok(Json(ApiResponse::ok(TripWithNeighbours {
                    trip,
                    prev_trip_id,
                    next_trip_id,
                })))
            } else {
                error!(trip_id = params.id, "Trip not found");
                Ok(Json(ApiResponse::error(format!(
                    "Trip {} not found",
                    params.id
                ))))
            }
        }
        Err(e) => {
            error!(error = %e, "Failed to fetch trip");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

pub async fn get_trip_by_uuid(
    State(state): State<AppState>,
    Query(params): Query<TripUuidQuery>,
) -> Result<Json<ApiResponse<TripSummary>>, StatusCode> {
    match state.db().fetch_trip_by_uuid(&params.uuid) {
        Ok(Some(trip)) => Ok(Json(ApiResponse::ok(trip))),
        Ok(None) => {
            error!(uuid = %params.uuid, "Trip not found by UUID");
            Ok(Json(ApiResponse::error(format!(
                "Trip with UUID {} not found",
                params.uuid
            ))))
        }
        Err(e) => {
            error!(error = %e, "Failed to fetch trip by UUID");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

pub async fn get_track(
    State(state): State<AppState>,
    Query(params): Query<TrackQuery>,
) -> Result<Json<ApiResponse<Vec<TrackPoint>>>, StatusCode> {
    let start = parse_optional_datetime(&params.start)?;
    let end = parse_optional_datetime(&params.end)?;
    match state.db().fetch_track(
        params.trip_id,
        start,
        end,
        params.max_points.map(|n| n.min(MAX_POINTS_LIMIT)),
    ) {
        Ok(mut track) => {
            if let Some(polars) = state.polars() {
                let t_polar = std::time::Instant::now();
                for point in &mut track {
                    if let (Some(tws), Some(twa_360), Some(actual)) = (
                        point.average_wind_speed_kn,
                        point.average_wind_angle_deg,
                        point.avg_speed_kn,
                    ) {
                        let twa = twa_360.min(360.0 - twa_360);
                        if let Some(polar_spd) = polars.boat_speed(twa, tws) {
                            point.polar_speed_kn = Some(polar_spd);
                            if polar_spd > 0.0 {
                                point.polar_ratio = Some(actual / polar_spd * 100.0);
                            }
                        }
                    }
                }
                info!(
                    operation = "get_track",
                    phase = "polar_enrichment",
                    rows = track.len(),
                    elapsed_ms = t_polar.elapsed().as_secs_f64() * 1000.0,
                    "timing"
                );
            }
            Ok(Json(ApiResponse::ok(track)))
        }
        Err(e) => {
            error!(error = %e, "Failed to fetch track");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

/// Most recent stored vessel position; `data` is null when none has been recorded.
pub async fn get_last_position(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<Option<LastPosition>>>, StatusCode> {
    match state.db().fetch_last_position() {
        Ok(position) => Ok(Json(ApiResponse::ok(position))),
        Err(e) => {
            error!(error = %e, "Failed to fetch last position");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

pub async fn get_metrics(
    State(state): State<AppState>,
    Query(params): Query<MetricsQuery>,
) -> Result<Json<ApiResponse<Vec<WebMetricData>>>, StatusCode> {
    let start = parse_optional_datetime(&params.start)?;
    let end = parse_optional_datetime(&params.end)?;
    match state.db().fetch_metrics(
        &params.metric,
        params.trip_id,
        start,
        end,
        params.max_points.map(|n| n.min(MAX_POINTS_LIMIT)),
    ) {
        Ok(metrics) => Ok(Json(ApiResponse::ok(metrics))),
        Err(e) => {
            error!(error = %e, "Failed to fetch metrics");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

pub async fn get_metrics_batch(
    State(state): State<AppState>,
    Query(params): Query<BatchMetricsQuery>,
) -> Result<Json<ApiResponse<MultiMetricData>>, StatusCode> {
    // Parse comma-separated metric ids into u8 values
    let metric_ids: Result<Vec<u8>, _> = params
        .metrics
        .split(',')
        .map(|s| s.trim().parse::<u8>())
        .collect();
    let metric_ids = match metric_ids {
        Ok(ids) if !ids.is_empty() => ids,
        _ => {
            return Ok(Json(ApiResponse::error(
                "Invalid or empty metrics parameter".to_string(),
            )))
        }
    };
    let start = parse_optional_datetime(&params.start)?;
    let end = parse_optional_datetime(&params.end)?;
    match state.db().fetch_metrics_batch(
        &metric_ids,
        params.trip_id,
        start,
        end,
        params.max_points.map(|n| n.min(MAX_POINTS_LIMIT)),
    ) {
        Ok(data) => Ok(Json(ApiResponse::ok(data))),
        Err(e) => {
            error!(error = %e, "Failed to fetch metrics batch");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

pub async fn get_speed_distribution(
    State(state): State<AppState>,
    Query(params): Query<TimeRangeQuery>,
) -> Result<Json<ApiResponse<SpeedDistributionData>>, StatusCode> {
    let start = parse_optional_datetime(&params.start)?;
    let end = parse_optional_datetime(&params.end)?;
    match state.db().fetch_speed_distribution(params.id, start, end) {
        Ok(distribution) => Ok(Json(ApiResponse::ok(distribution))),
        Err(e) => {
            error!(error = %e, "Failed to fetch speed distribution");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

pub async fn get_wind_statistics(
    State(state): State<AppState>,
    Query(params): Query<TimeRangeQuery>,
) -> Result<Json<ApiResponse<WindStatisticsData>>, StatusCode> {
    let start = parse_optional_datetime(&params.start)?;
    let end = parse_optional_datetime(&params.end)?;
    match state.db().fetch_wind_statistics(params.id, start, end) {
        Ok(statistics) => Ok(Json(ApiResponse::ok(statistics))),
        Err(e) => {
            error!(error = %e, "Failed to fetch wind statistics");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

pub async fn get_twa_distribution(
    State(state): State<AppState>,
    Query(params): Query<TimeRangeQuery>,
) -> Result<Json<ApiResponse<TwaDistributionData>>, StatusCode> {
    let start = parse_optional_datetime(&params.start)?;
    let end = parse_optional_datetime(&params.end)?;
    match state.db().fetch_twa_distribution(params.id, start, end) {
        Ok(distribution) => Ok(Json(ApiResponse::ok(distribution))),
        Err(e) => {
            error!(error = %e, "Failed to fetch TWA distribution");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

pub async fn get_compass_deviation(
    State(state): State<AppState>,
    Query(params): Query<CompassDeviationQuery>,
) -> Result<Json<ApiResponse<Vec<CompassDeviationBucket>>>, StatusCode> {
    let start = parse_required_datetime(&params.start)?;
    let end = parse_required_datetime(&params.end)?;
    match state
        .db()
        .fetch_compass_deviation(start, end, params.min_speed_kn)
    {
        Ok(buckets) => Ok(Json(ApiResponse::ok(buckets))),
        Err(e) => {
            error!(error = %e, "Failed to fetch compass deviation");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

pub async fn get_trip_legs(
    State(state): State<AppState>,
    Query(params): Query<TripIdQuery>,
) -> Result<Json<ApiResponse<TripLegsData>>, StatusCode> {
    match state.db().fetch_trip_legs(params.id) {
        Ok(legs_data) => Ok(Json(ApiResponse::ok(legs_data))),
        Err(e) => {
            error!(error = %e, "Failed to fetch trip legs");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

pub async fn get_monthly_statistics(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<crate::db::MonthlyStatistics>>, StatusCode> {
    match state.db().fetch_monthly_statistics() {
        Ok(stats) => Ok(Json(ApiResponse::ok(stats))),
        Err(e) => {
            error!(error = %e, "Failed to fetch monthly statistics");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

pub async fn update_trip_description(
    State(state): State<AppState>,
    Json(params): Json<TripDescriptionQuery>,
) -> Result<Json<ApiResponse<()>>, StatusCode> {
    info!(?params, "POST /api/trip_description called");

    match state
        .db()
        .update_trip_description(params.id as i64, &params.description)
    {
        Ok(()) => {
            info!(trip_id = params.id, description = %params.description, "Trip description updated successfully");
            Ok(Json(ApiResponse::ok(())))
        }
        Err(e) => {
            error!(error = %e, trip_id = params.id, "Failed to update trip description");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

/// Mark a trip as "do not sync" (never pushed to the trips viewer), or clear the mark.
pub async fn set_trip_no_sync(
    State(state): State<AppState>,
    Json(params): Json<TripNoSyncQuery>,
) -> Json<ApiResponse<()>> {
    match state.db().set_trip_no_sync(params.id as i64, params.no_sync) {
        Ok(()) => {
            info!(trip_id = params.id, no_sync = params.no_sync, "Trip no_sync mark updated");
            Json(ApiResponse::ok(()))
        }
        Err(e) => {
            error!(error = %e, trip_id = params.id, "Failed to update trip no_sync mark");
            Json(ApiResponse::error(e.to_string()))
        }
    }
}

pub async fn delete_trip(
    State(state): State<AppState>,
    Query(params): Query<TripIdQuery>,
) -> Result<Json<ApiResponse<()>>, StatusCode> {
    match state.db().delete_trip(params.id) {
        Ok(()) => {
            info!(trip_id = params.id, "Trip deleted successfully");
            Ok(Json(ApiResponse::ok(())))
        }
        Err(e) => {
            error!(error = %e, trip_id = params.id, "Failed to delete trip");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

pub async fn trim_trip(
    State(state): State<AppState>,
    Query(params): Query<TripIdQuery>,
) -> Result<Json<ApiResponse<()>>, StatusCode> {
    match state.db().trim_trip(params.id) {
        Ok(()) => {
            info!(trip_id = params.id, "Trip trimmed successfully");
            Ok(Json(ApiResponse::ok(())))
        }
        Err(e) => {
            error!(error = %e, trip_id = params.id, "Failed to trim trip");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

pub async fn bump_trip_version(
    State(state): State<AppState>,
    Query(params): Query<TripIdQuery>,
) -> Result<Json<ApiResponse<()>>, StatusCode> {
    match state.db().bump_trip_version(params.id as i64) {
        Ok(()) => {
            info!(trip_id = params.id, "Trip version bumped");
            Ok(Json(ApiResponse::ok(())))
        }
        Err(e) => {
            error!(error = %e, trip_id = params.id, "Failed to bump trip version");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

pub async fn correct_engine_status(
    State(state): State<AppState>,
    Json(params): Json<CorrectEngineStatusQuery>,
) -> Result<Json<ApiResponse<()>>, StatusCode> {
    info!(?params, "POST /api/correct_engine_status called");

    let start = parse_required_datetime(&params.start_timestamp)?;
    let end = parse_required_datetime(&params.end_timestamp)?;
    let engine_on = if params.engine_on {
        crate::utilities::EngineStatus::On
    } else {
        crate::utilities::EngineStatus::Off
    };

    match state
        .db()
        .correct_engine_status(params.trip_id, start, end, engine_on)
    {
        Ok(()) => {
            info!(
                trip_id = params.trip_id,
                "Engine status corrected successfully"
            );
            Ok(Json(ApiResponse::ok(())))
        }
        Err(e) => {
            error!(error = %e, trip_id = params.trip_id, "Failed to correct engine status");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

pub async fn fix_mooring_status(
    State(state): State<AppState>,
    Json(params): Json<FixMooringStatusQuery>,
) -> Result<Json<ApiResponse<crate::db::FixMooringReport>>, StatusCode> {
    info!(?params, "POST /api/fix_mooring_status called");

    let start = parse_required_datetime(&params.start_timestamp)?;
    let end = parse_required_datetime(&params.end_timestamp)?;
    let moored_interval_secs = state.config.database.vessel_status.interval_moored_seconds;

    match state
        .db()
        .fix_mooring_status(start, end, params.is_moored, moored_interval_secs)
    {
        Ok(report) => {
            info!(?report, "Mooring status corrected successfully");
            Ok(Json(ApiResponse::ok(report)))
        }
        Err(e) => {
            error!(error = %e, "Failed to correct mooring status");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

pub async fn invalidate_trip_legs(
    State(state): State<AppState>,
    Query(params): Query<TripIdQuery>,
) -> Result<Json<ApiResponse<()>>, StatusCode> {
    match state.db().invalidate_trip_legs_cache(params.id) {
        Ok(()) => {
            info!(trip_id = params.id, "Trip legs cache invalidated");
            Ok(Json(ApiResponse::ok(())))
        }
        Err(e) => {
            error!(error = %e, trip_id = params.id, "Failed to invalidate trip legs cache");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

pub async fn export_trip(
    State(state): State<AppState>,
    Query(params): Query<ExportTripQuery>,
) -> Result<Json<ApiResponse<String>>, StatusCode> {
    // Determine the export path, rejecting any user-supplied path with traversal characters
    let export_path = match params.path.as_deref() {
        None => format!("static/exports/trip_{}.json", params.id),
        Some(p) => {
            if std::path::Path::new(p).is_absolute() || p.contains("..") || p.contains('\\') {
                return Ok(Json(ApiResponse::error("Invalid export path".to_string())));
            }
            p.to_string()
        }
    };

    info!(trip_id = params.id, path = %export_path, "Exporting trip");

    match state.db().export_trip(params.id as i64, &export_path) {
        Ok(()) => {
            info!(trip_id = params.id, path = %export_path, "Trip exported successfully");
            Ok(Json(ApiResponse::ok(format!(
                "Trip {} exported to {}",
                params.id, export_path
            ))))
        }
        Err(e) => {
            error!(error = %e, trip_id = params.id, "Failed to export trip");
            {
                let bt = Backtrace::force_capture();
                error!(?bt, "Backtrace for error");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    }
}

pub async fn import_trip(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<Json<ApiResponse<String>>, StatusCode> {
    // Process multipart fields with better error logging
    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                let field_name = field.name().unwrap_or("unknown").to_string();
                info!("Received field: {}", field_name);

                // Only process the "file" field
                if field_name != "file" {
                    continue;
                }

                // Read the field as bytes to better handle large files
                match field.bytes().await {
                    Ok(file_bytes) => {
                        info!(
                            "Processing uploaded JSON file for trip import, content size: {} bytes",
                            file_bytes.len()
                        );

                        // Convert bytes to UTF-8 string
                        let json_content = match std::str::from_utf8(&file_bytes) {
                            Ok(content) => content,
                            Err(e) => {
                                error!(error = %e, "Uploaded file is not valid UTF-8 JSON");
                                return Ok(Json(ApiResponse::error(
                                    "Uploaded file is not valid UTF-8 JSON".to_string(),
                                )));
                            }
                        };

                        let json_string = json_content.to_string();
                        let state_clone = state.clone();
                        let import_result = tokio::task::spawn_blocking(move || {
                            state_clone.db().import_trip(&json_string, false)
                        })
                        .await
                        .map_err(|e| {
                            error!("Import trip task panicked: {:?}", e);
                            StatusCode::INTERNAL_SERVER_ERROR
                        })?;
                        match import_result {
                            Ok(trip_id) => {
                                info!(trip_id = trip_id, "Trip imported successfully");
                                return Ok(Json(ApiResponse::ok(format!(
                                    "Trip imported successfully with ID: {}",
                                    trip_id
                                ))));
                            }
                            Err(e) => {
                                error!(error = %e, "Failed to import trip");
                                let error_msg = e.to_string();
                                return Ok(Json(ApiResponse::error(error_msg)));
                            }
                        }
                    }
                    Err(read_err) => {
                        error!(error = %read_err, "Failed to read uploaded file content");
                        let error_msg = format!("Failed to read file: {}", read_err);
                        return Ok(Json(ApiResponse::error(error_msg)));
                    }
                }
            }
            Ok(None) => {
                info!("No more multipart fields");
                break;
            }
            Err(multipart_err) => {
                error!(error = %multipart_err, "Multipart parsing error");
                let error_msg = format!("Multipart parsing error: {}", multipart_err);
                return Ok(Json(ApiResponse::error(error_msg)));
            }
        }
    }

    Ok(Json(ApiResponse::error("No file uploaded".to_string())))
}

pub async fn list_exports() -> Result<Json<ApiResponse<Vec<ExportFileInfo>>>, StatusCode> {
    use std::fs;
    use std::path::Path;

    let export_dir = Path::new("static/exports");

    // Create the directory if it doesn't exist
    if !export_dir.exists() {
        match fs::create_dir_all(export_dir) {
            Ok(_) => {}
            Err(e) => {
                error!(error = %e, "Failed to create exports directory");
                return Ok(Json(ApiResponse::error(e.to_string())));
            }
        }
    }

    match fs::read_dir(export_dir) {
        Ok(entries) => {
            let mut files = Vec::new();

            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let Ok(metadata) = path.metadata() {
                        if let Some(name) = path.file_name() {
                            if let Some(name_str) = name.to_str() {
                                // Only include JSON files
                                if name_str.ends_with(".json") {
                                    let modified = metadata
                                        .modified()
                                        .map(|time| {
                                            chrono::DateTime::<chrono::Utc>::from(time)
                                                .format("%Y-%m-%d %H:%M:%S UTC")
                                                .to_string()
                                        })
                                        .unwrap_or_else(|_| "Unknown".to_string());

                                    files.push(ExportFileInfo {
                                        name: name_str.to_string(),
                                        size: metadata.len(),
                                        modified,
                                    });
                                }
                            }
                        }
                    }
                }
            }

            // Sort by name (most recent first, assuming naming convention)
            files.sort_by(|a, b| b.name.cmp(&a.name));

            info!("Found {} export files", files.len());
            Ok(Json(ApiResponse::ok(files)))
        }
        Err(e) => {
            error!(error = %e, "Failed to read exports directory");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

pub async fn get_heatmap(
    State(state): State<AppState>,
    Query(params): Query<HeatmapQuery>,
) -> Result<Json<ApiResponse<HeatmapData>>, StatusCode> {
    let date =
        NaiveDate::parse_from_str(&params.date, "%Y-%m-%d").map_err(|_| StatusCode::BAD_REQUEST)?;
    match state.db().fetch_heatmap(date) {
        Ok(heatmap) => Ok(Json(ApiResponse::ok(heatmap))),
        Err(e) => {
            error!(error = %e, "Failed to fetch heatmap");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

/// GET /api/health — alarms and stream/DB/loop ages. 200 when healthy, 503 otherwise.
pub async fn get_health(State(state): State<AppState>) -> impl IntoResponse {
    let report = state.health.report(std::time::Instant::now());
    let status = StatusCode::from_u16(report.http_status_code())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(report))
}

/// GET /api/bus/devices — every device seen on the NMEA2000 bus, with identity, PGNs and status.
pub async fn get_bus_devices(State(state): State<AppState>) -> Json<ApiResponse<BusSnapshot>> {
    // The guard is dropped at the end of the block, before the response is returned.
    let snapshot = {
        let reg = state.bus_registry.lock().unwrap_or_else(|e| e.into_inner());
        build_snapshot(
            &reg,
            &state.config.can.source_filter,
            state.config.can.enabled,
            std::time::Instant::now(),
        )
    };
    Json(ApiResponse::ok(snapshot))
}

pub async fn get_tracking_status(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<TrackingStatusResponse>>, StatusCode> {
    // Get tracking status from database
    let enabled = state
        .db()
        .get_system_status("tracking_enabled")
        .unwrap_or(true);

    let response = TrackingStatusResponse { enabled };
    Ok(Json(ApiResponse::ok(response)))
}

pub async fn set_tracking_status(
    State(state): State<AppState>,
    Json(request): Json<TrackingStatusRequest>,
) -> Result<Json<ApiResponse<TrackingStatusResponse>>, StatusCode> {
    info!(?request, "POST /api/tracking/status called");

    // Save tracking status to database
    if let Err(e) = state
        .db()
        .set_system_status("tracking_enabled", request.enabled)
    {
        error!(error = %e, "Failed to set tracking status in database");
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }

    let response = TrackingStatusResponse {
        enabled: request.enabled,
    };
    info!("Tracking status updated to: {}", request.enabled);
    Ok(Json(ApiResponse::ok(response)))
}

pub async fn get_metrics_status(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<MetricsStatusResponse>>, StatusCode> {
    // Get metrics status from database
    let enabled = state
        .db()
        .get_system_status("metrics_enabled")
        .unwrap_or(true);

    let response = MetricsStatusResponse { enabled };
    Ok(Json(ApiResponse::ok(response)))
}

pub async fn set_metrics_status(
    State(state): State<AppState>,
    Json(request): Json<MetricsStatusRequest>,
) -> Result<Json<ApiResponse<MetricsStatusResponse>>, StatusCode> {
    info!(?request, "POST /api/metrics/status called");

    // Save metrics status to database (persistent across restarts)
    if let Err(e) = state
        .db()
        .set_system_status("metrics_enabled", request.enabled)
    {
        error!("Failed to save metrics status to database: {}", e);
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }

    let response = MetricsStatusResponse {
        enabled: request.enabled,
    };

    info!("Metrics status updated to: {}", request.enabled);
    Ok(Json(ApiResponse::ok(response)))
}

pub async fn get_auto_on_status(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<AutoOnStatusResponse>>, StatusCode> {
    let enabled = state
        .db()
        .get_system_status("auto_on_enabled")
        .unwrap_or(false);
    Ok(Json(ApiResponse::ok(AutoOnStatusResponse { enabled })))
}

pub async fn set_auto_on_status(
    State(state): State<AppState>,
    Json(request): Json<AutoOnStatusRequest>,
) -> Result<Json<ApiResponse<AutoOnStatusResponse>>, StatusCode> {
    info!(?request, "POST /api/auto_on/status called");

    if let Err(e) = state
        .db()
        .set_system_status("auto_on_enabled", request.enabled)
    {
        error!("Failed to save auto-on status to database: {}", e);
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }

    info!("Auto On status updated to: {}", request.enabled);
    Ok(Json(ApiResponse::ok(AutoOnStatusResponse {
        enabled: request.enabled,
    })))
}

pub async fn get_signalk_status(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<SignalKStatusResponse>>, StatusCode> {
    // Get signalk status from database
    let enabled = state
        .db()
        .get_system_status("signalk_enabled")
        .unwrap_or(false);

    let response = SignalKStatusResponse { enabled };
    Ok(Json(ApiResponse::ok(response)))
}

pub async fn set_udp_broadcast_status(
    State(state): State<AppState>,
    Json(request): Json<SignalKStatusRequest>,
) -> Result<Json<ApiResponse<SignalKStatusResponse>>, StatusCode> {
    info!(?request, "POST /api/udp_broadcast/status called");

    // Save UDP broadcast status to database
    if let Err(e) = state
        .db()
        .set_system_status("udp_broadcast_enabled", request.enabled)
    {
        error!(error = %e, "Failed to set UDP broadcast status in database");
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }

    let response = SignalKStatusResponse {
        enabled: request.enabled,
    };

    info!("UDP broadcast status updated to: {}", request.enabled);
    Ok(Json(ApiResponse::ok(response)))
}

pub async fn get_udp_broadcast_status(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<SignalKStatusResponse>>, StatusCode> {
    // Get UDP broadcast status from database
    let enabled = state
        .db()
        .get_system_status("udp_broadcast_enabled")
        .unwrap_or(false);

    let response = SignalKStatusResponse { enabled };
    Ok(Json(ApiResponse::ok(response)))
}

pub async fn set_signalk_status(
    State(state): State<AppState>,
    Json(request): Json<SignalKStatusRequest>,
) -> Result<Json<ApiResponse<SignalKStatusResponse>>, StatusCode> {
    info!(?request, "POST /api/signalk/status called");

    // Save signalk status to database
    if let Err(e) = state
        .db()
        .set_system_status("signalk_enabled", request.enabled)
    {
        error!(error = %e, "Failed to set signalk status");
        return Ok(Json(ApiResponse::error(e.to_string())));
    }

    let response = SignalKStatusResponse {
        enabled: request.enabled,
    };

    info!("SignalK status updated to: {}", request.enabled);
    Ok(Json(ApiResponse::ok(response)))
}

pub async fn download_backup(
    Query(params): Query<DownloadBackupQuery>,
) -> Result<Response<Body>, StatusCode> {
    let filename = &params.file;

    // Prevent path traversal
    if filename.contains('/') || filename.contains('\\') || filename.contains("..") {
        return Err(StatusCode::BAD_REQUEST);
    }

    let path = std::path::Path::new("backups").join(filename);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(StatusCode::NOT_FOUND),
        Err(e) => {
            error!(error = %e, file = %filename, "Failed to read backup file");
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let disposition = format!("attachment; filename=\"{}\"", filename);
    let response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/gzip")
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(Body::from(bytes))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    info!(file = %filename, "Backup download served");
    Ok(response)
}

pub async fn list_backups() -> Result<Json<ApiResponse<Vec<BackupFileInfo>>>, StatusCode> {
    use std::fs;

    let backup_dir = std::path::Path::new("backups");
    if !backup_dir.exists() {
        return Ok(Json(ApiResponse::ok(vec![])));
    }

    match fs::read_dir(backup_dir) {
        Ok(entries) => {
            let mut files = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let (Ok(metadata), Some(name_str)) =
                        (path.metadata(), path.file_name().and_then(|n| n.to_str()))
                    {
                        let modified = metadata
                            .modified()
                            .map(|t| {
                                chrono::DateTime::<chrono::Utc>::from(t)
                                    .format("%Y-%m-%d %H:%M:%S UTC")
                                    .to_string()
                            })
                            .unwrap_or_else(|_| "Unknown".to_string());
                        files.push(BackupFileInfo {
                            name: name_str.to_string(),
                            size: metadata.len(),
                            modified,
                        });
                    }
                }
            }
            files.sort_by(|a, b| b.name.cmp(&a.name));
            Ok(Json(ApiResponse::ok(files)))
        }
        Err(e) => {
            error!(error = %e, "Failed to read backups directory");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

pub async fn delete_backup(
    Query(params): Query<DeleteBackupQuery>,
) -> Result<Json<ApiResponse<()>>, StatusCode> {
    use std::fs;

    let backup_dir = std::path::Path::new("backups");

    if params.all.unwrap_or(false) {
        // Delete all backup files
        match fs::read_dir(backup_dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file() {
                        if let Err(e) = fs::remove_file(&path) {
                            error!(path = %path.display(), error = %e, "Failed to delete backup file");
                            return Ok(Json(ApiResponse::error(format!(
                                "Failed to delete {}: {}",
                                path.display(),
                                e
                            ))));
                        }
                    }
                }
                info!("All backups deleted");
                Ok(Json(ApiResponse::ok(())))
            }
            Err(e) => {
                error!(error = %e, "Failed to read backups directory");
                Ok(Json(ApiResponse::error(e.to_string())))
            }
        }
    } else if let Some(filename) = params.file {
        // Validate filename to prevent path traversal
        if filename.contains('/') || filename.contains('\\') || filename.contains("..") {
            return Ok(Json(ApiResponse::error("Invalid filename".to_string())));
        }
        let path = backup_dir.join(&filename);
        match fs::remove_file(&path) {
            Ok(()) => {
                info!(file = %filename, "Backup deleted");
                Ok(Json(ApiResponse::ok(())))
            }
            Err(e) => {
                error!(error = %e, file = %filename, "Failed to delete backup");
                Ok(Json(ApiResponse::error(format!(
                    "Failed to delete {}: {}",
                    filename, e
                ))))
            }
        }
    } else {
        Ok(Json(ApiResponse::error(
            "Specify 'file' or 'all=true'".to_string(),
        )))
    }
}

pub async fn post_backup(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<BackupResponse>>, StatusCode> {
    // Reject concurrent backup requests atomically
    if state
        .backup_in_progress
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return Ok(Json(ApiResponse::error(
            "A backup is already in progress".to_string(),
        )));
    }

    let backup_dir = std::path::Path::new("backups");
    if !backup_dir.exists() {
        if let Err(e) = std::fs::create_dir_all(backup_dir) {
            state.backup_in_progress.store(false, Ordering::Release);
            error!(error = %e, "Failed to create backup directory");
            return Ok(Json(ApiResponse::error(format!(
                "Failed to create backup directory: {}",
                e
            ))));
        }
    }

    let filename = format!("backup_{}.gz", chrono::Utc::now().format("%Y%m%d_%H%M%S"));
    let output_path = backup_dir.join(&filename);
    let output_str = output_path.to_string_lossy().to_string();

    let db_cfg = &state.config.database.connection;
    let user = db_cfg.username.clone();
    let password = db_cfg.password.clone();

    info!(output = %output_str, "Starting database backup");

    let result = tokio::process::Command::new("./scripts/backup.sh")
        .arg(&user)
        .arg(&password)
        .arg(&output_str)
        .output()
        .await;

    state.backup_in_progress.store(false, Ordering::Release);

    match result {
        Ok(output) if output.status.success() => {
            info!(file = %filename, "Backup completed successfully");
            Ok(Json(ApiResponse::ok(BackupResponse { file: filename })))
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            error!(stderr = %stderr, "Backup script failed");
            Ok(Json(ApiResponse::error(format!(
                "Backup failed: {}",
                stderr
            ))))
        }
        Err(e) => {
            error!(error = %e, "Failed to execute backup script");
            Ok(Json(ApiResponse::error(format!(
                "Failed to execute backup script: {}",
                e
            ))))
        }
    }
}

pub async fn system_shutdown() -> Result<Json<ApiResponse<String>>, StatusCode> {
    info!("System shutdown requested via API");

    // Spawn shutdown in background so we can return a response first
    tokio::spawn(async {
        // Brief delay to allow the HTTP response to be sent
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

        let shutdown_script = std::path::Path::new("./shutdown.sh");
        if shutdown_script.exists() {
            info!("Executing shutdown.sh");
            let _ = tokio::process::Command::new("./shutdown.sh").spawn();
        } else {
            info!("Executing system shutdown via systemctl");
            let _ = tokio::process::Command::new("systemctl")
                .arg("poweroff")
                .spawn();
        }
    });

    Ok(Json(ApiResponse::ok("Shutdown initiated".to_string())))
}

async fn get_read_only(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "read_only": state.config.web.read_only }))
}

/// Server-side feature flags derived from the static config, so the UI can hide
/// controls that would otherwise be inconsequential (e.g. a toggle for a broadcaster
/// that is disabled in config and therefore cannot be enabled at runtime).
#[derive(Debug, Serialize)]
pub struct CapabilitiesResponse {
    pub udp_broadcast: bool,
}

async fn get_capabilities(State(state): State<AppState>) -> Json<CapabilitiesResponse> {
    Json(CapabilitiesResponse {
        udp_broadcast: state.udp_broadcast_available,
    })
}

// ---------------------------------------------------------------------------
// Sync endpoints
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub struct SyncStatusResponse {
    last_synced_at: Option<String>,
    push_enabled: bool,
}

pub async fn get_sync_status(
    State(state): State<AppState>,
) -> Json<ApiResponse<SyncStatusResponse>> {
    match state.db().get_sync_status() {
        Ok(status) => Json(ApiResponse::ok(SyncStatusResponse {
            last_synced_at: status.last_synced_at,
            push_enabled: state.config.sync.enabled,
        })),
        Err(e) => {
            error!(error = %e, "Failed to get sync status");
            Json(ApiResponse::error(e.to_string()))
        }
    }
}

fn err_chain(e: &dyn std::error::Error) -> String {
    let mut msg = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        msg.push_str(": ");
        msg.push_str(&c.to_string());
        cause = c.source();
    }
    msg
}

#[derive(Debug, Deserialize)]
pub struct SyncPushQuery {
    #[serde(default)]
    pub dry_run: bool,
}

pub async fn post_sync_push(
    State(state): State<AppState>,
    Query(query): Query<SyncPushQuery>,
) -> Json<ApiResponse<SyncResult>> {
    let dry_run = query.dry_run;
    let sync_cfg = &state.config.sync;

    if !sync_cfg.enabled {
        return Json(ApiResponse::error(
            "Sync push is not enabled in config".to_string(),
        ));
    }
    if sync_cfg.target_url.is_empty() {
        return Json(ApiResponse::error(
            "sync.target_url is not configured".to_string(),
        ));
    }
    let api_key = match &sync_cfg.api_key {
        Some(k) => k.clone(),
        None => {
            return Json(ApiResponse::error(
                "sync.api_key is not configured".to_string(),
            ))
        }
    };

    let trip_versions = match state.db().get_trip_versions_to_sync() {
        Ok(v) => v,
        Err(e) => {
            error!(error = %e, "Sync: failed to get trip versions");
            return Json(ApiResponse::error(format!("DB error: {}", e)));
        }
    };

    let synced_at = chrono::Utc::now().to_rfc3339();

    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(sync_cfg.timeout_secs))
        .danger_accept_invalid_certs(sync_cfg.accept_invalid_certs)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            error!(error = %e, "Sync: failed to build HTTP client");
            return Json(ApiResponse::error(format!("HTTP client error: {}", e)));
        }
    };

    let base_url = sync_cfg.target_url.trim_end_matches('/').to_string();

    // Step 1: Send the version manifest. The remote deletes any of its own
    // trips whose UUID isn't in this map (orphans) and returns exactly the
    // UUIDs it needs — new to it, or at a lower version than reported here.
    let manifest_url = format!("{}/api/sync/manifest", base_url);
    let manifest = SyncManifestPayload {
        trip_versions,
        dry_run,
    };
    let manifest_resp = match client
        .post(&manifest_url)
        .bearer_auth(&api_key)
        .json(&manifest)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let detail = err_chain(&e);
            error!(url = %manifest_url, error = %detail, "Sync: manifest HTTP request failed");
            return Json(ApiResponse::error(format!(
                "Manifest push failed: {}",
                detail
            )));
        }
    };
    if !manifest_resp.status().is_success() {
        let http_status = manifest_resp.status().as_u16();
        let body = manifest_resp.text().await.unwrap_or_default();
        error!(http_status, body = %body, "Sync: manifest rejected by remote");
        return Json(ApiResponse::error(format!(
            "Remote returned HTTP {}: {}",
            http_status, body
        )));
    }
    let manifest_result: ApiResponse<SyncManifestResult> = match manifest_resp.json().await {
        Ok(r) => r,
        Err(e) => {
            let detail = err_chain(&e);
            error!(error = %detail, "Sync: failed to parse manifest response");
            return Json(ApiResponse::error(format!(
                "Bad manifest response: {}",
                detail
            )));
        }
    };
    if manifest_result.status != "ok" {
        return Json(ApiResponse::error(
            manifest_result
                .error
                .unwrap_or_else(|| "Manifest step failed".to_string()),
        ));
    }
    let manifest_data = manifest_result.data.unwrap_or(SyncManifestResult {
        deleted_count: 0,
        uuids_to_push: vec![],
        to_add: vec![],
        to_update: vec![],
        to_delete: vec![],
    });

    if dry_run {
        // Preview only: describe what would happen, write nothing, push nothing.
        let to_add = match state.db().get_trip_summaries_by_uuids(&manifest_data.to_add) {
            Ok(v) => v,
            Err(e) => {
                error!(error = %e, "Sync (dry run): failed to look up to-add trip summaries");
                return Json(ApiResponse::error(format!("DB error: {}", e)));
            }
        };
        let to_update = match state.db().get_trip_summaries_by_uuids(&manifest_data.to_update) {
            Ok(v) => v,
            Err(e) => {
                error!(error = %e, "Sync (dry run): failed to look up to-update trip summaries");
                return Json(ApiResponse::error(format!("DB error: {}", e)));
            }
        };
        info!(
            to_add = to_add.len(),
            to_update = to_update.len(),
            to_delete = manifest_data.to_delete.len(),
            "Sync dry run complete"
        );
        return Json(ApiResponse::ok(SyncResult {
            deleted_count: manifest_data.to_delete.len(),
            upserted_count: 0,
            synced_at: chrono::Utc::now().to_rfc3339(),
            dry_run: true,
            to_add,
            to_update,
            to_delete: manifest_data.to_delete,
        }));
    }

    let (deleted_count, uuids_to_push) = (manifest_data.deleted_count, manifest_data.uuids_to_push);

    // Step 2: Fetch and send exactly the trips the remote asked for.
    let updated_trips = match state.db().get_trips_by_uuids(&uuids_to_push) {
        Ok(v) => v,
        Err(e) => {
            error!(error = %e, "Sync: failed to fetch trips by UUID");
            return Json(ApiResponse::error(format!("DB error: {}", e)));
        }
    };

    let trip_url = format!("{}/api/sync/trip", base_url);
    let mut upserted_count = 0usize;
    for trip_value in &updated_trips {
        let trip_resp = match client
            .post(&trip_url)
            .bearer_auth(&api_key)
            .json(trip_value)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let uuid = trip_value["trip"]["uuid"].as_str().unwrap_or("unknown");
                error!(uuid, error = %err_chain(&e), "Sync: trip send failed");
                continue;
            }
        };
        if !trip_resp.status().is_success() {
            let uuid = trip_value["trip"]["uuid"].as_str().unwrap_or("unknown");
            let http_status = trip_resp.status().as_u16();
            error!(uuid, http_status, "Sync: remote rejected trip");
            continue;
        }
        let trip_result: ApiResponse<serde_json::Value> = match trip_resp.json().await {
            Ok(r) => r,
            Err(e) => {
                warn!(error = %err_chain(&e), "Sync: failed to parse trip response");
                continue;
            }
        };
        if trip_result.status == "ok" {
            upserted_count += 1;
        } else {
            let uuid = trip_value["trip"]["uuid"].as_str().unwrap_or("unknown");
            warn!(uuid, error = ?trip_result.error, "Sync: remote failed to upsert trip");
        }
    }

    // Purely cosmetic now — no sync-decision code reads this. A push that failed
    // for some UUIDs simply leaves the remote's version behind for that UUID, so
    // the next manifest diff catches it again automatically.
    if let Err(e) = state
        .db()
        .set_system_status_string("last_synced_at", &synced_at)
    {
        error!(error = %e, "Sync: failed to persist last_synced_at locally");
    }

    info!(deleted_count, upserted_count, "Sync push complete");
    Json(ApiResponse::ok(SyncResult {
        deleted_count,
        upserted_count,
        synced_at,
        dry_run: false,
        to_add: vec![],
        to_update: vec![],
        to_delete: vec![],
    }))
}

/// Returns Some(Response) with a 401 body if auth fails, None if auth passes.
fn verify_sync_token(state: &AppState, headers: &HeaderMap) -> Option<Response> {
    let reason: &str = match &state.config.sync.api_key {
        None => "sync.api_key not configured on this server",
        Some(expected) => {
            let token = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "));
            match token {
                Some(t) if t == expected.as_str() => return None,
                None => "Authorization header missing",
                Some(_) => "API key mismatch",
            }
        }
    };
    error!("Sync auth failed: {}", reason);
    Some(
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"status": "error", "error": reason})),
        )
            .into_response(),
    )
}

pub async fn post_sync_manifest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<SyncManifestPayload>,
) -> Response {
    if let Some(err) = verify_sync_token(&state, &headers) {
        return err;
    }

    let keep_uuids: Vec<String> = payload.trip_versions.keys().cloned().collect();

    if payload.dry_run {
        // Preview only: find what would be deleted/added/updated, write nothing.
        let to_delete = match state.db().find_orphan_trip_details(&keep_uuids) {
            Ok(v) => v,
            Err(e) => {
                error!(error = %e, "Sync manifest (dry run): find orphans failed");
                return Json(ApiResponse::<SyncManifestResult>::error(e.to_string()))
                    .into_response();
            }
        };
        let local_versions = match state.db().get_trip_versions() {
            Ok(v) => v,
            Err(e) => {
                error!(error = %e, "Sync manifest (dry run): failed to get local trip versions");
                return Json(ApiResponse::<SyncManifestResult>::error(e.to_string()))
                    .into_response();
            }
        };
        let (to_add, to_update) = classify_uuids_to_push(&local_versions, &payload.trip_versions);
        let uuids_to_push: Vec<String> =
            to_add.iter().chain(to_update.iter()).cloned().collect();

        info!(
            to_delete = to_delete.len(),
            to_add = to_add.len(),
            to_update = to_update.len(),
            "Sync manifest (dry run) computed"
        );
        return Json(ApiResponse::ok(SyncManifestResult {
            deleted_count: to_delete.len(),
            uuids_to_push,
            to_add,
            to_update,
            to_delete,
        }))
        .into_response();
    }

    let deleted_count = match state.db().delete_trips_not_in_uuids(&keep_uuids) {
        Ok(n) => n,
        Err(e) => {
            error!(error = %e, "Sync manifest: delete orphans failed");
            return Json(ApiResponse::<SyncManifestResult>::error(e.to_string())).into_response();
        }
    };

    let local_versions = match state.db().get_trip_versions() {
        Ok(v) => v,
        Err(e) => {
            error!(error = %e, "Sync manifest: failed to get local trip versions");
            return Json(ApiResponse::<SyncManifestResult>::error(e.to_string())).into_response();
        }
    };
    let uuids_to_push = compute_uuids_to_push(&local_versions, &payload.trip_versions);

    // Cosmetic only, matching post_sync_push — last_synced_at is display-only now.
    let synced_at = chrono::Utc::now().to_rfc3339();
    if let Err(e) = state
        .db()
        .set_system_status_string("last_synced_at", &synced_at)
    {
        error!(error = %e, "Sync manifest: failed to persist synced_at");
    }

    let push_count = uuids_to_push.len();
    info!(deleted_count, push_count, "Sync manifest applied");
    Json(ApiResponse::ok(SyncManifestResult {
        deleted_count,
        uuids_to_push,
        to_add: vec![],
        to_update: vec![],
        to_delete: vec![],
    }))
    .into_response()
}

pub async fn post_sync_trip(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(trip_value): Json<serde_json::Value>,
) -> Response {
    if let Some(err) = verify_sync_token(&state, &headers) {
        return err;
    }

    let json_str = match serde_json::to_string(&trip_value) {
        Ok(s) => s,
        Err(e) => return Json(ApiResponse::<()>::error(e.to_string())).into_response(),
    };

    match state.db().import_trip(&json_str, true) {
        Ok(_) => Json(ApiResponse::ok(())).into_response(),
        Err(e) => {
            error!(error = %e, "Sync trip: import failed");
            Json(ApiResponse::<()>::error(e.to_string())).into_response()
        }
    }
}

pub async fn set_nav_window(
    State(state): State<AppState>,
    Query(params): Query<TripLegQuery>,
    Json(body): Json<SetNavWindowBody>,
) -> Result<Json<ApiResponse<()>>, StatusCode> {
    let current_legs = state.db().fetch_trip_legs(params.trip_id);
    let (auto_start, auto_end) = match current_legs {
        Ok(data) => {
            let leg = data.legs.iter().find(|l| l.leg_number == params.leg_number);
            (
                leg.and_then(|l| l.nav_start_timestamp.clone()),
                leg.and_then(|l| l.nav_end_timestamp.clone()),
            )
        }
        Err(_) => (None, None),
    };

    match state.db().set_nav_override(
        params.trip_id,
        params.leg_number,
        body.nav_start.as_deref(),
        body.nav_end.as_deref(),
        auto_start.as_deref(),
        auto_end.as_deref(),
    ) {
        Ok(()) => Ok(Json(ApiResponse::ok(()))),
        Err(e) => {
            error!(error = %e, trip_id = params.trip_id, leg = params.leg_number, "Failed to set nav window override");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

pub async fn get_nav_analysis(
    State(state): State<AppState>,
    Query(params): Query<NavAnalysisQuery>,
) -> Result<Json<ApiResponse<Vec<NavAnalysisRow>>>, StatusCode> {
    match state.db().fetch_nav_analysis(params.trip_id) {
        Ok(rows) => Ok(Json(ApiResponse::ok(rows))),
        Err(e) => {
            error!(error = %e, "Failed to fetch nav analysis");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

pub async fn get_ais_targets(
    State(state): State<AppState>,
) -> Json<ApiResponse<Vec<AisTargetData>>> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    match state.ais_cache.lock() {
        Ok(c) => Json(ApiResponse::ok(c.get_recent(now_ms))),
        Err(_) => Json(ApiResponse::error("Cache unavailable".to_string())),
    }
}

pub async fn get_forecast_areas(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<Vec<crate::db::operations::forecast::ForecastArea>>>, StatusCode> {
    match state.db().list_forecast_areas() {
        Ok(areas) => Ok(Json(ApiResponse::ok(areas))),
        Err(e) => {
            error!(error = %e, "Failed to list forecast areas");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

pub async fn create_forecast_area(
    State(state): State<AppState>,
    Json(body): Json<crate::db::operations::forecast::NewForecastArea>,
) -> Result<Json<ApiResponse<u32>>, StatusCode> {
    match state.db().create_forecast_area(&body, Utc::now()) {
        Ok(id) => Ok(Json(ApiResponse::ok(id))),
        Err(e) => {
            error!(error = %e, "Failed to create forecast area");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

pub async fn delete_forecast_area(
    State(state): State<AppState>,
    Query(params): Query<ForecastAreaIdQuery>,
) -> Result<Json<ApiResponse<()>>, StatusCode> {
    match state.db().delete_forecast_area(params.id) {
        Ok(true) => Ok(Json(ApiResponse::ok(()))),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(e) => {
            error!(error = %e, area_id = params.id, "Failed to delete forecast area");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

pub async fn get_forecast_status(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<ForecastStatusResponse>>, StatusCode> {
    let poller = state
        .poller_status
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let (area_count, point_count) = state.db().get_forecast_counts().unwrap_or((0, 0));
    Ok(Json(ApiResponse::ok(ForecastStatusResponse {
        online: poller.online,
        last_fetch: poller
            .last_fetch
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
        next_fetch: poller
            .next_fetch
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
        area_count,
        point_count,
    })))
}

pub async fn refresh_forecast(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<String>>, StatusCode> {
    let areas = state.db().list_forecast_areas().unwrap_or_default();
    if areas.is_empty() {
        return Ok(Json(ApiResponse::error(
            "No forecast areas defined".to_string(),
        )));
    }
    let mut total_points = 0usize;
    for area in &areas {
        match crate::forecast::fetch_area_forecast(
            area.lat_min,
            area.lat_max,
            area.lon_min,
            area.lon_max,
        )
        .await
        {
            Ok(forecasts) => {
                let fetched_at = chrono::Utc::now();
                let db = state.db();
                let mut stored = 0usize;
                for f in &forecasts {
                    match db.insert_forecast(area.id, &f.model, f.lat, f.lon, fetched_at, &f.hourly)
                    {
                        Ok(()) => stored += 1,
                        Err(e) => warn!(area_id = area.id, error = %e,
                              "refresh_forecast: failed to store point"),
                    }
                }
                // Retain only this latest fetch per grid point (no history on the RPi).
                if stored > 0 {
                    if let Err(e) = db.prune_old_forecasts(area.id, fetched_at) {
                        warn!(area_id = area.id, error = %e,
                              "refresh_forecast: failed to prune old forecasts");
                    }
                }
                total_points += forecasts.len();
                let mut s = state
                    .poller_status
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                s.online = true;
                s.last_fetch = Some(fetched_at);
                s.next_fetch = Some(fetched_at + chrono::Duration::seconds(3 * 3600));
            }
            Err(e) => {
                warn!(area_id = area.id, error = %e,
                      "refresh_forecast: fetch failed");
                state
                    .poller_status
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .online = false;
                return Ok(Json(ApiResponse::error(format!(
                    "Fetch failed for area {}: {}",
                    area.id, e
                ))));
            }
        }
    }
    Ok(Json(ApiResponse::ok(format!(
        "{} grid points fetched",
        total_points
    ))))
}

pub async fn get_forecast_grid_points(
    State(state): State<AppState>,
    Query(params): Query<ForecastGridPointsQuery>,
) -> Result<Json<ApiResponse<Vec<crate::db::operations::forecast::GridPointForecast>>>, StatusCode>
{
    match state.db().get_grid_points_at(&params.timestamp) {
        Ok(pts) => Ok(Json(ApiResponse::ok(pts))),
        Err(e) => {
            error!(error = %e, "Failed to get grid points");
            Ok(Json(ApiResponse::error(e.to_string())))
        }
    }
}

pub async fn get_forecast_route(
    State(state): State<AppState>,
    Query(params): Query<ForecastRouteQuery>,
) -> Result<Json<ApiResponse<Vec<crate::forecast::RouteOverlayPoint>>>, StatusCode> {
    let departure = match chrono::DateTime::parse_from_rfc3339(&params.departure) {
        Ok(dt) => dt.with_timezone(&chrono::Utc),
        Err(_) => {
            return Ok(Json(ApiResponse::error(format!(
                "Invalid departure timestamp: {}",
                params.departure
            ))));
        }
    };
    let waypoints = match crate::forecast::parse_waypoints(&params.waypoints) {
        Ok(w) => w,
        Err(e) => return Ok(Json(ApiResponse::error(e))),
    };
    if params.motoring_speed_kn <= 0.0 {
        return Ok(Json(ApiResponse::error(
            "motoring_speed_kn must be positive".to_string(),
        )));
    }
    if !(0.0..=180.0).contains(&params.min_twa_deg) {
        return Ok(Json(ApiResponse::error(
            "min_twa_deg must be between 0 and 180".to_string(),
        )));
    }
    let fetches = match state.db().fetch_forecast_fetches() {
        Ok(f) => f,
        Err(e) => {
            error!(error = %e, "Failed to load forecast fetches for route");
            return Ok(Json(ApiResponse::error(e.to_string())));
        }
    };
    let track = crate::forecast::generate_route_track(
        &waypoints,
        departure,
        params.motoring_speed_kn,
        params.polar_efficiency,
        params.min_sail_speed_kn,
        params.min_twa_deg,
        state.polars(),
        &fetches,
    );
    let overlay = crate::forecast::compute_route_overlay(&track, &fetches);
    Ok(Json(ApiResponse::ok(overlay)))
}

#[derive(Debug, Serialize)]
pub struct OptimalRouteResponse {
    pub route: Vec<crate::forecast::RouteOverlayPoint>,
    pub frontiers: Vec<Vec<crate::routing::FrontierPoint>>,
}

pub async fn get_optimal_route(
    State(state): State<AppState>,
    Query(params): Query<OptimalRouteQuery>,
) -> Result<Json<ApiResponse<OptimalRouteResponse>>, StatusCode> {
    let polars = match state.polars() {
        Some(p) => p,
        None => {
            return Ok(Json(ApiResponse::error(
                "No polar table configured — cannot run isochrone routing".to_string(),
            )))
        }
    };

    let departure = match chrono::DateTime::parse_from_rfc3339(&params.departure) {
        Ok(dt) => dt.with_timezone(&chrono::Utc),
        Err(_) => {
            return Ok(Json(ApiResponse::error(format!(
                "Invalid departure timestamp: {}",
                params.departure
            ))))
        }
    };

    if params.motoring_speed_kn <= 0.0 {
        return Ok(Json(ApiResponse::error(
            "motoring_speed_kn must be positive".to_string(),
        )));
    }

    if params.sail_weight_kn < 0.0 {
        return Ok(Json(ApiResponse::error(
            "sail_weight_kn must be non-negative".to_string(),
        )));
    }

    if !(0.0..=180.0).contains(&params.min_twa_deg) {
        return Ok(Json(ApiResponse::error(
            "min_twa_deg must be between 0 and 180".to_string(),
        )));
    }

    let fetches = match state.db().fetch_forecast_fetches() {
        Ok(f) => f,
        Err(e) => {
            error!(error = %e, "Failed to load forecast fetches for optimal route");
            return Ok(Json(ApiResponse::error(e.to_string())));
        }
    };

    if fetches.is_empty() {
        return Ok(Json(ApiResponse::error(
            "No forecast data available".to_string(),
        )));
    }

    let result = crate::routing::run_isochrone(
        (params.from_lat, params.from_lon),
        (params.to_lat, params.to_lon),
        departure,
        params.motoring_speed_kn,
        params.polar_efficiency,
        params.min_sail_speed_kn,
        params.min_twa_deg,
        params.sail_weight_kn,
        polars,
        &fetches,
        if params.avoid_land {
            state.land_mask()
        } else {
            None
        },
    );

    // Derive speed_kn and twa_deg for each step from distance/time and wind forecast.
    // First point is the departure — no incoming step, so speed/twa are None.
    // reached_destination is not surfaced — callers receive the best-effort route regardless.
    let parsed_fetches = crate::forecast::parse_fetches(&fetches);
    let mut route_points: Vec<crate::forecast::RouteTrackPoint> =
        Vec::with_capacity(result.track.len());
    for (i, &(lat, lon, time)) in result.track.iter().enumerate() {
        if i == 0 {
            route_points.push(crate::forecast::RouteTrackPoint {
                lat,
                lon,
                time,
                speed_kn: None,
                twa_deg: None,
                relative_wind_deg: None,
                heading_deg: None,
            });
            continue;
        }
        let (prev_lat, prev_lon, prev_time) = result.track[i - 1];
        let step_hours = (time - prev_time).num_seconds() as f64 / 3600.0;
        let dist_nm = crate::utilities::haversine_distance_nm(prev_lat, prev_lon, lat, lon);
        let speed_kn = if step_hours > 0.0 {
            dist_nm / step_hours
        } else {
            0.0
        };
        let bearing = crate::utilities::haversine_heading(prev_lat, prev_lon, lat, lon);
        // Single wind sample for this step, taken at its start position/time — reused for both
        // the sail/motor decision below AND relative_wind_deg, so the two can never disagree (a
        // prior version recomputed relative_wind_deg later from a separately re-interpolated
        // end-of-step sample, which could silently differ from the sample that actually drove
        // the decision).
        let wind = crate::forecast::nearest_forecast_wind(&parsed_fetches, prev_lat, prev_lon, prev_time);
        let relative_wind_deg = wind.map(|(_, wd, _)| crate::forecast::compute_twa(bearing, wd));
        let twa_deg = wind
            .filter(|(ws, _, _)| *ws > 0.0)
            .and_then(|(ws, wd, _)| {
                let twa = crate::forecast::compute_twa(bearing, wd);
                if twa < params.min_twa_deg {
                    return None;
                }
                polars
                    .boat_speed(twa, ws)
                    .filter(|&raw| raw * params.polar_efficiency >= params.min_sail_speed_kn)
                    .map(|_| twa)
            });
        route_points.push(crate::forecast::RouteTrackPoint {
            lat,
            lon,
            time,
            speed_kn: Some(speed_kn),
            twa_deg,
            relative_wind_deg,
            heading_deg: Some(bearing),
        });
    }

    let overlay = crate::forecast::compute_route_overlay(&route_points, &fetches);
    Ok(Json(ApiResponse::ok(OptimalRouteResponse {
        route: overlay,
        frontiers: result.frontiers,
    })))
}

pub fn create_api_router(state: AppState) -> Router {
    let read_only = state.config.web.read_only;

    let mut router = Router::new()
        .route("/trips", get(get_trips))
        .route("/trip", get(get_trip))
        .route("/trip_by_uuid", get(get_trip_by_uuid))
        .route("/track", get(get_track))
        .route("/last_position", get(get_last_position))
        .route("/metrics", get(get_metrics))
        .route("/metrics/batch", get(get_metrics_batch))
        .route("/speed_distribution", get(get_speed_distribution))
        .route("/wind_statistics", get(get_wind_statistics))
        .route("/twa_distribution", get(get_twa_distribution))
        .route("/compass_deviation", get(get_compass_deviation))
        .route("/trip_legs", get(get_trip_legs))
        .route("/monthly_statistics", get(get_monthly_statistics))
        .route("/heatmap", get(get_heatmap))
        .route("/nav_analysis", get(get_nav_analysis))
        .route("/ais_targets", get(get_ais_targets))
        .route("/bus/devices", get(get_bus_devices))
        .route("/config/read_only", get(get_read_only))
        .route("/config/capabilities", get(get_capabilities))
        .route("/sync/status", get(get_sync_status))
        .route("/sync/manifest", post(post_sync_manifest))
        .route("/export_trip", get(export_trip))
        .route(
            "/sync/trip",
            post(post_sync_trip).layer(DefaultBodyLimit::max(MAX_IMPORT_TRIP_UPLOAD_BYTES)),
        );

    if !read_only {
        router = router
            .route("/trip_description", post(update_trip_description))
            .route("/trip_no_sync", post(set_trip_no_sync))
            .route("/delete_trip", delete(delete_trip))
            .route("/trim_trip", post(trim_trip))
            .route("/bump_trip_version", post(bump_trip_version))
            .route("/correct_engine_status", post(correct_engine_status))
            .route("/fix_mooring_status", post(fix_mooring_status))
            .route("/invalidate_trip_legs", post(invalidate_trip_legs))
            .route("/nav_window", put(set_nav_window))
//            .route("/export_trip", get(export_trip))
            .route(
                "/import_trip",
                post(import_trip).layer(DefaultBodyLimit::max(MAX_IMPORT_TRIP_UPLOAD_BYTES)),
            )
            .route("/list_exports", get(list_exports))
            .route("/tracking/status", get(get_tracking_status))
            .route("/tracking/status", post(set_tracking_status))
            .route("/metrics/status", get(get_metrics_status))
            .route("/metrics/status", post(set_metrics_status))
            .route("/auto_on/status", get(get_auto_on_status))
            .route("/auto_on/status", post(set_auto_on_status))
            .route("/signalk/status", get(get_signalk_status))
            .route("/signalk/status", post(set_signalk_status))
            .route("/udp_broadcast/status", get(get_udp_broadcast_status))
            .route("/udp_broadcast/status", post(set_udp_broadcast_status))
            .route("/backup", get(list_backups))
            .route("/backup", post(post_backup))
            .route("/backup", delete(delete_backup))
            .route("/backup/download", get(download_backup))
            .route("/system/shutdown", post(system_shutdown))
            .route("/sync/push", post(post_sync_push))
            .route("/forecast/areas", get(get_forecast_areas))
            .route("/forecast/status", get(get_forecast_status))
            .route("/forecast/grid-points", get(get_forecast_grid_points))
            .route("/forecast/route", get(get_forecast_route))
            .route("/forecast/optimal-route", get(get_optimal_route))
            .route("/forecast/areas", post(create_forecast_area))
            .route("/forecast/areas", delete(delete_forecast_area))
            .route("/forecast/refresh", post(refresh_forecast));
    }

    router
        .layer(
            TraceLayer::new_for_http()
                .on_request(|request: &axum::http::Request<_>, _span: &Span| {
                    info!(method = %request.method(), uri = %request.uri(), "API call");
                })
                .on_response(
                    |response: &axum::http::Response<_>, latency: Duration, _span: &Span| {
                        let bytes = response
                            .headers()
                            .get(axum::http::header::CONTENT_LENGTH)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0);
                        info!(
                            status = %response.status(),
                            latency_ms = latency.as_millis(),
                            bytes,
                            "API response"
                        );
                    },
                ),
        )
        // Registered after the trace layer on purpose: the dashboard polls this every 10 s and
        // it answers 503 while an alarm is active, which the layer would log as an ERROR.
        .route("/health", get(get_health))
        .with_state(state)
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use serde_json::json;
    use tower::ServiceExt;

    // Helper function to create a test database connection
    fn create_test_db() -> VesselDatabase {
        // Read database URL from environment or use default
        let db_url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "mysql://nmea:nmea@localhost:3306/nmea_router".to_string());

        VesselDatabase::new(&db_url, 2, 10).expect("Failed to connect to test database")
    }

    // Helper function to create a test app with an isolated AIS cache
    fn create_test_app() -> Router {
        create_test_app_with_cache(crate::ais_target_cache::new_ais_cache())
    }

    /// A fresh bus registry that is not listening on the bus yet, so every warning is withheld.
    fn fresh_bus_registry() -> SharedBusRegistry {
        crate::bus_explorer::new_shared_registry(
            std::time::Instant::now(),
            &crate::config::NodeConfig::default(),
        )
    }

    fn create_test_app_with_cache(ais_cache: Arc<std::sync::Mutex<AisTargetCache>>) -> Router {
        create_test_app_with(ais_cache, fresh_bus_registry())
    }

    fn create_test_app_with(
        ais_cache: Arc<std::sync::Mutex<AisTargetCache>>,
        bus_registry: SharedBusRegistry,
    ) -> Router {
        let db = create_test_db();
        let config = crate::config::Config::new_default_instance();
        let signalk_broadcast = Arc::new(SignalKBroadcastChannels::new());
        let state = AppState {
            db: Arc::new(RwLock::new(db)),
            config: Arc::new(config),
            signalk_broadcast,
            backup_in_progress: Arc::new(AtomicBool::new(false)),
            jwt_secret: Arc::new(JwtSecret::generate()),
            ais_cache,
            bus_registry,
            poller_status: Arc::new(std::sync::Mutex::new(
                crate::forecast_poller::ForecastPollerStatus::default(),
            )),
            polars: None,
            land_mask: None,
            udp_broadcast_available: true,
            health: crate::health::HealthHandle::new(crate::config::HealthConfig::default(), true, std::time::Instant::now()),
        };
        create_api_router(state)
    }

    #[tokio::test]
    async fn test_get_trips_default() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/trips")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_array());
        assert!(json["error"].is_null());
    }

    #[tokio::test]
    async fn test_get_trips_with_year() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/trips?year=2026")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_array());
    }

    #[tokio::test]
    async fn test_get_trips_with_last_months() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/trips?last_months=6")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_array());
    }

    #[tokio::test]
    async fn test_get_trip_valid_id() {
        let app = create_test_app();

        // First get a valid trip ID
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/trips?last_months=12")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        if let Some(trips) = json["data"].as_array() {
            if !trips.is_empty() {
                let trip_id = trips[0]["id"].as_u64().unwrap();

                // Now test getting that specific trip
                let response = app
                    .oneshot(
                        Request::builder()
                            .uri(format!("/trip?id={}", trip_id))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();

                assert_eq!(response.status(), StatusCode::OK);

                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

                assert_eq!(json["status"], "ok");
                assert!(json["data"].is_object());
                assert_eq!(json["data"]["id"], trip_id);
            }
        }
    }

    #[tokio::test]
    async fn test_get_trip_invalid_id() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/trip?id=999999")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "error");
        assert!(json["error"].as_str().unwrap().contains("not found"));
    }

    #[tokio::test]
    async fn test_get_track_with_trip_id() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/track?trip_id=132")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_array());
    }

    #[tokio::test]
    async fn test_get_track_with_time_range() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/track?start=2026-02-02%2006:00:00&end=2026-02-02%2008:00:00")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_array());
    }

    #[tokio::test]
    async fn test_get_track_missing_params() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/track")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "error");
        assert!(json["error"].as_str().unwrap().contains("required"));
    }

    #[tokio::test]
    async fn test_get_metrics_with_trip_id() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/metrics?metric=windSpeed&trip_id=132")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        // Metrics endpoint can return either ok with data or error if no metrics table/data exists
        assert!(json["status"] == "ok" || json["status"] == "error");
        if json["status"] == "ok" {
            assert!(json["data"].is_array());
        }
    }

    #[tokio::test]
    async fn test_get_speed_distribution_with_trip_id() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/speed_distribution?id=132")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_object());
        assert!(json["data"]["labels"].is_array());
        assert!(json["data"]["sailing"].is_array());
        assert!(json["data"]["motoring"].is_array());
    }

    #[tokio::test]
    async fn test_get_speed_distribution_with_time_range() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri(
                        "/speed_distribution?start=2026-02-02%2006:00:00&end=2026-02-02%2008:00:00",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_object());
        assert!(json["data"]["labels"].is_array());
    }

    #[tokio::test]
    async fn test_get_speed_distribution_missing_params() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/speed_distribution")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "error");
        assert!(json["error"].as_str().unwrap().contains("required"));
    }

    #[tokio::test]
    async fn test_get_wind_statistics_with_trip_id() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/wind_statistics?id=132")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_object());
        assert!(json["data"]["directions"].is_array());
        assert!(json["data"]["wind_distances"].is_array());
        assert!(json["data"]["max_wind_speeds"].is_array());
    }

    #[tokio::test]
    async fn test_get_wind_statistics_with_time_range() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/wind_statistics?start=2026-02-02%2009:00:00&end=2026-02-02%2012:00:00")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_object());
    }

    #[tokio::test]
    async fn test_get_wind_statistics_missing_params() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/wind_statistics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "error");
        assert!(json["error"].as_str().unwrap().contains("required"));
    }

    #[tokio::test]
    async fn test_get_twa_distribution_with_trip_id() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/twa_distribution?id=132")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_object());
        assert!(json["data"]["angles"].is_array());
        assert!(json["data"]["distance"].is_array());
    }

    #[tokio::test]
    async fn test_get_twa_distribution_with_time_range() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/twa_distribution?start=2026-02-02%2009:00:00&end=2026-02-02%2012:00:00")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_object());
    }

    #[tokio::test]
    async fn test_get_twa_distribution_missing_params() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/twa_distribution")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "error");
        assert!(json["error"].as_str().unwrap().contains("required"));
    }

    #[tokio::test]
    async fn test_get_trip_legs() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/trip_legs?id=132")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_object());
        assert!(json["data"]["legs"].is_array());

        // Verify leg structure if legs exist
        if let Some(legs) = json["data"]["legs"].as_array() {
            if !legs.is_empty() {
                let leg = &legs[0];
                assert!(leg["leg_number"].is_number());
                assert!(leg["start_timestamp"].is_string());
                assert!(leg["end_timestamp"].is_string());
                assert!(leg["total_distance_nm"].is_number());
                assert!(leg["sailing_distance_nm"].is_number());
                assert!(leg["motoring_distance_nm"].is_number());
                assert!(leg["sailing_time_ms"].is_number());
                assert!(leg["motoring_time_ms"].is_number());
                assert!(leg["sailing_time_formatted"].is_string());
                assert!(leg["motoring_time_formatted"].is_string());

                // Verify UTC ISO format timestamp
                let timestamp = leg["start_timestamp"].as_str().unwrap();
                assert!(timestamp.ends_with('Z'));
                assert!(timestamp.contains('T'));
            }
        }
    }

    #[tokio::test]
    async fn test_update_trip_description() {
        let app = create_test_app();

        let payload = json!({
            "id": 132,
            "description": "Test trip description"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/trip_description")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
    }

    #[tokio::test]
    async fn test_api_error_handling() {
        let app = create_test_app();

        // Test with malformed query parameter
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/trip?id=invalid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // Should return 400 Bad Request for invalid parameter type
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_metrics_with_time_range() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/metrics?metric=temperature&start=2026-02-02%2006:00:00&end=2026-02-02%2008:00:00")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        // Metrics endpoint can return either ok with data or error if no metrics table/data exists
        assert!(json["status"] == "ok" || json["status"] == "error");
        if json["status"] == "ok" {
            assert!(json["data"].is_array());
        }
    }

    #[tokio::test]
    async fn test_concurrent_requests() {
        let app = create_test_app();

        // Create multiple concurrent requests
        let mut handles = vec![];

        for _ in 0..5 {
            let app_clone = app.clone();
            let handle = tokio::spawn(async move {
                app_clone
                    .oneshot(
                        Request::builder()
                            .uri("/trips?last_months=12")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            });
            handles.push(handle);
        }

        // Wait for all requests to complete
        for handle in handles {
            let response = handle.await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn test_get_heatmap() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/heatmap?date=2026-02-07")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_object());

        // Verify heatmap data structure
        let data = &json["data"];
        assert!(data["total_distance"].is_number());
        assert!(data["max_distance"].is_number());
        assert!(data["min_distance"].is_number());
        assert!(data["days"].is_array());

        // Verify day structure if days exist
        if let Some(days) = data["days"].as_array() {
            if !days.is_empty() {
                let day = &days[0];
                assert!(day["date"].is_string());
                assert!(day["distance_nm"].is_number());
            }
        }
    }

    #[tokio::test]
    async fn test_get_health_ok_inside_startup_grace() {
        // A freshly created health monitor is inside its startup grace: no alarms, HTTP 200.
        for app in [create_test_app(), create_test_app_read_only()] {
            let response = app
                .oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["status"], "ok");
            assert_eq!(json["alarms"].as_array().unwrap().len(), 0);
            assert!(json["loop"].is_object());
        }
    }

    async fn get_json(app: Router, uri: &str) -> (StatusCode, serde_json::Value) {
        let response = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn test_get_bus_devices_empty() {
        // Served in both modes: the endpoint is read-only.
        for app in [create_test_app(), create_test_app_read_only()] {
            let (status, json) = get_json(app, "/bus/devices").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(json["status"], "ok");
            assert!(json["data"]["devices"].as_array().unwrap().is_empty());
            // Not listening on the bus yet: the registry raises no warnings.
            assert!(json["data"]["warnings"].as_array().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn test_get_bus_devices_lists_device() {
        let registry = fresh_bus_registry();
        registry
            .lock()
            .unwrap()
            .observe_message(5, 129025, true, std::time::Instant::now());
        let app = create_test_app_with(crate::ais_target_cache::new_ais_cache(), registry);
        let (status, json) = get_json(app, "/bus/devices").await;
        assert_eq!(status, StatusCode::OK);
        let devices = json["data"]["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0]["source"], 5);
        assert_eq!(devices[0]["status"], "not_used");
        assert_eq!(devices[0]["pgns"][0]["blocked"], false);
    }

    #[tokio::test]
    async fn test_get_tracking_status() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/tracking/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_object());
        assert!(json["data"]["enabled"].is_boolean());
        assert!(json["error"].is_null());
    }

    #[tokio::test]
    async fn test_set_tracking_status() {
        let app = create_test_app();

        let payload = json!({
            "enabled": false
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tracking/status")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_object());
        assert!(json["data"]["enabled"].is_boolean());
    }

    #[tokio::test]
    async fn test_set_auto_on_status() {
        let app = create_test_app();

        let payload = json!({ "enabled": true });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/auto_on/status")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert_eq!(json["data"]["enabled"], true);
    }

    #[tokio::test]
    async fn test_get_metrics_status() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/metrics/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_object());
        assert!(json["data"]["enabled"].is_boolean());
        assert!(json["error"].is_null());
    }

    #[tokio::test]
    async fn test_set_metrics_status() {
        let app = create_test_app();

        let payload = json!({
            "enabled": false
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/metrics/status")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_object());
        assert!(json["data"]["enabled"].is_boolean());
    }

    #[tokio::test]
    async fn test_get_trip_by_uuid() {
        let app = create_test_app();

        // Get a list of trips and pick the first one that has a uuid
        let list_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/trips?last_months=12")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let list_body = axum::body::to_bytes(list_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let list_json: serde_json::Value = serde_json::from_slice(&list_body).unwrap();

        if let Some(trips) = list_json["data"].as_array() {
            if let Some(trip) = trips.iter().find(|t| !t["uuid"].is_null()) {
                let uuid = trip["uuid"].as_str().unwrap().to_string();
                let trip_id = trip["id"].as_u64().unwrap();

                let response = app
                    .oneshot(
                        Request::builder()
                            .uri(format!("/trip_by_uuid?uuid={}", uuid))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();

                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

                assert_eq!(json["status"], "ok");
                assert!(json["data"].is_object());
                assert_eq!(
                    json["data"]["id"], trip_id,
                    "UUID lookup must return the correct trip"
                );
                assert_eq!(
                    json["data"]["uuid"], uuid,
                    "Returned uuid must match queried uuid"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_get_trip_by_uuid_not_found() {
        let app = create_test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/trip_by_uuid?uuid=00000000-0000-0000-0000-000000000000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "error");
        assert!(
            json["error"].as_str().unwrap().contains("not found"),
            "Error message should indicate trip not found"
        );
    }

    // ---- AIS target cache endpoint tests ----
    // These do not require a database — get_ais_targets reads only the in-memory cache.
    // Each test builds its own isolated cache via create_test_app_with_cache so tests
    // cannot interfere with one another regardless of execution order.

    #[tokio::test]
    async fn test_get_ais_targets_empty_cache() {
        let app = create_test_app_with_cache(crate::ais_target_cache::new_ais_cache());

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/ais_targets")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert_eq!(json["data"].as_array().unwrap().len(), 0);
        assert!(json["error"].is_null());
    }

    #[tokio::test]
    async fn test_get_ais_targets_returns_cached_entry() {
        use nmea2k::{
            pgns::{AisClassAStaticData, N2kMessage},
            Identifier, MessageHandler, N2kFrame,
        };
        use nmea2k::ExtendedId;

        const TEST_MMSI: u32 = 999000001;
        let cache = crate::ais_target_cache::new_ais_cache();
        {
            let mut c = cache.lock().unwrap();
            let frame = N2kFrame {
                identifier: Identifier::from_can_id(ExtendedId::new(0).unwrap()),
                message: N2kMessage::AisClassAStaticData(AisClassAStaticData {
                    pgn: 129794,
                    message_id: 5,
                    repeat_indicator: 0,
                    mmsi: TEST_MMSI,
                    imo_number: 0,
                    callsign: "TESTCS".to_string(),
                    name: "TEST VESSEL".to_string(),
                    type_of_ship: 70,
                    length_raw: 0,
                    beam_raw: 0,
                    position_ref_starboard: 0,
                    position_ref_bow: 0,
                    eta_date: 0,
                    eta_time: 0,
                    draft_raw: 0,
                    destination: String::new(),
                    ais_version: 0,
                    gnss_type: 0,
                    dte: false,
                    eta_date_time: None,
                    class: "A".to_string(),
                }),
                is_fast_packet: false,
                data: vec![],
            };
            c.handle_message(&frame, std::time::Instant::now());
        }

        let app = create_test_app_with_cache(cache);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/ais_targets")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        let targets = json["data"].as_array().unwrap();

        let entry = targets.iter().find(|t| t["mmsi"] == TEST_MMSI);
        assert!(
            entry.is_some(),
            "TEST_MMSI {TEST_MMSI} should be in the response"
        );
        let entry = entry.unwrap();
        assert_eq!(entry["name"], "TEST VESSEL");
        assert_eq!(entry["callsign"], "TESTCS");
        assert_eq!(entry["ship_type"], 70);
        assert_eq!(entry["ais_class"], "A");
        assert!(entry["last_seen"].is_number());
    }

    // ---- Seeded integration tests (require test_config.json + live test DB) ----
    //
    // Run with: cargo test web::api::tests -- --test-threads=1 --include-ignored

    fn create_clean_test_app() -> (Router, Arc<RwLock<crate::db::types::VesselDatabase>>) {
        use crate::db::test_helpers::setup_db;
        let db = Arc::new(RwLock::new(setup_db()));
        let config = Arc::new(crate::config::Config::load_for_context(None).unwrap());
        let signalk_broadcast = Arc::new(SignalKBroadcastChannels::new());
        let state = AppState {
            bus_registry: fresh_bus_registry(),
            db: db.clone(),
            config,
            signalk_broadcast,
            backup_in_progress: Arc::new(AtomicBool::new(false)),
            jwt_secret: Arc::new(JwtSecret::generate()),
            ais_cache: crate::ais_target_cache::new_ais_cache(),
            poller_status: Arc::new(std::sync::Mutex::new(
                crate::forecast_poller::ForecastPollerStatus::default(),
            )),
            polars: None,
            land_mask: None,
            udp_broadcast_available: true,
            health: crate::health::HealthHandle::new(crate::config::HealthConfig::default(), true, std::time::Instant::now()),
        };
        (create_api_router(state), db)
    }

    fn create_test_app_with_polars(
        polars: Option<std::sync::Arc<crate::polars::PolarTable>>,
    ) -> (Router, Arc<RwLock<crate::db::types::VesselDatabase>>) {
        use crate::db::test_helpers::setup_db;
        let db = Arc::new(RwLock::new(setup_db()));
        let config = Arc::new(crate::config::Config::load_for_context(None).unwrap());
        let signalk_broadcast = Arc::new(SignalKBroadcastChannels::new());
        let state = AppState {
            db: db.clone(),
            config,
            signalk_broadcast,
            backup_in_progress: Arc::new(AtomicBool::new(false)),
            jwt_secret: Arc::new(JwtSecret::generate()),
            ais_cache: crate::ais_target_cache::new_ais_cache(),
            poller_status: Arc::new(std::sync::Mutex::new(
                crate::forecast_poller::ForecastPollerStatus::default(),
            )),
            polars,
            bus_registry: fresh_bus_registry(),
            land_mask: None,
            udp_broadcast_available: true,
            health: crate::health::HealthHandle::new(crate::config::HealthConfig::default(), true, std::time::Instant::now()),
        };
        (create_api_router(state), db)
    }

    async fn call_api(
        app: Router,
        req: axum::http::Request<Body>,
    ) -> (StatusCode, serde_json::Value) {
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_trips_seeded() {
        use crate::db::test_helpers::add_test_trip;
        use std::ops::Add;
        use std::time::{Duration, SystemTime};
        let (app, db) = create_clean_test_app();
        let now = SystemTime::now();
        {
            let db = db.read().unwrap();
            add_test_trip(
                &db,
                "Trip A".to_string(),
                now,
                now.add(Duration::from_secs(3600)),
                10.0,
                2.0,
                3600000,
                600000,
                0,
            )
            .unwrap();
            add_test_trip(
                &db,
                "Trip B".to_string(),
                now.add(Duration::from_secs(7200)),
                now.add(Duration::from_secs(10800)),
                5.0,
                0.0,
                1800000,
                0,
                0,
            )
            .unwrap();
        }
        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .uri("/trips")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        assert_eq!(json["data"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_trip_by_id_seeded() {
        use crate::db::test_helpers::add_test_trip;
        use std::ops::Add;
        use std::time::{Duration, SystemTime};
        let (app, db) = create_clean_test_app();
        let now = SystemTime::now();
        let trip_id = {
            let db = db.read().unwrap();
            add_test_trip(
                &db,
                "Seeded Trip".to_string(),
                now,
                now.add(Duration::from_secs(7200)),
                12.5,
                3.0,
                7200000,
                1800000,
                0,
            )
            .unwrap()
        };
        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .uri(format!("/trip?id={}", trip_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        assert_eq!(json["data"]["id"].as_u64().unwrap(), trip_id as u64);
        assert_eq!(json["data"]["description"].as_str().unwrap(), "Seeded Trip");
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_trip_neighbours_seeded() {
        use crate::db::test_helpers::add_test_trip;
        use std::time::{Duration, SystemTime};
        let (app, db) = create_clean_test_app();
        let base = SystemTime::now();
        let ids: Vec<u32> = {
            let db = db.read().unwrap();
            // Inserted out of chronological order so ids don't match time order
            [2u64, 0, 1]
                .iter()
                .map(|day| {
                    let start = base + Duration::from_secs(day * 86400);
                    add_test_trip(
                        &db,
                        format!("Trip day {}", day),
                        start,
                        start + Duration::from_secs(3600),
                        5.0,
                        1.0,
                        3600000,
                        0,
                        0,
                    )
                    .unwrap()
                })
                .collect()
        };
        // chronological order: ids[1] (day 0), ids[2] (day 1), ids[0] (day 2)
        let expected = [
            (ids[1], None, Some(ids[2])),
            (ids[2], Some(ids[1]), Some(ids[0])),
            (ids[0], Some(ids[2]), None),
        ];
        for (id, prev, next) in expected {
            let (status, json) = call_api(
                app.clone(),
                axum::http::Request::builder()
                    .uri(format!("/trip?id={}", id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(json["data"]["prev_trip_id"].as_u64().map(|v| v as u32), prev);
            assert_eq!(json["data"]["next_trip_id"].as_u64().map(|v| v as u32), next);
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_delete_trip_seeded() {
        use crate::db::test_helpers::add_test_trip;
        use std::ops::Add;
        use std::time::{Duration, SystemTime};
        let (app, db) = create_clean_test_app();
        let now = SystemTime::now();
        let trip_id = {
            let db = db.read().unwrap();
            add_test_trip(
                &db,
                "To Delete".to_string(),
                now,
                now.add(Duration::from_secs(3600)),
                1.0,
                0.0,
                3600000,
                0,
                0,
            )
            .unwrap()
        };
        let (status, json) = call_api(
            app.clone(),
            axum::http::Request::builder()
                .method("DELETE")
                .uri(format!("/delete_trip?id={}", trip_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        let (_, json2) = call_api(
            app,
            axum::http::Request::builder()
                .uri(format!("/trip?id={}", trip_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(json2["status"], "error");
    }

    #[tokio::test]
    #[ignore]
    async fn test_update_trip_description_seeded() {
        use crate::db::test_helpers::add_test_trip;
        use std::ops::Add;
        use std::time::{Duration, SystemTime};
        let (app, db) = create_clean_test_app();
        let now = SystemTime::now();
        let trip_id = {
            let db = db.read().unwrap();
            add_test_trip(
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
            .unwrap()
        };
        let body = json!({"id": trip_id, "description": "Updated Description"}).to_string();
        let (status, json) = call_api(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri("/trip_description")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        let (_, json2) = call_api(
            app,
            axum::http::Request::builder()
                .uri(format!("/trip?id={}", trip_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            json2["data"]["description"].as_str().unwrap(),
            "Updated Description"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_correct_engine_status_seeded() {
        use crate::db::test_helpers::{add_test_trip, add_test_vessel_status};
        use crate::utilities::EngineStatus;
        use std::ops::Add;
        use std::time::{Duration, SystemTime};

        let (app, db) = create_clean_test_app();
        let now = SystemTime::now();
        let (trip_id, mid_ts, trip_end) = {
            let db = db.read().unwrap();
            let trip_end = now.add(Duration::from_secs(1800));
            let trip_id = add_test_trip(
                &db,
                "API Engine Fix Test".to_string(),
                now,
                trip_end,
                0.0,
                0.0,
                0,
                0,
                0,
            )
            .unwrap();
            add_test_vessel_status(
                &db, now, 43.0, 11.0, 5.0, 6.0, None, None, false, EngineStatus::Off, 1.0,
                900_000, None, None,
            )
            .unwrap();
            let mid = now.add(Duration::from_secs(900));
            add_test_vessel_status(
                &db, mid, 43.1, 11.0, 5.0, 6.0, None, None, false, EngineStatus::Off, 1.0,
                900_000, None, None,
            )
            .unwrap();
            (trip_id, mid, trip_end)
        };

        let mid_dt = chrono::DateTime::<chrono::Utc>::from(mid_ts);
        let end_dt = chrono::DateTime::<chrono::Utc>::from(trip_end);
        let body = json!({
            "trip_id": trip_id,
            "start_timestamp": mid_dt.to_rfc3339(),
            "end_timestamp": end_dt.to_rfc3339(),
            "engine_on": true
        })
        .to_string();

        let (status, json) = call_api(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri("/correct_engine_status")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");

        let (_, trip_json) = call_api(
            app,
            axum::http::Request::builder()
                .uri(format!("/trip?id={}", trip_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert!(
            (trip_json["data"]["motoring_distance_nm"].as_f64().unwrap() - 1.0).abs() < 0.01
        );
        assert!(
            (trip_json["data"]["sailing_distance_nm"].as_f64().unwrap() - 1.0).abs() < 0.01
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_track_seeded() {
        use crate::db::test_helpers::{add_test_trip, add_test_vessel_status};
        use crate::utilities::EngineStatus;
        use std::ops::Add;
        use std::time::{Duration, SystemTime};
        let (app, db) = create_clean_test_app();
        let now = SystemTime::now();
        let trip_id = {
            let db = db.read().unwrap();
            let tid = add_test_trip(
                &db,
                "Track Test".to_string(),
                now,
                now.add(Duration::from_secs(3600)),
                5.0,
                0.0,
                3600000,
                0,
                0,
            )
            .unwrap();
            for i in 0..5u64 {
                add_test_vessel_status(
                    &db,
                    now.add(Duration::from_secs(i * 600)),
                    51.5 + (i as f64) * 0.01,
                    -0.1,
                    6.0,
                    7.0,
                    None,
                    None,
                    false,
                    EngineStatus::Off,
                    1.0,
                    600000,
                    Some(90.0),
                    None,
                )
                .unwrap();
            }
            tid
        };
        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .uri(format!("/track?trip_id={}", trip_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        assert_eq!(json["data"].as_array().unwrap().len(), 5);
        let lat = json["data"][0]["latitude"].as_f64().unwrap();
        assert!((lat - 51.5).abs() < 0.05, "Expected lat ~51.5, got {}", lat);
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_last_position() {
        use crate::db::test_helpers::add_test_vessel_status;
        use crate::utilities::EngineStatus;
        use std::time::{Duration, SystemTime};
        let (app, db) = create_clean_test_app();
        let request = || {
            axum::http::Request::builder()
                .uri("/last_position")
                .body(Body::empty())
                .unwrap()
        };

        let (status, json) = call_api(app.clone(), request()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_null());

        // Insert the newest row first: the result must follow the timestamp, not the id.
        let now = SystemTime::now();
        for (age_s, lat, heading) in [(0, 43.5, Some(123.0)), (600, 43.0, None)] {
            add_test_vessel_status(
                &db.read().unwrap(),
                now - Duration::from_secs(age_s),
                lat,
                10.3,
                0.0,
                0.0,
                None,
                None,
                true,
                EngineStatus::Off,
                0.0,
                600000,
                None,
                heading,
            )
            .unwrap();
        }

        let (status, json) = call_api(app, request()).await;
        assert_eq!(status, StatusCode::OK);
        assert!((json["data"]["latitude"].as_f64().unwrap() - 43.5).abs() < 1e-6);
        assert!((json["data"]["longitude"].as_f64().unwrap() - 10.3).abs() < 1e-6);
        assert_eq!(json["data"]["moored"], true);
        assert_eq!(json["data"]["average_heading_deg"], 123.0);
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_track_polar_fields_populated() {
        use crate::db::test_helpers::{add_test_trip, add_test_vessel_status};
        use crate::utilities::EngineStatus;
        use std::ops::Add;
        use std::time::{Duration, SystemTime};

        // Build app state with the real polar fixture
        let polars = crate::polars::PolarTable::from_csv("tests/fixtures/dufour40.csv")
            .ok()
            .map(std::sync::Arc::new);
        let (app, db) = create_test_app_with_polars(polars);

        let now = SystemTime::now();
        let trip_id = {
            let db = db.read().unwrap();
            let tid = add_test_trip(
                &db,
                "Polar Test".to_string(),
                now,
                now.add(Duration::from_secs(3600)),
                5.0,
                0.0,
                3600000,
                0,
                0,
            )
            .unwrap();
            // TWA=90°, TWS=10 kn, actual=6.0 kn → polar at TWA=90,TWS=10 is 7.44 kn → ratio ≈ 80.6%
            add_test_vessel_status(
                &db,
                now.add(Duration::from_secs(60)),
                51.5,
                -0.1,
                6.0,        // average_speed_kn
                7.0,        // max_speed_kn
                Some(10.0), // average_wind_speed_kn (TWS)
                Some(90.0), // average_wind_angle_deg (TWA 0-360)
                false,
                EngineStatus::Off,
                1.0,
                600000,
                None,
                None,
            )
            .unwrap();
            tid
        };

        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .uri(format!("/track?trip_id={}", trip_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        let pt = &json["data"][0];
        let polar_spd = pt["polar_speed_kn"]
            .as_f64()
            .expect("polar_speed_kn should be set");
        let ratio = pt["polar_ratio"]
            .as_f64()
            .expect("polar_ratio should be set");
        assert!(
            (polar_spd - 7.44).abs() < 0.1,
            "expected polar ~7.44, got {polar_spd}"
        );
        assert!(
            (ratio - 80.6).abs() < 1.0,
            "expected ratio ~80.6%, got {ratio}"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_track_polar_fields_null_when_no_polars() {
        use crate::db::test_helpers::{add_test_trip, add_test_vessel_status};
        use crate::utilities::EngineStatus;
        use std::ops::Add;
        use std::time::{Duration, SystemTime};

        let (app, db) = create_clean_test_app(); // polars: None
        let now = SystemTime::now();
        let trip_id = {
            let db = db.read().unwrap();
            let tid = add_test_trip(
                &db,
                "No Polar".to_string(),
                now,
                now.add(Duration::from_secs(3600)),
                5.0,
                0.0,
                3600000,
                0,
                0,
            )
            .unwrap();
            add_test_vessel_status(
                &db,
                now.add(Duration::from_secs(60)),
                51.5,
                -0.1,
                6.0,
                7.0,
                Some(10.0),
                Some(90.0),
                false,
                EngineStatus::Off,
                1.0,
                600000,
                None,
                None,
            )
            .unwrap();
            tid
        };
        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .uri(format!("/track?trip_id={}", trip_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            json["data"][0]["polar_speed_kn"].is_null(),
            "should be null with no polar table"
        );
        assert!(
            json["data"][0]["polar_ratio"].is_null(),
            "should be null with no polar table"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_track_polar_fields_null_when_no_wind_data() {
        use crate::db::test_helpers::{add_test_trip, add_test_vessel_status};
        use crate::utilities::EngineStatus;
        use std::ops::Add;
        use std::time::{Duration, SystemTime};

        let polars = crate::polars::PolarTable::from_csv("tests/fixtures/dufour40.csv")
            .ok()
            .map(std::sync::Arc::new);
        let (app, db) = create_test_app_with_polars(polars);
        let now = SystemTime::now();
        let trip_id = {
            let db = db.read().unwrap();
            let tid = add_test_trip(
                &db,
                "No Wind".to_string(),
                now,
                now.add(Duration::from_secs(3600)),
                5.0,
                0.0,
                3600000,
                0,
                0,
            )
            .unwrap();
            // No wind data (None for TWA and TWS)
            add_test_vessel_status(
                &db,
                now.add(Duration::from_secs(60)),
                51.5,
                -0.1,
                6.0,
                7.0,
                None,
                None,
                false,
                EngineStatus::Off,
                1.0,
                600000,
                None,
                None,
            )
            .unwrap();
            tid
        };
        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .uri(format!("/track?trip_id={}", trip_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(json["data"][0]["polar_speed_kn"].is_null());
        assert!(json["data"][0]["polar_ratio"].is_null());
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_track_bad_datetime() {
        let (app, _) = create_clean_test_app();
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/track?start=not-a-date")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_metrics_seeded() {
        use crate::db::test_helpers::{add_test_env, add_test_trip};
        use std::ops::Add;
        use std::time::{Duration, SystemTime};
        let (app, db) = create_clean_test_app();
        let now = SystemTime::now();
        let trip_id = {
            let db = db.read().unwrap();
            let tid = add_test_trip(
                &db,
                "Metrics Trip".to_string(),
                now,
                now.add(Duration::from_secs(3600)),
                1.0,
                0.0,
                3600000,
                0,
                0,
            )
            .unwrap();
            for i in 0..3u64 {
                add_test_env(
                    &db,
                    now.add(Duration::from_secs(i * 300)),
                    2,
                    Some(20.0 + i as f64),
                    Some(22.0),
                    Some(18.0),
                    "C",
                )
                .unwrap();
            }
            tid
        };
        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .uri(format!("/metrics?metric=2&trip_id={}", trip_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        assert!(!json["data"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_metrics_batch_invalid_param() {
        let (app, _) = create_clean_test_app();
        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .uri("/metrics/batch?metrics=not-ids")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "error");
        assert!(json["error"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("invalid"));
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_signalk_status_defaults_true() {
        // All system_status keys (including signalk_enabled) default to true when absent from cache/DB
        let (app, _) = create_clean_test_app();
        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .uri("/signalk/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["data"]["enabled"], true);
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_tracking_status_defaults_true() {
        let (app, _) = create_clean_test_app();
        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .uri("/tracking/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["data"]["enabled"], true);
    }

    #[tokio::test]
    #[ignore]
    async fn test_set_and_get_tracking_status_seeded() {
        let (app, _) = create_clean_test_app();
        let body = json!({"enabled": false}).to_string();
        let (status, json) = call_api(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri("/tracking/status")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["data"]["enabled"], false);
        let (_, json2) = call_api(
            app,
            axum::http::Request::builder()
                .uri("/tracking/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(json2["data"]["enabled"], false);
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_exports_returns_array() {
        let (app, _) = create_clean_test_app();
        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .uri("/list_exports")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        assert!(json["data"].is_array());
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_monthly_statistics_empty_db() {
        let (app, _) = create_clean_test_app();
        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .uri("/monthly_statistics")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        assert!(json["data"]["months"].is_array());
    }

    #[tokio::test]
    #[ignore]
    async fn test_delete_backup_path_traversal() {
        let (app, _) = create_clean_test_app();
        let (status, json) = call_api(
            app,
            axum::http::Request::builder()
                .method("DELETE")
                .uri("/backup?file=../../../etc/passwd")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "error");
        assert_eq!(json["error"].as_str().unwrap(), "Invalid filename");
    }

    #[tokio::test]
    #[ignore]
    async fn test_download_backup_not_found() {
        let (app, _) = create_clean_test_app();
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/backup/download?file=nonexistent_test_file.gz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    #[ignore]
    async fn test_download_backup_path_traversal() {
        let (app, _) = create_clean_test_app();
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/backup/download?file=../config.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    // ---- Read-only mode tests ----
    //
    // Verify that read_only: true exposes only safe read endpoints and blocks all write/admin routes.
    // Non-ignored tests use the live DB at DATABASE_URL (same as create_test_app).
    // Ignored tests use a clean test DB and seed data where needed.

    fn create_test_app_read_only() -> Router {
        let db = create_test_db();
        let mut config = crate::config::Config::new_default_instance();
        config.web.read_only = true;
        let signalk_broadcast = Arc::new(SignalKBroadcastChannels::new());
        let state = AppState {
            bus_registry: fresh_bus_registry(),
            db: Arc::new(RwLock::new(db)),
            config: Arc::new(config),
            signalk_broadcast,
            backup_in_progress: Arc::new(AtomicBool::new(false)),
            jwt_secret: Arc::new(JwtSecret::generate()),
            ais_cache: crate::ais_target_cache::new_ais_cache(),
            poller_status: Arc::new(std::sync::Mutex::new(
                crate::forecast_poller::ForecastPollerStatus::default(),
            )),
            polars: None,
            land_mask: None,
            udp_broadcast_available: true,
            health: crate::health::HealthHandle::new(crate::config::HealthConfig::default(), true, std::time::Instant::now()),
        };
        create_api_router(state)
    }

    fn trip_no_sync_request(id: u32, no_sync: bool) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/trip_no_sync")
            .header("content-type", "application/json")
            .body(Body::from(json!({"id": id, "no_sync": no_sync}).to_string()))
            .unwrap()
    }

    #[tokio::test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    async fn test_trip_no_sync_endpoint() {
        use crate::db::test_helpers::add_test_trip;
        let (app, db) = create_clean_test_app();
        let start = SystemTime::now();
        let end = start + std::time::Duration::from_secs(3600);
        let trip_id =
            add_test_trip(&db.read().unwrap(), "Trip".to_string(), start, end, 1.0, 0.0, 3_600_000, 0, 0)
                .unwrap();

        let (status, json) = call_api(app.clone(), trip_no_sync_request(trip_id, true)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        let get_trip = Request::builder()
            .uri(format!("/trip?id={trip_id}"))
            .body(Body::empty())
            .unwrap();
        let (_, json) = call_api(app.clone(), get_trip).await;
        assert_eq!(json["data"]["no_sync"], true);

        let (_, json) = call_api(app, trip_no_sync_request(999_999, true)).await;
        assert_eq!(json["status"], "error");
    }

    #[tokio::test]
    #[ignore] // Requires a live MariaDB test database (see CLAUDE.md / DB_ANALYST.md).
    async fn test_trip_no_sync_absent_when_read_only() {
        let (status, _) = call_api(create_test_app_read_only(), trip_no_sync_request(1, true)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    async fn get_status(app: Router, uri: &str) -> StatusCode {
        app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    async fn post_status(app: Router, uri: &str) -> StatusCode {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    async fn delete_status(app: Router, uri: &str) -> StatusCode {
        app.oneshot(
            Request::builder()
                .method("DELETE")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    #[tokio::test]
    async fn test_read_only_config_endpoint_returns_true() {
        let app = create_test_app_read_only();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/config/read_only")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["read_only"], true);
    }

    #[tokio::test]
    async fn test_non_read_only_config_endpoint_returns_false() {
        let app = create_test_app();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/config/read_only")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["read_only"], false);
    }

    // Read-only mode: read endpoints must remain reachable (may return DB errors, but NOT 404)
    #[tokio::test]
    async fn test_read_only_read_routes_are_accessible() {
        let read_routes = [
            "/trips",
            "/track?trip_id=1",
            "/metrics?metric=speed&trip_id=1",
            "/metrics/batch?metrics=speed&trip_id=1",
            "/heatmap",
            "/monthly_statistics",
            "/config/read_only",
        ];
        for uri in &read_routes {
            let app = create_test_app_read_only();
            let status = get_status(app, uri).await;
            assert_ne!(
                status,
                StatusCode::NOT_FOUND,
                "RO mode: read route {uri} must not return 404"
            );
        }
    }

    // Read-only mode: all write/admin routes must return 404 (not registered)
    #[tokio::test]
    async fn test_read_only_write_routes_are_blocked() {
        // POST routes that should not exist in RO mode
        let post_routes = [
            "/trip_description",
            "/trim_trip?id=1",
            "/bump_trip_version?id=1",
            "/import_trip",
            "/tracking/status",
            "/metrics/status",
            "/signalk/status",
            "/udp_broadcast/status",
            "/backup",
            "/system/shutdown",
        ];
        for uri in &post_routes {
            let app = create_test_app_read_only();
            let status = post_status(app, uri).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "RO mode: POST {uri} must return 404"
            );
        }

        // DELETE routes that should not exist in RO mode
        let delete_routes = ["/delete_trip?id=1", "/backup"];
        for uri in &delete_routes {
            let app = create_test_app_read_only();
            let status = delete_status(app, uri).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "RO mode: DELETE {uri} must return 404"
            );
        }

        // GET routes that should not exist in RO mode
        // (/export_trip is intentionally available in RO mode since f03c97a)
        let get_routes = [
            "/list_exports",
            "/tracking/status",
            "/metrics/status",
            "/signalk/status",
            "/udp_broadcast/status",
            "/backup",
            "/backup/download?file=x.gz",
        ];
        for uri in &get_routes {
            let app = create_test_app_read_only();
            let status = get_status(app, uri).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "RO mode: GET {uri} must return 404"
            );
        }
    }

    // Non-read-only mode: write/admin routes must be registered (may return errors, but not 404)
    #[tokio::test]
    async fn test_non_read_only_write_routes_are_registered() {
        let get_routes = [
            "/export_trip?id=1",
            "/list_exports",
            "/tracking/status",
            "/metrics/status",
            "/signalk/status",
            "/udp_broadcast/status",
            "/backup",
        ];
        for uri in &get_routes {
            let app = create_test_app();
            let status = get_status(app, uri).await;
            assert_ne!(
                status,
                StatusCode::NOT_FOUND,
                "Full mode: GET {uri} must not return 404"
            );
        }
    }
}
