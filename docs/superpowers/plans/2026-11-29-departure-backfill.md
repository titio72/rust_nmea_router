# Departure Backfill Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** When the boat leaves its mooring, record the path it took during the detection delay, starting from the berth.

**Architecture:** `VesselMonitor` already keeps ~30 minutes of positions, speed, heading and wind in memory. When it detects a departure after a real rest, it finds the instant the boat left, and returns a closing moored report for that instant plus underway reports at the normal interval, followed by the current report. The router loop persists them in order through the existing `VesselStatusHandler`, which already chains distance and time from report to report.

**Tech Stack:** Rust, MariaDB (no schema change).

**Spec:** No separate document. The Background and Behaviour sections below are the spec.

## Background

`is_moored()` is `VMG says stationary OR position says stationary`. The position check releases only when more than 15% of the last 180 s of positions are more than 45 m from the 10-minute median, so it takes 43–72 s at 2–6 kn. The first underway report then stores only the current position. In 16 real departures (2026-08-15 to 2026-11-29) it was 56–104 m from the last moored point, and up to 630 s of moored time was counted as underway.

## Behaviour

- Detection thresholds do not change. Only what is recorded after detection changes.
- Backfill happens only if the boat had been detected as moored for at least 180 s without a position gap longer than 30 s.
- Search window: after the later of (last generated report) and (now − 300 s), up to now.
- Resting position: median position over the 600 s reference window.
- Departure sample: the latest sample in the window within 15 m of the resting position; if there is none, the closest one.
- Closing report: `is_moored = true`, timestamped at the departure sample. Its position is the resting position if the sample is within 15 m, otherwise the sample's own position.
- Underway reports: one every `interval_underway_seconds` after the departure sample, while the boundary is at least half an interval before now. Each carries the last position at or before its boundary, and speed, wind and heading from its own interval.
- Engine status of backfilled reports is the current one (no history is kept).
- Works with Auto On, where no report is written before the departure is detected.

## Global Constraints

- **Never run `git add`, `git commit` or `git push`.** The user reviews and commits. Tasks end with a verification step instead of a commit.
- Never call `Instant::now()` in `vessel_monitor.rs` business logic; timestamps are parameters.
- Units: speed in knots, distance in nautical miles, positions in decimal degrees, angles averaged circularly (`crate::utilities::average_angle`).
- Time ranges in the new accessors are half-open: `(from, to]`.
- Constants: `DEPARTURE_RADIUS_METERS = 15.0`, `MAX_BACKFILL_LOOKBACK = 300 s`, `MIN_REST_BEFORE_BACKFILL = 180 s`, `MAX_POSITION_GAP = 30 s`.
- No config, schema, install or deployment script changes.
- DB tests are `#[ignore]`, use `test_config.json`, and run with `--test-threads=1`.

## Review Focus

1. Boat swinging at anchor: no extra reports may be produced (test in Task 3).
2. Slow departure (1 kn): the recorded path still starts at the berth (Task 3).
3. Very slow drift (0.4 kn): nothing is written older than 300 s (Task 3).
4. Restart or GPS dropout while sailing: no invented moored report (Task 3).
5. Burst of up to ~30 inserts in the CAN loop: it must stay under the 2 s loop-lag alarm (Task 4).

Not covered by tests, check in review: a database write failing mid-burst must leave later reports chaining from the last one persisted (existing handler behaviour); a departure path that passes back within 15 m of the berth is recorded only from that last pass (accepted limit).

---

### Task 1: Make the mooring queue testable with simulated time

`MooringDetectionQueue::cleanup_old_samples` uses `Instant::now()`, so with simulated timestamps the 180 s window is never enforced and departure tests would be wrong.

**Files:**
- Modify: `src/mooring_detection.rs`

**Interfaces:**
- Produces: `add_sample(value: f64, timestamp: Instant)` unchanged; the window is now measured from the timestamp of the sample being added. Production behaviour is the same.

- [ ] **Step 1: Write the failing test** in `mooring_detection.rs` tests

