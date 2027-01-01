use super::{LegacyMeteoRow, LegacyTrackRow, LegacyTrip};
use crate::error::AppError;
use chrono::{NaiveDate, NaiveDateTime};
use mysql::prelude::Queryable;
use mysql::{params, OptsBuilder, Pool, Value};

/// End (legacy local time) of the data to import; everything later is already
/// in the current database.
pub const LEGACY_CUTOVER_LOCAL: &str = "2020-01-03 07:43:03";

pub fn legacy_pool(host: &str, port: u16, user: &str, password: &str, database: &str) -> Result<Pool, AppError> {
    let opts = OptsBuilder::new()
        .ip_or_hostname(Some(host))
        .tcp_port(port)
        .user(Some(user))
        .pass(Some(password))
        .db_name(Some(database));
    Ok(Pool::new(opts)?)
}

fn to_datetime(value: Value) -> Result<NaiveDateTime, AppError> {
    match value {
        Value::Date(y, mo, d, h, mi, s, _) => NaiveDate::from_ymd_opt(y.into(), mo.into(), d.into())
            .and_then(|date| date.and_hms_opt(h.into(), mi.into(), s.into()))
            .ok_or_else(|| AppError::Parse(format!("Invalid legacy datetime {y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}"))),
        other => Err(AppError::Parse(format!("Expected a DATETIME, got {other:?}"))),
    }
}

/// MySQL returns DECIMAL columns as `Value::Bytes`.
fn decimal_to_f64(value: Value) -> Result<f64, AppError> {
    match value {
        Value::Bytes(b) => String::from_utf8(b)
            .map_err(|e| AppError::Parse(e.to_string()))?
            .parse()
            .map_err(|e: std::num::ParseFloatError| AppError::Parse(e.to_string())),
        other => Err(AppError::Parse(format!("Expected a DECIMAL, got {other:?}"))),
    }
}

fn sql_ts(ts: NaiveDateTime) -> String {
    ts.format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn fetch_legacy_trips(pool: &Pool) -> Result<Vec<LegacyTrip>, AppError> {
    let rows: Vec<(i64, Option<String>, Value, Value)> = pool.get_conn()?.exec(
        "SELECT id, description, fromTS, toTS FROM trip WHERE toTS <= :cutover ORDER BY fromTS",
        params! { "cutover" => LEGACY_CUTOVER_LOCAL },
    )?;
    rows.into_iter()
        .map(|(id, description, from_ts, to_ts)| {
            Ok(LegacyTrip { id, description, from_ts: to_datetime(from_ts)?, to_ts: to_datetime(to_ts)? })
        })
        .collect()
}

pub fn fetch_track_rows(pool: &Pool, trip: &LegacyTrip) -> Result<Vec<LegacyTrackRow>, AppError> {
    type Row = (Value, Value, Value, i32, Option<i64>, Option<Value>, f64, f64, u8);
    let rows: Vec<Row> = pool.get_conn()?.exec(
        "SELECT TS, lat, lon, anchor, dTime, dist, speed, maxSpeed, engine FROM track
         WHERE TS BETWEEN :from_ts AND :to_ts ORDER BY TS, id",
        params! { "from_ts" => sql_ts(trip.from_ts), "to_ts" => sql_ts(trip.to_ts) },
    )?;
    rows.into_iter()
        .map(|(ts, lat, lon, anchor, d_time, dist, speed, max_speed, engine)| {
            Ok(LegacyTrackRow {
                ts: to_datetime(ts)?,
                lat: decimal_to_f64(lat)?,
                lon: decimal_to_f64(lon)?,
                anchor,
                d_time,
                dist: dist.map(decimal_to_f64).transpose()?,
                speed,
                max_speed,
                engine,
            })
        })
        .collect()
}

pub fn fetch_meteo_rows(pool: &Pool, trip: &LegacyTrip) -> Result<Vec<LegacyMeteoRow>, AppError> {
    type Row = (Value, u8, f64, Option<f64>, Option<f64>, Option<String>);
    let rows: Vec<Row> = pool.get_conn()?.exec(
        "SELECT TS, metric_id, v, vMin, vMax, unit FROM meteo
         WHERE TS BETWEEN :from_ts AND :to_ts AND metric_id IS NOT NULL ORDER BY TS, id",
        params! { "from_ts" => sql_ts(trip.from_ts), "to_ts" => sql_ts(trip.to_ts) },
    )?;
    rows.into_iter()
        .map(|(ts, metric_id, v, v_min, v_max, unit)| {
            Ok(LegacyMeteoRow { ts: to_datetime(ts)?, metric_id, v, v_min, v_max, unit })
        })
        .collect()
}
