use super::geometry::{
    derive_cog_heading, derive_wind_angle, legacy_clock_offset, legacy_to_utc, nearest_reading, Reading,
};
use super::{LegacyMeteoRow, LegacyTrackRow, LegacyTrip};
use chrono::{NaiveDateTime, SecondsFormat};
use std::collections::HashSet;

const METRIC_PRESSURE: u8 = 1;
const METRIC_CABIN_TEMP: u8 = 2;
const METRIC_HUMIDITY: u8 = 4;
const METRIC_WIND_SPEED: u8 = 5;
const METRIC_WIND_DIR: u8 = 6;

/// Longest distance in time between a track row and the wind reading joined to it.
const MAX_WIND_AGE_SECS: i64 = 1800;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TransformStats {
    pub track_rows: usize,
    pub underway_rows: usize,
    pub meteo_rows: usize,
    /// Meteo rows left out: duplicates, corrupt pressure, all-zero readings of an absent sensor.
    pub meteo_dropped: usize,
    pub wind_angle_hits: usize,
}

/// UUID of an imported legacy trip. Fixed per trip, so that importing again
/// replaces the trip instead of duplicating it.
pub fn legacy_trip_uuid(trip_id: i64) -> String {
    // "legacy" in ASCII, then the version/variant bits of a v4 UUID, then the id.
    format!("6c656761-6379-4000-8000-{trip_id:012x}")
}

/// Cleans the meteo rows for `environmental_data`: pressure in Pa, one row per
/// timestamp and metric, no corrupt or absent-sensor readings.
fn clean_meteo(rows: &[LegacyMeteoRow]) -> Vec<LegacyMeteoRow> {
    let plausible_hpa = |v: &f64| (900.0..=1100.0).contains(v);
    let mut seen = HashSet::new();
    rows.iter()
        .filter(|m| match m.metric_id {
            METRIC_PRESSURE => plausible_hpa(&m.v),
            // An absent sensor was logged as zero.
            METRIC_CABIN_TEMP | METRIC_HUMIDITY => {
                m.v != 0.0 || m.v_min.unwrap_or(0.0) != 0.0 || m.v_max.unwrap_or(0.0) != 0.0
            }
            _ => true,
        })
        .filter(|m| seen.insert((m.ts, m.metric_id)))
        .cloned()
        .map(|mut m| {
            if m.metric_id == METRIC_PRESSURE {
                // Stored in hPa, although the legacy unit column says Pa.
                m.v *= 100.0;
                m.v_min = m.v_min.filter(plausible_hpa).map(|v| v * 100.0);
                m.v_max = m.v_max.filter(plausible_hpa).map(|v| v * 100.0);
            }
            m
        })
        .collect()
}

fn readings(rows: &[LegacyMeteoRow], metric_id: u8) -> Vec<Reading> {
    let mut readings: Vec<Reading> = rows
        .iter()
        .filter(|m| m.metric_id == metric_id)
        .map(|m| Reading { ts: m.ts, value: m.v })
        .collect();
    readings.sort_by_key(|r| r.ts);
    readings
}