```rust
#[test]
fn test_window_follows_sample_timestamps() {
    let mut queue = MooringDetectionQueue::new(Duration::from_secs(180), 0.85, 0.25);
    let base = Instant::now();
    queue.add_sample(1.0, base);
    queue.add_sample(0.1, base + Duration::from_secs(200));
    assert_eq!(queue.samples_total, 1);
    assert_eq!(queue.samples_below_threshold, 1);
}
```

- [ ] **Step 2: Run** `cargo test --bin nmea_router test_window_follows_sample_timestamps` — expected FAIL (`left: 2, right: 1`).
- [ ] **Step 3: Implement** — `cleanup_old_samples(&mut self, now: Instant)`, called from `add_sample` with `timestamp`; use `now.saturating_duration_since(front.timestamp)`.
- [ ] **Step 4: Run** `cargo test --bin nmea_router mooring` — expected all PASS.

---

### Task 2: Time-range and departure lookups on the sample queues

**Files:**
- Modify: `src/position_utils.rs` (`PositionQueue`)
- Modify: `src/utilities.rs` (`TimedQueue<f64>`)

**Interfaces:**
- Produces:
  - `PositionQueue::samples_between(&self, from: Instant, to: Instant) -> impl DoubleEndedIterator<Item = &PositionSample>` — chronological, `(from, to]`.
  - `PositionQueue::departure_sample(&self, from: Instant, to: Instant, resting: Position, radius_m: f64) -> Option<(PositionSample, bool)>` — latest sample within `radius_m` of `resting` (`true`), else the closest one (`false`); `None` if the range is empty.
  - `TimedQueue<f64>::values_between(&self, from: Instant, to: Instant) -> Vec<f64>` — chronological, `(from, to]`.

- [ ] **Step 1: Write the failing tests**

In `position_utils.rs` tests:

```rust
/// Samples 10 s apart at the given distances (meters) north of 45N 10E.
fn queue_at(base: Instant, north_m: &[f64]) -> PositionQueue {
    let mut queue = PositionQueue::new(Duration::from_secs(600));
    for (i, m) in north_m.iter().enumerate() {
        let position = Position { latitude: 45.0 + m / 111_320.0, longitude: 10.0 };
        queue.add_sample(position, base + Duration::from_secs(10 * i as u64));
    }
    queue
}
const REST: Position = Position { latitude: 45.0, longitude: 10.0 };

#[test]
fn test_samples_between_is_half_open() {
    let base = Instant::now();
    let queue = queue_at(base, &[0.0, 1.0, 2.0, 3.0]);
    let times: Vec<u64> = queue
        .samples_between(base + Duration::from_secs(10), base + Duration::from_secs(30))
        .map(|s| s.timestamp.duration_since(base).as_secs())
        .collect();
    assert_eq!(times, vec![20, 30]);
}

#[test]
fn test_departure_sample_is_latest_within_radius() {
    let base = Instant::now();
    let queue = queue_at(base, &[0.0, 3.0, 12.0, 40.0, 80.0]);
    let (sample, within) = queue
        .departure_sample(base, base + Duration::from_secs(40), REST, 15.0)
        .unwrap();
    assert!(within);
    assert_eq!(sample.timestamp, base + Duration::from_secs(20));
}

#[test]
fn test_departure_sample_falls_back_to_closest() {
    let base = Instant::now();
    let queue = queue_at(base, &[0.0, 25.0, 40.0, 80.0]);
    // The sample at `base` is outside the half-open range.
    let (sample, within) = queue
        .departure_sample(base, base + Duration::from_secs(30), REST, 15.0)
        .unwrap();
    assert!(!within);
    assert_eq!(sample.timestamp, base + Duration::from_secs(10));
}

#[test]
fn test_departure_sample_empty_range() {
    let base = Instant::now();
    let queue = queue_at(base, &[0.0]);
    assert!(queue.departure_sample(base, base, REST, 15.0).is_none());
}
```

In `utilities.rs` tests:

