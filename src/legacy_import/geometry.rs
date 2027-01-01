use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeZone, Utc};
use chrono_tz::Europe::Rome;

/// Offset (local minus UTC) of the legacy clock for a trip starting at `trip_start`.
///
/// Measured by fitting the recorded pressure against ERA5 (true UTC): the clock
/// showed Europe/Rome time, but picked up a DST change only between trips, never
/// while running, so one offset holds for a whole trip. It never applied the
/// change of 2019-10-27 and stayed on UTC+2 from then on.
pub fn legacy_clock_offset(trip_start: NaiveDateTime) -> Duration {
    let summer = Duration::hours(2);
    let last_dst_change = NaiveDate::from_ymd_opt(2019, 10, 27).unwrap_or_default().and_time(NaiveTime::MIN);
    if trip_start >= last_dst_change {
        return summer;
    }
    match Rome.offset_from_local_datetime(&trip_start).earliest() {
        Some(offset) => Duration::seconds(offset.fix().local_minus_utc().into()),
        // The hour skipped in spring: the clock had not been moved forward.
        None => Duration::hours(1),
    }
}

/// Converts a legacy local timestamp to UTC with the offset of its trip.
pub fn legacy_to_utc(naive: NaiveDateTime, offset: Duration) -> DateTime<Utc> {
    (naive - offset).and_utc()
}

#[derive(Debug, Clone, Copy)]
pub struct Reading {
    pub ts: NaiveDateTime,
    pub value: f64,
}

/// Nearest same-metric reading to `target`, only if within `bound_secs`.
/// `readings` must be sorted ascending by `ts`.
pub fn nearest_reading(readings: &[Reading], target: NaiveDateTime, bound_secs: i64) -> Option<f64> {
    if readings.is_empty() {
        return None;
    }
    let idx = readings.partition_point(|r| r.ts <= target);
    let mut best: Option<(i64, f64)> = None;
    if idx > 0 {
        let r = &readings[idx - 1];
        best = Some(((target - r.ts).num_seconds().abs(), r.value));
    }
    if idx < readings.len() {
        let r = &readings[idx];
        let diff = (r.ts - target).num_seconds().abs();
        if best.map_or(true, |(bd, _)| diff < bd) {
            best = Some((diff, r.value));
        }
    }
    best.filter(|(diff, _)| *diff <= bound_secs).map(|(_, v)| v)
}

/// Underway: COG = bearing from the previous position to the current one
/// (`crate::utilities::haversine_heading`), heading = COG. Moored, no
/// previous position, or no movement: both `None`.
pub fn derive_cog_heading(prev: Option<(f64, f64)>, cur: (f64, f64), is_moored: bool) -> (Option<f64>, Option<f64>) {
    if is_moored {
        return (None, None);
    }
    match prev {
        Some((plat, plon)) if (plat, plon) != cur => {
            let cog = crate::utilities::haversine_heading(plat, plon, cur.0, cur.1);
            (Some(cog), Some(cog))
        }
        _ => (None, None),
    }
}