/// Builds the JSON that `VesselDatabase::import_trip` accepts.
/// `track_rows` must be sorted ascending by `ts`.
pub fn build_trip_json(
    trip: &LegacyTrip,
    track_rows: &[LegacyTrackRow],
    meteo_rows: &[LegacyMeteoRow],
) -> (String, TransformStats) {
    let offset = legacy_clock_offset(trip.from_ts);
    let iso_utc = |ts: NaiveDateTime| legacy_to_utc(ts, offset).to_rfc3339_opts(SecondsFormat::Millis, true);

    let meteo = clean_meteo(meteo_rows);
    let wind_speeds = readings(&meteo, METRIC_WIND_SPEED);
    let wind_dirs = readings(&meteo, METRIC_WIND_DIR);

    let mut stats = TransformStats {
        track_rows: track_rows.len(),
        meteo_rows: meteo.len(),
        meteo_dropped: meteo_rows.len() - meteo.len(),
        ..Default::default()
    };

    let mut vs = Vec::with_capacity(track_rows.len());
    let mut prev_pos: Option<(f64, f64)> = None;
    for row in track_rows {
        let is_moored = row.anchor != 0;
        let max_age = row.d_time.unwrap_or(0).clamp(60, MAX_WIND_AGE_SECS);
        let (cog, hdg) = derive_cog_heading(prev_pos, (row.lat, row.lon), is_moored);
        let tws = nearest_reading(&wind_speeds, row.ts, max_age);
        let twa = derive_wind_angle(nearest_reading(&wind_dirs, row.ts, max_age), cog);
        stats.underway_rows += usize::from(!is_moored);
        stats.wind_angle_hits += usize::from(twa.is_some());

        vs.push(serde_json::json!({
            "ts": iso_utc(row.ts),
            "lat": row.lat,
            "lon": row.lon,
            "sog": row.speed,
            "sog_max": row.max_speed,
            "moor": is_moored,
            "eng": row.engine,
            "dist": row.dist.unwrap_or(0.0),
            "dur": row.d_time.unwrap_or(0).max(0) * 1000,
            "tws": tws,
            "twa": twa,
            "cog": cog,
            "hdg": hdg,
        }));
        prev_pos = Some((row.lat, row.lon));
    }

    let em: Vec<serde_json::Value> = meteo
        .iter()
        .map(|m| {
            serde_json::json!({
                "ts": iso_utc(m.ts),
                "mid": m.metric_id,
                "avg": m.v,
                "max": m.v_max,
                "min": m.v_min,
                "unit": m.unit,
            })
        })
        .collect();

    // Trip totals are placeholders: import_trip recomputes them from the vs rows.
    // no_sync: the legacy trips stay on the system that imports them.
    let payload = serde_json::json!({
        "trip": {
            "desc": trip.description.clone().unwrap_or_else(|| format!("Trip {}", trip.id)),
            "start": iso_utc(trip.from_ts),
            "end": iso_utc(trip.to_ts),
            "dist_sail": 0.0,
            "dist_motor": 0.0,
            "t_sail": 0,
            "t_motor": 0,
            "t_moor": 0,
            "uuid": legacy_trip_uuid(trip.id),
            "no_sync": true,
        },
        "vs": vs,
        "em": em,
    });
    (payload.to_string(), stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn ts(h: u32, m: u32, s: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2018, 6, 1).unwrap().and_hms_opt(h, m, s).unwrap()
    }

    fn sample_trip() -> LegacyTrip {
        LegacyTrip { id: 42, description: Some("Test Trip".to_string()), from_ts: ts(9, 0, 0), to_ts: ts(9, 2, 0) }
    }

    fn track(t: NaiveDateTime, lat: f64, anchor: i32, d_time: Option<i64>) -> LegacyTrackRow {
        LegacyTrackRow { ts: t, lat, lon: 10.0, anchor, d_time, dist: Some(0.6), speed: 6.0, max_speed: 6.5, engine: 2 }
    }

    fn meteo(t: NaiveDateTime, metric_id: u8, v: f64) -> LegacyMeteoRow {
        LegacyMeteoRow { ts: t, metric_id, v, v_min: Some(v), v_max: Some(v), unit: Some("x".to_string()) }
    }

    fn build(track: &[LegacyTrackRow], meteo: &[LegacyMeteoRow]) -> (serde_json::Value, TransformStats) {
        let (json, stats) = build_trip_json(&sample_trip(), track, meteo);
        (serde_json::from_str(&json).unwrap(), stats)
    }

    #[test]
    fn test_trip_header() {
        let (json, _) = build(&[], &[]);
        assert_eq!(json["trip"]["desc"], "Test Trip");
        // June: the legacy clock was two hours ahead of UTC.
        assert_eq!(json["trip"]["start"], "2018-06-01T07:00:00.000Z");
        assert_eq!(json["trip"]["end"], "2018-06-01T07:02:00.000Z");
        assert_eq!(json["trip"]["dist_sail"], 0.0);
        assert_eq!(json["trip"]["t_sail"], 0);
        assert_eq!(json["trip"]["no_sync"], true);
    }

    #[test]
    fn test_missing_description_falls_back() {
        let mut trip = sample_trip();
        trip.description = None;
        let (json, _) = build_trip_json(&trip, &[], &[]);
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(json["trip"]["desc"], "Trip 42");
    }

    #[test]
    fn test_uuid_is_valid_stable_and_distinct() {
        assert!(uuid::Uuid::parse_str(&legacy_trip_uuid(42)).is_ok());
        assert_eq!(legacy_trip_uuid(42), legacy_trip_uuid(42));
        assert_ne!(legacy_trip_uuid(42), legacy_trip_uuid(43));
        assert_eq!(build(&[], &[]).0["trip"]["uuid"], legacy_trip_uuid(42).as_str());
    }

    #[test]
    fn test_underway_row_gets_course_and_wind() {
        let (json, stats) = build(
            &[track(ts(9, 0, 0), 43.0, 0, None), track(ts(9, 1, 0), 43.01, 0, Some(60))],
            &[meteo(ts(9, 1, 0), 5, 12.0), meteo(ts(9, 1, 0), 6, 213.0)],
        );
        assert_eq!((stats.track_rows, stats.underway_rows, stats.wind_angle_hits), (2, 2, 1));
        assert!(json["vs"][0]["cog"].is_null()); // no previous position yet
        let row = &json["vs"][1];
        assert_eq!(row["ts"], "2018-06-01T07:01:00.000Z");
        assert_eq!(row["cog"], row["hdg"]);
        assert_eq!(row["tws"], 12.0);
        assert!((row["twa"].as_f64().unwrap() - 213.0).abs() < 0.5); // due north
        assert_eq!(row["dur"], 60_000);
        assert_eq!(row["eng"], 2);
        assert_eq!(row["moor"], false);
    }

    #[test]
    fn test_moored_row_has_wind_speed_only() {
        let (json, stats) = build(
            &[track(ts(9, 0, 0), 43.0, 0, None), track(ts(9, 1, 0), 43.01, 1, Some(60))],
            &[meteo(ts(9, 1, 0), 5, 8.0), meteo(ts(9, 1, 0), 6, 200.0)],
        );
        assert_eq!((stats.wind_angle_hits, stats.underway_rows), (0, 1));
        let row = &json["vs"][1];
        assert_eq!(row["moor"], true);
        assert!(row["cog"].is_null() && row["hdg"].is_null() && row["twa"].is_null());
        assert_eq!(row["tws"], 8.0);
    }

    #[test]
    fn test_wind_older_than_half_an_hour_is_not_joined() {
        // A row closing a four-hour gap must not pick up wind from hours earlier.
        let (json, _) = build(&[track(ts(13, 0, 0), 43.0, 0, Some(14_400))], &[meteo(ts(9, 30, 0), 5, 12.0)]);
        assert!(json["vs"][0]["tws"].is_null());
    }

    #[test]
    fn test_pressure_is_converted_to_pascal() {
        let (json, _) = build(&[], &[meteo(ts(9, 0, 0), 1, 1013.0), meteo(ts(9, 0, 0), 3, 20.0)]);
        assert_eq!(json["em"][0]["avg"], 101_300.0);
        assert_eq!(json["em"][0]["min"], 101_300.0);
        assert_eq!(json["em"][0]["max"], 101_300.0);
        assert_eq!(json["em"][1]["avg"], 20.0);
        assert_eq!(json["em"][0]["ts"], "2018-06-01T07:00:00.000Z");
    }

    #[test]
    fn test_corrupt_pressure_is_dropped_and_bad_extreme_nulled() {
        let mut spike = meteo(ts(9, 1, 0), 1, 1013.0);
        spike.v_min = Some(42.0);
        let (json, stats) = build(&[], &[meteo(ts(9, 0, 0), 1, 42.0), spike]);
        assert_eq!(json["em"].as_array().unwrap().len(), 1);
        assert!(json["em"][0]["min"].is_null());
        assert_eq!((stats.meteo_rows, stats.meteo_dropped), (1, 1));
    }

    #[test]
    fn test_all_zero_cabin_temp_and_humidity_are_dropped() {
        let (json, stats) = build(
            &[],
            &[meteo(ts(9, 0, 0), 2, 0.0), meteo(ts(9, 0, 0), 4, 0.0), meteo(ts(9, 0, 0), 5, 0.0)],
        );
        // Zero wind speed is a real reading.
        assert_eq!(json["em"].as_array().unwrap().len(), 1);
        assert_eq!(json["em"][0]["mid"], 5);
        assert_eq!(stats.meteo_dropped, 2);
    }

    #[test]
    fn test_duplicate_readings_keep_the_first() {
        // environmental_data is unique on (timestamp, metric_id).
        let (json, stats) = build(&[], &[meteo(ts(9, 0, 0), 5, 7.0), meteo(ts(9, 0, 0), 5, 9.0)]);
        assert_eq!(json["em"].as_array().unwrap().len(), 1);
        assert_eq!(json["em"][0]["avg"], 7.0);
        assert_eq!(stats.meteo_dropped, 1);
    }
}