```rust
#[test]
fn test_values_between_is_half_open() {
    let base = Instant::now();
    let mut queue: TimedQueue<f64> = TimedQueue::new(Duration::from_secs(600));
    for i in 0..4u64 {
        queue.add_sample(i as f64, base + Duration::from_secs(i));
    }
    let values = queue.values_between(base + Duration::from_secs(1), base + Duration::from_secs(3));
    assert_eq!(values, vec![2.0, 3.0]);
}
```

- [ ] **Step 2: Run** `cargo test --bin nmea_router between` — expected compile FAIL (methods missing).
- [ ] **Step 3: Implement** the three methods with the signatures above.
- [ ] **Step 4: Run** `cargo test --bin nmea_router -- between departure_sample` — expected all PASS.

---

### Task 3: Backfill in `VesselMonitor` and persist the batch

**Files:**
- Modify: `src/vessel_monitor.rs`
- Modify: `src/router_loop.rs:349-353`

**Interfaces:**
- Consumes: Task 2 methods.
- Produces:
  - `VesselMonitor::generate_reports(&mut self, now: Instant) -> Vec<VesselStatus>` — empty if no report is due; otherwise backfilled reports (if any) then the current one, in chronological order.
  - `generate_status` becomes private.
  - `#[cfg(test)] pub(crate) mod sim` with `drive(...)` below, reused by Task 4.

- [ ] **Step 1: Add the simulation helper** at the end of `vessel_monitor.rs`

```rust
#[cfg(test)]
pub(crate) mod sim {
    use super::*;

    pub(crate) const BERTH: Position = Position { latitude: 45.0, longitude: 10.0 };

    /// Feeds one COG/SOG then one position per second: the boat rests at `BERTH` until
    /// `depart_s`, then moves north at `speed_kn`. Calls `generate_reports` after each
    /// second and returns the non-empty batches as (second, reports).
    pub(crate) fn drive(
        monitor: &mut VesselMonitor,
        base: Instant,
        secs: std::ops::Range<u64>,
        depart_s: u64,
        speed_kn: f64,
    ) -> Vec<(u64, Vec<VesselStatus>)> {
        let mut batches = Vec::new();
        for s in secs {
            let t = base + Duration::from_secs(s);
            let sog_kn = if s > depart_s { speed_kn } else { 0.0 };
            let north_m = s.saturating_sub(depart_s) as f64 * speed_kn * 0.514444;
            let mut data = [0u8; 8];
            data[4..6].copy_from_slice(&((sog_kn * 0.514444 * 100.0) as u16).to_le_bytes());
            monitor.process_cog_sog(&CogSogRapidUpdate::from_bytes(&data).unwrap(), t);
            monitor.process_position(
                &PositionRapidUpdate {
                    pgn: 129025,
                    latitude: BERTH.latitude + north_m / 111_320.0,
                    longitude: BERTH.longitude,
                },
                t,
            );
            let reports = monitor.generate_reports(t);
            if !reports.is_empty() {
                batches.push((s, reports));
            }
        }
        batches
    }
}
```

- [ ] **Step 2: Write the failing tests** in a new `#[cfg(test)] mod departure_tests`

All use `VesselMonitor::new(10 s, 600 s)`, `base = Instant::now()`, and these helpers:
`secs(r) = r.timestamp.duration_since(base).as_secs()`, `meters(r) = r.get_effective_position().distance_to_nm(&BERTH) * 1852.0`.