/// True Wind Angle (boat-relative) from True Wind Direction (compass-
/// referenced) and course over ground: `(twd - cog) mod 360`.
pub fn derive_wind_angle(twd_deg: Option<f64>, cog_deg: Option<f64>) -> Option<f64> {
    match (twd_deg, cog_deg) {
        (Some(twd), Some(cog)) => Some(((twd - cog) % 360.0 + 360.0) % 360.0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_hms_opt(h, mi, 0).unwrap()
    }

    #[test]
    fn test_clock_offset_follows_rome_time() {
        assert_eq!(legacy_clock_offset(dt(2017, 2, 6, 12, 0)), Duration::hours(1));
        assert_eq!(legacy_clock_offset(dt(2017, 8, 13, 12, 0)), Duration::hours(2));
        assert_eq!(legacy_clock_offset(dt(2016, 10, 30, 6, 33)), Duration::hours(1));
    }

    #[test]
    fn test_clock_offset_stays_at_two_hours_after_october_2019() {
        assert_eq!(legacy_clock_offset(dt(2019, 10, 26, 6, 27)), Duration::hours(2));
        assert_eq!(legacy_clock_offset(dt(2019, 11, 10, 2, 21)), Duration::hours(2));
        assert_eq!(legacy_clock_offset(dt(2019, 12, 29, 10, 37)), Duration::hours(2));
    }

    #[test]
    fn test_trip_across_spring_dst_night_stays_monotonic() {
        // Trip 86: the clock ran through 02:00-03:00, an hour Rome time skips.
        let offset = legacy_clock_offset(dt(2019, 3, 30, 10, 5));
        let utc: Vec<_> = [(1, 40), (2, 10), (2, 40), (3, 10)]
            .iter()
            .map(|&(h, m)| legacy_to_utc(dt(2019, 3, 31, h, m), offset))
            .collect();
        assert_eq!(utc[0].to_rfc3339(), "2019-03-31T00:40:00+00:00");
        assert!(utc.windows(2).all(|w| w[1] - w[0] == Duration::minutes(30)));
    }

    #[test]
    fn test_nearest_reading_picks_closest_within_bound() {
        let readings = vec![
            Reading { ts: mk_ts(10, 0, 0), value: 5.0 },
            Reading { ts: mk_ts(10, 5, 0), value: 8.0 },
            Reading { ts: mk_ts(10, 10, 0), value: 12.0 },
        ];
        // Target is 2 minutes after the middle reading, 7 minutes before the last.
        let target = mk_ts(10, 7, 0);
        assert_eq!(nearest_reading(&readings, target, 300), Some(8.0));
    }

    #[test]
    fn test_nearest_reading_outside_bound_returns_none() {
        let readings = vec![Reading { ts: mk_ts(10, 0, 0), value: 5.0 }];
        let target = mk_ts(10, 30, 0); // 30 minutes away
        assert_eq!(nearest_reading(&readings, target, 60), None);
    }

    #[test]
    fn test_nearest_reading_empty_list_returns_none() {
        let target = mk_ts(10, 0, 0);
        assert_eq!(nearest_reading(&[], target, 300), None);
    }

    #[test]
    fn test_derive_cog_heading_underway_uses_bearing() {
        // Due north: bearing should be ~0 degrees.
        let (cog, hdg) = derive_cog_heading(Some((43.0, 10.0)), (43.01, 10.0), false);
        assert!(cog.unwrap().abs() < 0.5);
        assert_eq!(cog, hdg);
    }

    #[test]
    fn test_derive_cog_heading_moored_is_none() {
        let (cog, hdg) = derive_cog_heading(Some((43.0, 10.0)), (43.0, 10.0), true);
        assert_eq!(cog, None);
        assert_eq!(hdg, None);
    }

    #[test]
    fn test_derive_cog_heading_unchanged_position_is_none() {
        assert_eq!(derive_cog_heading(Some((43.0, 10.0)), (43.0, 10.0), false), (None, None));
    }

    #[test]
    fn test_derive_cog_heading_no_previous_position_is_none() {
        let (cog, hdg) = derive_cog_heading(None, (43.0, 10.0), false);
        assert_eq!(cog, None);
        assert_eq!(hdg, None);
    }

    #[test]
    fn test_derive_wind_angle_matches_empirical_formula() {
        // From live overlap-window data: TWD=213.34385, COG=3.304 => TWA=210.040
        let twa = derive_wind_angle(Some(213.34384954985424), Some(3.304)).unwrap();
        assert!((twa - 210.040).abs() < 0.01);
    }

    #[test]
    fn test_derive_wind_angle_wraps_below_zero() {
        // TWD < COG must wrap around 360, not go negative.
        let twa = derive_wind_angle(Some(10.0), Some(350.0)).unwrap();
        assert!((twa - 20.0).abs() < 1e-9);
    }

    #[test]
    fn test_derive_wind_angle_none_without_cog() {
        assert_eq!(derive_wind_angle(Some(200.0), None), None);
    }

    fn mk_ts(h: u32, m: u32, s: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2022, 6, 5).unwrap().and_hms_opt(h, m, s).unwrap()
    }
}