```rust
// depart at 900 s, run to 1020 s
fn assert_departure_recorded(speed_kn: f64, run_to: u64) {
    let batches = drive(&mut monitor, base, 0..run_to, 900, speed_kn);
    let all: Vec<&VesselStatus> = batches.iter().flat_map(|(_, r)| r).collect();
    assert!(all.windows(2).all(|w| w[0].timestamp < w[1].timestamp));

    let closing = all.iter().filter(|r| r.is_moored).last().unwrap();
    assert!(secs(closing) >= 900);
    assert!(meters(closing) < 5.0);

    let underway: Vec<_> = all.iter().filter(|r| !r.is_moored).collect();
    assert!(meters(underway[0]) <= 35.0);
    assert!(underway.windows(2).all(|w| secs(w[1]) - secs(w[0]) <= 15));
    assert!(underway.iter().all(|r| r.is_valid()));
    assert!((underway[0].max_speed_kn - speed_kn).abs() < 0.1);
}

#[test] fn departure_is_backfilled_from_berth()   { assert_departure_recorded(3.0, 1020) }
#[test] fn slow_departure_is_backfilled()         { assert_departure_recorded(1.0, 1100) }

#[test]
fn backfill_never_reaches_further_than_300s() {
    let batches = drive(&mut monitor, base, 0..1600, 900, 0.4);
    for (s, reports) in &batches {
        // The current report is last; everything before it was backfilled.
        assert!(reports.iter().all(|r| secs(r) + 300 >= *s));
    }
    assert!(batches.iter().any(|(_, r)| r.len() > 1));
}

#[test]
fn reports_stay_after_a_moored_report_written_mid_departure() {
    // Moored reports fall at 10, 610, 1210 s; the boat leaves at 1190 s.
    let batches = drive(&mut monitor, base, 0..1320, 1190, 3.0);
    let all: Vec<&VesselStatus> = batches.iter().flat_map(|(_, r)| r).collect();
    assert!(batches.iter().any(|(s, r)| *s == 1210 && r.len() == 1 && r[0].is_moored));
    assert!(all.windows(2).all(|w| w[0].timestamp < w[1].timestamp));
    assert!(batches.iter().any(|(_, r)| r.len() > 1));
}

#[test]
fn auto_on_backfills_without_earlier_reports() {
    // Same feed as `drive`, but reports are requested only once the boat is under way,
    // as the router does while tracking is off.
    // Feed 0..1020 s (depart 900, 3 kn) calling process_cog_sog/process_position and
    // generate_reports only when !monitor.is_moored(t) && t >= base + 900 s.
    // Assert the first batch: len > 1, first report moored with meters < 5.0,
    // all secs >= batch second - 300.
}

#[test]
fn no_backfill_after_a_short_rest() {
    // Startup while under way: only 60 s of rest.
    let batches = drive(&mut monitor, base, 0..300, 60, 3.0);
    assert!(batches.iter().all(|(_, r)| r.len() == 1));
}

#[test]
fn no_backfill_after_a_position_gap() {
    drive(&mut monitor, base, 0..900, 10_000, 3.0);
    // 120 s without data, then already under way.
    let batches = drive(&mut monitor, base, 1020..1200, 900, 3.0);
    assert!(batches.iter().all(|(_, r)| r.len() == 1));
}

#[test]
fn no_extra_reports_while_swinging_at_anchor() {
    // Reuse the track of `test_mooring_detection_survives_slow_swing_wider_than_window`
    // (20 m radius, 300 s period, 0.35 kn SOG), 1 sample/s for 1800 s,
    // calling generate_reports each second.
    // From second 600 on (once the 600 s reference is full), assert every batch has
    // len == 1 and its report is moored.
}
```

For the two tests described in comments, write the code the comments specify.

- [ ] **Step 3: Run** `cargo test --bin nmea_router departure_tests` — expected compile FAIL (`generate_reports` not found).
- [ ] **Step 4: Implement departure detection**

New fields: `rest_since: Option<Instant>`, `departure_pending: bool`, `last_report_at: Option<Instant>`.
In `process_position`, evaluate `is_moored(timestamp)` once after `add_sample`, apply these rules, and pass the value to `should_generate_event(now, moored)` so the check is not computed twice:

1. If the previous accepted position is more than `MAX_POSITION_GAP` older: clear `rest_since` and `departure_pending`.
2. Moored: `rest_since.get_or_insert(timestamp)`; clear `departure_pending`.
3. Not moored: `take()` `rest_since`; if it lasted at least `MIN_REST_BEFORE_BACKFILL`, set `departure_pending`.

- [ ] **Step 5: Implement report generation**

- `fn status_for_interval(&self, from: Instant, to: PositionSample, is_moored: bool) -> VesselStatus` — statistics over `(from, to.timestamp]`; `period = to.timestamp - from`; `median_position = None`; `engine_on = self.engine_on`; `max_speed_kn` 0.0 if no samples; variances `None`.
- `fn departure_backfill(&self, now: Instant) -> Vec<VesselStatus>` — as in Behaviour:

```
from = max(now - MAX_BACKFILL_LOOKBACK (checked_sub), last_report_at)
resting = 600 s rolling median (empty result if None)
(departure, within) = positions.departure_sample(from, now, resting, 15 m)
closing = status_for_interval(from, departure, true); if within: closing.median_position = resting
prev = departure.timestamp; boundary = prev + status_report_period
while boundary + status_report_period / 2 <= now:
    if let Some(sample) = last of positions.samples_between(prev, boundary):
        push status_for_interval(prev, sample, false); prev = sample.timestamp
    boundary += status_report_period
```

- `generate_reports`: return empty unless `status_report_ready`. If `departure_pending && !is_moored(now)`, build the backfill **before** calling `generate_status` and clear the flag. Append the current status. `generate_status` sets `last_report_at` to the report's timestamp.

- [ ] **Step 6: Wire the router** — in `process_n2k_message`, replace the `if let Some(vessel_status)` block with a loop over `generate_reports(now)`, calling `handle_vessel_status_write` for each valid report.
- [ ] **Step 7: Run** `cargo test` — expected all non-ignored tests PASS, including the existing `vessel_monitor` tests.

---

### Task 4: End-to-end database test and documentation

**Files:**
- Modify: `src/vessel_status_handler.rs` (tests)
- Modify: `AGENTS.md` (§Data collection and Boat Status Report generation)
- Modify: `docs/APPLICATION_SPECS.md` (§Vessel Status Reporting)
- Modify: `DB_ANALYST.md` (`vessel_status` semantics)
- Check: `README.md`

**Interfaces:**
- Consumes: `vessel_monitor::sim::drive`, `VesselMonitor::generate_reports`.

- [ ] **Step 1: Write the test**

```rust
#[test]
#[ignore]
fn test_departure_batch_is_accounted_correctly() {
    let db = crate::db::test_helpers::setup_db();
    let mut handler = VesselStatusHandler::new();
    let mut monitor = VesselMonitor::new(Duration::from_secs(10), Duration::from_secs(600));
    let base = Instant::now();
    let mut slowest = Duration::ZERO;
    for (_, reports) in drive(&mut monitor, base, 0..1020, 900, 3.0) {
        let started = Instant::now();
        for report in &reports {
            assert!(handler.handle_vessel_status(&db, report).unwrap());
        }
        slowest = slowest.max(started.elapsed());
    }
    let trip = db.get_last_trip().unwrap().unwrap();
    // Left at 900 s, closing report ~909 s, last report ~1019 s.
    assert!(trip.total_time_moored >= 890_000, "moored {}", trip.total_time_moored);
    let sailing = trip.total_time_sailing;
    assert!((95_000..=120_000).contains(&sailing), "sailing {sailing}");
    assert!(slowest < Duration::from_secs(2), "burst took {slowest:?}");
}
```

- [ ] **Step 2: Run** `cargo test --bin nmea_router test_departure_batch -- --ignored --test-threads=1` — expected PASS. If it fails, fix the cause in Task 3's code, not the bounds.
- [ ] **Step 3: Document the behaviour** — add the Behaviour section's rules to `AGENTS.md` and `docs/APPLICATION_SPECS.md`. In `DB_ANALYST.md`, note under `vessel_status` that a departure writes a closing moored row plus several underway rows at once, with the engine state at detection time. Run `grep -n -i "moored\|underway" README.md` and update it only if it describes report cadence.
- [ ] **Step 4: Verify** — `cargo build --release`, `cargo test`, and `cargo test -- --test-threads=1 --include-ignored`; report any failure with its output. `git status --short` must show only the files named in this plan (plus the already-modified `CLAUDE.md`), nothing staged.
