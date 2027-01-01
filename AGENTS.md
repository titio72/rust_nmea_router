# NMEA2000 Router: User Stories and Business Guide

## Table of Contents
1. [What This Software Does](#what-this-software-does)
2. [Specs](#specs)
3. [Rules](#rules)
4. [Agent Guidelines](#agent-guidelines)
   - [Code Hygiene & Cleanup](#code-hygiene--cleanup)
   - [Cleanup Guidelines (Mandatory Process)](#cleanup-guidelines-mandatory-process)
5. [When in Doubt](#when-in-doubt)

---

## What This Software Does

### Overview

The **NMEA2000 Router** is a marine vessel data collection and analysis system that listens to NMEA2000 (CAN bus) network messages from your boat's navigation equipment and stores comprehensive information about your vessel's operations, environment, and performance.

### Core Function

The software continuously monitors the NMEA2000 bus (the standard marine networking protocol), processes navigation and environmental data from marine instruments (GPS, depth sounder, wind sensor, thermometer, barometer, etc.), decodes AIS messages for vessel tracking, and broadcasts data in SignalK and NMEA0183 formats. Data is persisted to a database for analysis and visualization.

### Key Data Captured

**Navigation & Trip Data:**
- Position (latitude, longitude)
- Speed over ground (SOG) and heading
- Distance traveled while sailing and motoring
- Time spent sailing, motoring, and moored
- Automatic trip segmentation (tracking journeys with 24-hour boundaries)

**Environmental Metrics:**
- Wind speed and direction (true wind calculations)
- Atmospheric pressure (barometric trends)
- Water and cabin temperature
- Humidity levels
- Boat attitude (roll angle)

**System Data:**
- Depth and water speed
- System time synchronization
- Vessel mooring status
- AIS target tracking (nearby vessels and navigation aids)

### Primary Use Cases

1. **Performance Analysis**: Review how your boat performed during specific trips (average speed, sail vs. motor percentage, fastest segments)
2. **Fleet Management**: Track multiple vessels' movements and environmental conditions
3. **Route Planning**: Analyze historical speed, wind patterns, and performance data for future trips
4. **Environmental Monitoring**: Track water and air conditions over time
5. **Maintenance & Diagnostics**: Monitor system health and performance trends
6. **Data Integration**: Export vessel data to external systems via REST API
7. **AIS Monitoring**: Track nearby vessels and navigation aids for collision avoidance and situational awareness
8. **Remote Viewer Sync**: Push collected trips from the boat to a cloud-hosted trips_viewer instance for remote access

## Specs

### NMEA2000
The supported messages are:
1. 126992 System Time
2. 127250 Boat heading
3. 127251 Rate of Turn
4. 127257 Boat attitude
5. 127488 Engine rapid update
6. 128259 Boat speed through water
7. 128267 Water Depth
8. 129025 Position rapid update
9. 129026 COG and SOG Rapid update
10. 129029 GNSS Position Data
11. 129284 Navigation Data (distance/bearing to waypoint, ETA, destination lat/lon, closing velocity)
12. 129038 AIS Class A Position Report
13. 129039 AIS Class B Position Report
14. 129040 AIS Class B Extended Position Report
15. 129041 AIS Aid-to-Navigation Report
16. 129539 GNSS DOPs
17. 129793 AIS UTC Date Report
18. 129794 AIS Class A Static Data
19. 129809 AIS Class B Static Data Part A
20. 129810 AIS Class B Static Data Part B
21. 130306 Wind speed and direction (byte 7 also carries the masthead sensor's correction tag, see "Wind correction table")
22. 130310 Environmental Parameters (obsolete: water/air temperature, atmospheric pressure; decoded, not yet used)
23. 130312 Temperature
24. 130313 Humidity
25. 130314 Pressure
26. 59392 ISO Acknowledgment (transmitted only: the bus explorer node's NAK to requests it cannot answer)
27. 59904 ISO Request (decoded and transmitted: the bus explorer asks devices for their identity and answers requests to the router)
28. 60928 ISO Address Claim (decoded and transmitted: device NAMEs; the router claims its own address)
29. 126464 PGN List (transmitted only: the router's transmit/receive PGN lists, on request)
30. 126993 Heartbeat (transmitted only: the router's heartbeat, every 60 s)
31. 126996 Product Information (decoded and transmitted: device model and software version; the router's own, on request)
32. 130900 Wind correction table (proprietary, fast-packet; sent by the custom `n2k_wind` masthead sensor, manufacturer code 2046)

Items 26-31 are ISO network management PGNs, used only by the bus explorer (`src/bus_explorer/`); they never count as navigation or environmental data.
The application constantly monitors the status of the CAN bus, and, in case of failure, start retrying until reconnection. In case of repeated failure, each retry must be at least 5s apart.

NMEA 2000 messages reference is available in pgns.json

### Boat Status Report
By "Status report" we mean the data representing the status of the boat for a certain period of time. A report refers always to a period of time which varies depending on the conditions, in particular, when the boat is moving, the period is shorter (1s to 30s), while it is longer (1 minute to 60 minutes) when the boat is moored or at anchor.
A report is considered valid only if the time synchronization status is "synced" (see below).
A report is also invalid if it didn't accumulate a history of at least 10 position messages during the period.
The report is persisted in the database.
It includes:
1. The position expressed in longitude and latitude with a precision under 1 meter.
2. The timestamp. It represents the timestamp at the moment the report is generated.
3. The duration of period (which typically is the time elapsed since the previous report)
4. The average and maximum SOG (Speed over ground) - typically, it is calculated as the distance between the reported positions and the previously reported position
5. The average COG (Course over ground) - typically, it is calculated as the bearing from the previously reported position and the currently reported position
6. The average heading (this is typically calculated as average of the heading). The heading is always True heading, not magnetic
7. The average wind speed in the period - this is the True Wind speed (TWS)
8. The average wind angle in the period - this is the True Wind angle (TWA), hence the reference is the bow of the boat
9. The total distance traveled in the period. This is typically the distance between the reported position and the previously reported position
10. The engine status - it can be 1 if the engine is on, and 0 if the engine is off. When unknown, it's 2
11. The mooring status - it is 0 when the boat is under way, and 1 when the boat is stationary

#### Calculation of the average COG and SOG
Calculation of average COG and SOG. If a precedent report is available (to be kept in cache in memory for reference), they should be calculated as the distance between the previous report position and the new position divided by the time elapsed from the previous report. The average COG instead is the bearing between the previous position and the new one.
If a previous report is not available, use the average of the SOG and COG received from the bus.

#### What position must be in the report
The position reported in the report is:
1. The last position received from the NMEA 2000 bus if the boat is underway (mooring status is 0)
2. The median position within the period in case the mooring status is 1

#### Recovery of the last Boat Status Report from the database.
As most calculations depend on the previous report, the application is at risk of producing inconsistent or incomplete data in case of restart, as the previous report is lost and no longer in memory.
For this reason, as soon as the application starts, it should load in memory the last boat status report from the database, but only if it is not older than 6 hours (we do not expect the application to stay down for more than 6 hours).
In this way, the total time, the total distance, and average COG and SOG will be calculated correctly even if the application bounces.

### Time synchronization
The application receives NMEA 2000 messages 126992 and compares the timestamp received with the message with the system time. If the skew is larger than 1 second, the application will try to set the system using the timestamp received with NMEA 2000 message.
Two global states are continuously updated in memory and available to all the subsystems of the application: the time skew in milliseconds and the boolean status indicating if it is synced up (i.e. skew < 1000ms).

### Health Monitor

`src/health.rs`. The router loop records, via `HealthHandle::record_*`, when each stream (position, COG/SOG, system time, heading, wind), CAN frame, loop iteration and DB write last happened. `HealthState::evaluate(now)` turns that into alarms; it is evaluated by a 1 Hz publisher task (edge-triggered: error log + SignalK `notifications.router.*`) and on every `GET /api/health` (200 when healthy, 503 otherwise; public, no login). A status dot in the shared header polls it every 10 s; when alarms are disabled (`enabled: false` in the report: config switch off, or CAN disabled) the dot is hidden and polling stops.

Alarms: `can_silent`, `stream_stale:<name>`, `db_failing:<vessel|env>` (failing continuously for `db_failure_secs`), `loop_lagging` (one unit of work too slow), `loop_overloaded` (loop busy above `loop_busy_ratio` of a 10 s window), `loop_stalled`, `time_not_synced`. Alarm-severity conditions make `/api/health` report `down`, warn-only ones `degraded`. A stalled loop suppresses the CAN, stream and time alarms; a silent bus suppresses the per-stream and time alarms. Optional streams (heading, wind) only alarm once seen. Engine data is not tracked (engine gateways go silent whenever the engine is off). No alarms during `health.startup_grace_secs` after start, nor when CAN is disabled (web-only mode; `/api/health` then reports `can: "disabled"`). Thresholds: `health` section of the config (see README).

Known limit: when the database connection is lost and reconnection fails, the router exits (systemd restarts it), so `db_failing` covers persistent write failures that do not trigger a reconnect, not a total DB outage.

### Data collection and Boat Status Report generation
The application uses NMEA messages:
1. 130306 Wind speed and direction
2. 127250 Boat heading
3. 127488 Engine rapid update
4. 129025 Position rapid update
5. 129026 COG and SOG Rapid update
The application collects the relevant values in queues storing the pairs (timestamp at the time the message is received, value). The queue is a time bound and rolling and maintains samples for a time window that is the maximum of the underway period (see below) and moored period.
Depending on the engine status the application determines the period of the report. The duration of the period is configurable by the user in a JSON configuration file. In particular, the underway period will be in the JSON attribute "underway_period_ms" and the moored period in "moored_period_ms". The defaults are respectively 30000ms and 300000ms.
When the period expires the report is generated as described in "Boat Status Report" and stored in the database.
The reported position is the median position of the period in case of mooring status = 1, and the last tracked position in case mooring status = 0

#### Departure backfill
Departure detection lags by about a minute, so without backfill the track would start well away from the berth, and the time from the last moored report to detection would count as underway. When a departure is detected after a real rest, `VesselMonitor::generate_reports` rebuilds that path from the in-memory queues: one closing moored report at the moment the boat left, then underway reports up to now. For the full rules see [docs/APPLICATION_SPECS.md §Departure Backfill](docs/APPLICATION_SPECS.md#departure-backfill).

#### Engine status
The engine status (0/1) is determined as 1 is the engine's RPM are > 100 and 0 if the engine RPM are <= 100

#### Mooring status
The mooring status is determined by calculating the median position of the last 180 seconds, and it's 1 if X% of the last 180 seconds' positions are within 50 meters from the median position.
X is to be determined in the field, but expected to be in the range 70 to 90.
In alternative (ti be observed in the field which one is more accurate), the check is performed on the speed over the 180s period, instead of position.

#### Wind data collection
The wind data is received through PGN 130306 frm the bus. Only apparent wind messages are considered for the Boat Status Report. The application will automatically convert the apparent wind to true wind using the last received SOG.
In other words, the application will filter out the true wind, coming from the bus, but it will convert the apparent into true using the "rapid update sog" received with 129026 to calculate the true wind.
Only the calculated true wind will queued up for processing.

#### Wind correction table
The masthead wind sensor (`n2k_wind` firmware, `~/Documents/PlatformIO/Projects/n2k_wind`) can correct its output with an upwash correction table. The router records which reports carry corrected wind, so the stored data can later be used offline to fit a better table. The router never undoes the correction.
- PGN 130306 byte 7: bit 3 set and bits 0-2 clear = the sample was corrected; bits 4-7 = the low 4 bits of the table's `table_id` (the tag). Anything else (0 from older firmware, 0xFF reserved from standard senders) = uncorrected.
- PGN 130900 carries the table (CRC-32 `table_id`, enabled flag, up to 10 rows of apparent wind speed (AWS) + 3 anchors at apparent wind angles). It is accepted only with manufacturer code 2046, industry 4, message type 1, version 2 (flags: apparent wind) and a matching CRC. Version 1, the older true-wind table, is ignored. It is broadcast at sensor startup, on change and every 60 s.
- Each `vessel_status` report gets `wind_correction_table_id`: the current table when more than half the period's wind samples were corrected, NULL (= raw) otherwise. If the tag doesn't match the current table (a change whose broadcast hasn't arrived yet), the current (previous) table is still used and a warning logged; NULL is written for corrected wind only before any table was ever seen.
- Every table change is appended to `wind_correction_table` (switching back to an earlier table appends again). Repeats of the same table write nothing. At startup the newest stored table seeds the current one. Table capture runs whenever time is synchronized, regardless of the tracking/metrics switches.
- Trip export/import (and so the Railway sync) carries each row's table id and the tables the trip uses; the import adds tables missing by `table_id`. The current table at startup is the newest by `first_seen`, so imported older tables don't displace it.
- Code: `nmea2k/src/pgns/pgn130900.rs`, `src/wind_correction.rs`, `src/db/operations/wind_correction.rs`. Design: `docs/superpowers/specs/2026-12-08-wind-correction-capture-design.md`.

#### Heading data colleciton
The heading is received from the bus with 127250 PGN. The application will accept only the Magnetic heading (consider unreliable the true heading coming from the bus) and apply the WMM 2025 declination to obtain the true heading.
To calculate the declination, use the last received position from the bus.
The conversion must be applied before the heading is queued up. If the position is not available, the heading is discarded and not added to the queue for processing.

### Trips
A trip is an expedition that can last a few hours or days. A leg of a trip indicates a period of navigation between two moorings.
We consider legs belonging to the same trip if the start of a leg is less than 24 hours from the end of the preceding leg.
The application automatically calculates trips and, for every Boat Status Report, updates the persistent image of the trip in the database reporting:
1. The start timestamp of the trip (this is written once and never updated)
2. The end timestamp (this is updated for each written Boat Status Report)
3. The total time of the trip, and the breakdown into time sailing, time motoring, and time moored
4. The total distance sailed and motored

### AIS Target Tracking
The application decodes Automatic Identification System (AIS) messages from the NMEA2000 bus for monitoring nearby vessels and navigation aids. Supported PGNs include Class A and B position reports, extended position reports, aid-to-navigation reports, static data, and UTC date reports. AIS data is broadcast in real-time via SignalK but not persisted to the database.

### SignalK Broadcasting
The application broadcasts real-time vessel data in SignalK v1.7.0 delta format over WebSocket connections. Data includes navigation (position, speed, heading), environment (wind, temperature, pressure), and AIS targets with SI units (m/s, radians, Kelvin, Pascals). Broadcasting is rate-limited per path with configurable intervals.

### UDP NMEA0183 Broadcasting
The application converts NMEA2000 data to legacy NMEA0183 sentences and broadcasts them over UDP for compatibility with marine instruments and chart plotters. Supported sentences: RMC, GGA, ZDA, MWV, HDT, HDM, ROT, XDR, RPM, VHW, DPT, plus `!AIVDM` (AIS messages 1/2/3, 5, 18, 24A/B). Broadcasting is rate-limited to 1 sentence per second per stream (sentence type, split further by instance, wind reference, or AIS MMSI). Full spec: `docs/UDP_BROADCASTER_SPECS.md`.

### Web Interface
The application provides a REST API for programmatic access to trip data, vessel tracks, environmental metrics, and speed distributions. An HTML dashboard offers interactive visualization with Leaflet maps (OpenStreetMap tiles) for trip tracks and real-time AIS target monitoring.

- `/compass.html` — Compass Deviation page. Date range and minimum-speed filters; renders a polar chart with one radial segment per 10° heading sector, extending outward for positive mean deviation and inward for negative, sourced from `GET /api/compass_deviation`.

- `/bus-explorer.html` — Bus Explorer page. Lists the devices seen on the NMEA2000 bus (source, manufacturer/model, class, software version, last heard, whether the router uses the device) with a click-to-expand PGN list per device, plus red/amber warnings when the source filter drops data or a required PGN is missing; polls `GET /api/bus/devices` every 2 s. See `docs/SOURCE_FILTER.md`.

- `GET /api/twa_distribution` — query params `id` (trip id) or `start`/`end` (UTC datetime range); returns distance sailed (nautical miles) bucketed into 5° signed True Wind Angle buckets (-180..175, negative = port, positive = starboard), restricted to non-moored, non-motoring rows.
- `GET /api/compass_deviation` — query params `start`/`end` (required, UTC datetime range) and `min_speed_kn` (optional, default 5.0); returns, for all 36 ten-degree heading sectors (0..350), the sample count and mean signed circular diff between `average_heading_deg` and `cog_deg` (degrees, positive = compass reads high), restricted to non-moored rows at or above the speed threshold. Backs `compass.html`; see `docs/ev1-compass-deviation-investigation.md` for the diff formula and method.

Corrections to previously-recorded data (writable only when the server is not in read-only mode):
- `POST /api/correct_engine_status` — body `{trip_id, start_timestamp, end_timestamp, engine_on}`; overwrites `engine_on` for `vessel_status` rows in range and recomputes the trip's sailing/motoring aggregates.
- `POST /api/fix_mooring_status` — body `{start_timestamp, end_timestamp, is_moored}`; sets `is_moored` for `vessel_status` rows in range (clamped to the covering trip's window). When `is_moored` is `true`, also resamples the window down to the moored reporting cadence (`vessel_status.interval_moored_seconds`), collapsing dense underway-rate GPS jitter that would otherwise be double-counted as travelled distance. Recomputes the trip's aggregate totals and invalidates its `trip_legs_cache`/`heatmap_cache` entries. Returns `{trip_id, rows_matched, rows_after, resampled}`.

### Trip Synchronization
When `sync.enabled: true` and `sync.target_url` point to a trips_viewer instance, the boat can push its complete trip history to the viewer via `POST /api/sync/push`. The push is incremental (only trips updated since the last sync are transferred) and performs full reconciliation (trips deleted on the boat are deleted on the viewer). Trips marked "do not sync" (`trips.no_sync`, set from the trip card or `POST /api/trip_no_sync`) are left out of the push, so the viewer also deletes any copy it holds. Authentication uses a shared Bearer token (`sync.api_key`). The viewer's receive endpoint (`POST /api/sync/receive`) is always registered even in read-only mode. See `TRIPS_VIEWER.md` for configuration details.

## Logging
The logs are written on daily files in a folder configurable (default is the application folder).
It must report all the operations (database read/write operations, open and close of ports/sockets/database).
Every 60 seconds, it traces a report with the number of NMEA messages received (broken down by type, and whether or not they succeeded to parse), the number of records written in the database of each type, and the time sync status.
The output is expected to be in the console as well.

#### Periodic stats
Every 60 seconds, the following stats are to be reported:
1. Number of messages received and parsed successfully for each supported PGN (ignore not supported messages)
2. Number of messages failed to parse for each supported PGN (ignore unsupported PGN)
3. Number of records written for each type
4. Time synchronization status (last skew in milliseconds, and sync status)

## Rules

All code, AI or human generated, must follow these rules.

**Stack:**
- Backend is written in Rust; frontend is HTML and JavaScript
- Persistence is MySQL/MariaDB

**Naming:**
- Functions and modules: `snake_case` (e.g., `calculate_position_from_bearing`)
- Structs and types: `PascalCase` (e.g., `VesselStatusRecord`, `TripSummary`)
- Constants: `UPPER_CASE`
- NMEA2000 messages use their own units. Message structs expose accessors in the original units, with the unit explicit in the name (`get_angle_radians`), plus accessors in application units (`get_angle_degrees`)

**Time:**
- All timestamps are UTC (`SystemTime`, never local time)
- All durations are in **milliseconds** (`u64` or `Duration`)
- Never call `now()` (`SystemTime::now()`) except in a handler that generates an event: when an NMEA2000 message is received, `now()` timestamps that event. Functions invoked because of an event receive the timestamp as a parameter and never compute it internally

**Units (non-negotiable):**
- Position: decimal degrees (latitude/longitude), precision of 1 meter or better
- Speed: knots
- Distance: nautical miles
- Angles: decimal degrees, normalized to 0..360
- Temperature: Celsius
- Barometric pressure: Pascals (Pa)
- Humidity: percentage (0-100)

**Calculations:**
- Average angles by averaging `sin(angle)` and `cos(angle)`, then `atan2(avg_sin, avg_cos)`; never the arithmetic mean of the angles
- For other measures, prefer the median; fall back to the average only when the median is too expensive
- Distance and bearing between two positions: Haversine formula
- Magnetic ↔ true angle conversion: WMM 2025

**Configuration:**
- Configuration fields are read-only; any state under the application's control is read from and written to the database

## Agent Guidelines

### Overview
These guidelines are for AI agents (including GitHub Copilot) working on the NMEA2000 Router codebase. Follow these principles, and the [Rules](#rules) above, to maintain code quality, consistency, and architectural integrity.

Project layout, build and test commands, system names (local / boat / Railway), and the mandatory docs/install/deployment sync checklist live in [CLAUDE.md](CLAUDE.md). They apply to every agent, not only Claude.

### Database & Persistence

**Key Rules:**
- MySQL/MariaDB only; never hardcode connection strings in code
- Configuration is read-only; application state goes in database
- All database queries use parameterized queries (`params!` macro)
- Transactions required for multi-statement operations
- Use individual `exec_drop()` calls within transaction, not multi-statement SQL

### Testing Strategy

How to run tests, and the DB-test requirements (`#[ignore]`, `test_config.json`, `--test-threads=1`), are in [CLAUDE.md §Testing](CLAUDE.md#testing).

**Where tests live:**
- `src/db/test_helpers.rs` - Helper functions and utilities
- `src/db/test_examples.rs` - Example/integration tests
- `src/db/operations/test_data.rs` - Batch test data operations
- Inline tests in implementation files (with `#[cfg(test)]`)

**Use the Test Infrastructure:** (`src/db/test_helpers.rs`)
- `setup_db()` → Loads `test_config.json`, connects, and calls `reset_test_db()` (start every DB test with it)
- `add_test_trip()` → Insert test trip with realistic data
- `add_test_vessel_status()` → Add vessel status records
- `generate_track()` → Create track with waypoints
- `assert_approx_equal()` → Safe floating-point assertions (handles precision loss)

**Test Example:**
```rust
#[test]
#[ignore]
fn test_my_feature() {
    let db = setup_db();  // Auto-loads test_config.json, resets DB
    
    // Create test data
    let trip_id = add_test_trip(&db, "Test Trip".to_string(), 
        start_time, end_time, 10.5, 2.3, 3600000, 600000, 0)?;
    
    // Run tests
    let result = db.fetch_trip(trip_id)?;
    assert_eq!(result.description, "Test Trip");
}
```

### Common Patterns

**Error Handling:**
- Use `Result<T, Box<dyn Error>>` for fallible operations
- Chain errors with `.map_err()` for context
- Panic only in tests or truly fatal scenarios

**Type Conversions:**
```rust
// MySQL returns DECIMAL as Bytes, need to convert
match row.take::<mysql::Value, _>("field_name") {
    Some(mysql::Value::Float(f)) => f as f64,
    Some(mysql::Value::Double(d)) => d,
    Some(mysql::Value::Bytes(b)) => String::from_utf8(b)?.parse::<f64>()?,
    Some(mysql::Value::Int(i)) => i as f64,
    Some(mysql::Value::UInt(u)) => u as f64,
    None => return Err("Missing field"),
}
```

**Transactions:**
```rust
let mut tx = conn.start_transaction(mysql::TxOpts::default())?;
tx.exec_drop("SELECT @var := value", [])?;  // Session variables
tx.exec_drop("UPDATE table SET ...", params!{...})?;  // Multiple statements
tx.commit()?;  // Atomic
```

### Architecture Principles

1. **Layered Design:** 
   - Data layer (DB) → Business logic → REST API
   - Dependencies flow downward only

2. **State Management:**
   - Immutable configuration only in memory
   - All mutable state lives in database
   - Use in-memory caches sparingly (e.g., system_status for 0-latency access)

3. **Event-Driven:**
   - NMEA2000 messages trigger events
   - Event handlers generate timestamps
   - Business logic receives timestamps as parameters

4. **Separation of Concerns:**
   - Parsing (NMEA2000 decoding) separate from business logic
   - Database operations separate from queries
   - Web API thin layer over business logic

### Performance Considerations

- Minimize database round-trips; use transactions
- Batch operations when possible (`populate_multi_leg_trip`)
- Use indexes on frequently queried columns (timestamps, trip_id)
- Session variables in transactions to compute values server-side
- Median calculation is expensive; use only when justified

### Security

- No hardcoded credentials; use config files
- Parameterize all SQL queries
- Validate input ranges (e.g., latitude -90..90, longitude -180..180)
- No sensitive data in logs

### UI structure

**Layout & Styling:**
- Dark and bright themes managed by `shared-theme.js` (loaded in all pages)
- All pages share the same style - common classes must be in `shared.css`
- Use page-specific styles sparingly (inline `<style>` tags for page-only features)
- Pages are 1500px wide, centered with consistent margin/padding

**Page Structure:**
All pages must follow this hierarchical structure:
```html
<body>
    <div class="header-bar">
        <!-- Logo, title, navigation, theme toggle -->
    </div>
    <div class="level-1-container">
        <!-- Primary content section -->
    </div>
    <!-- Additional level-1-container divs as needed -->
</body>
```

**Header Bar (`.header-bar`):**
- Fixed max-width of 1500px, centered with `margin: 0 auto 20px auto`
- Left side: Branding image (`id="brandLogo"`) and application title
- Right side: Theme selector button (`id="themeBtn"`, class `theme-toggle`)
- Navigation links to other pages (optional, can be in title area)
- Avoid page-specific widgets in the header when possible

**Content Containers (`.level-1-container`):**
- Wraps all main content sections
- Provides consistent styling: background, border, border-radius, padding, box-shadow
- Automatically centers with max-width: 1500px
- Multiple containers can stack on a single page (e.g., heatmap + trips sections)

**Theme Management (`shared-theme.js`):**
- All pages must load `<script src="/shared-theme.js"></script>` in the `<head>`
- Global theme functions provided: `initializeTheme()`, `updateBrandLogo()`, `updateThemeButton()`, `baseToggleTheme()`
- Pages that need custom behavior when theme changes should override `toggleTheme()`:
  ```javascript
  const baseToggleTheme = toggleTheme;  // Save the base function
  function toggleTheme() {
      baseToggleTheme();  // Call the shared theme toggle
      // Add page-specific logic here
      // Example: reload charts, refresh heatmap, reload trip details, etc.
  }
  ```
- Call `initializeTheme()` on page load to restore user's theme preference
- Theme preference is persisted in `localStorage` with key `'theme'` (value: `'light'` or `'dark'`)

**Button & DOM ID Conventions:**
- Theme toggle button: `id="themeBtn"`, class `class="theme-toggle"`
- Brand logo: `id="brandLogo"` for dynamic SVG swapping on theme change
- Theme icon: `id="theme-icon"` displaying `◐` (light) or `◑` (dark)
- Theme text: `id="theme-text"` displaying `Dark` or `Light`

### Documentation

- Document non-obvious calculations (bearing, true wind conversions)
- Include units in variable names or comments (`speed_kn`, `distance_nm`)
- Link to specifications (WMM 2025, Haversine, NMEA2000 specs)
- Explain test data generation strategies

### Code Hygiene & Cleanup

**CRITICAL - Do NOT leave unused code behind:**
- If implementing a feature/refactor, complete it fully or revert it completely
- Never commit unused imports, abandoned modules, or partial implementations
- Never leave infrastructure (like importmaps, module scripts, component libraries) without using them
- If transitioning between approaches (e.g., plain HTML → Lit):
  - Either fully migrate and test the new approach
  - OR completely revert to the original and remove all intermediate code
- Remove all debugging console.log() statements before committing
- Clean up attempt branches: use `git stash` or create feature branches, don't merge partial work

**When Work is Incomplete:**
1. Create a feature branch (`git checkout -b feature/lit-refactor`)
2. Work fully to completion on that branch
3. Only merge to main when fully tested and working
4. If abandoning, use `git revert` to clean up, don't leave debris

### Cleanup Guidelines (Mandatory Process)

When removing an abandoned feature, tool, or approach, follow this exhaustive process to ensure nothing is left behind:

**Step 1: Search Comprehensively**
Before deleting anything, search for ALL references to the feature across the entire workspace:
```bash
# Replace "angular" with the feature name being removed
grep -r "angular\|Angular\|ng-trip\|frontend" \
  --include="*.md" --include="*.rs" --include="*.js" \
  --include="*.html" --include="*.json" --include="*.toml" \
  --include="*.lock" --include="*.xml" \
  . 2>/dev/null | grep -v ".git"
```

**Step 2: Categorize All Artifacts**
Systematically document every artifact found in the search:
- [ ] **Source code**: Directories, modules, files (e.g., `/frontend/src/`, `src/app/`)
- [ ] **Configuration**: Build configs, `Cargo.toml`, `package.json`, `tsconfig.json`, etc.
- [ ] **Tests**: Test files, test helpers, test data
- [ ] **Documentation**: README sections, design docs, migration guides (e.g., `docs/ANGULAR_MIGRATION_*.md`)
- [ ] **Static files**: HTML debug pages, CSS for feature, SVGs, assets
- [ ] **Build outputs**: `target/`, `dist/`, `node_modules/`, compiled artifacts
- [ ] **Debug statements**: `console.log()`, print statements, logging entries
- [ ] **Comments/docstrings**: Code comments referencing the feature
- [ ] **Dependencies**: Package lock files, version constraints in Cargo.toml
- [ ] **Database migrations**: If applicable, old migration files

**Step 3: Remove Everything**
Delete all artifacts identified in Step 1 and categorized in Step 2:
```bash
# Example cleanup for Angular migration
rm -rf /path/to/frontend/
rm /path/to/docs/ANGULAR_MIGRATION_*.md
rm /path/to/src/app/
rm -f /path/to/static/debug-angular.html
# ... remove all others
```

**Step 4: Verify Cleanup is Complete**
```bash
# Run the verification to ensure NO references remain
FEATURE="angular"
MATCHES=$(grep -r "$FEATURE" --include="*.md" --include="*.rs" --include="*.js" \
  --include="*.html" --include="*.json" --include="*.toml" . 2>/dev/null | grep -v ".git" | wc -l)

if [ $MATCHES -eq 0 ]; then
  echo "✓ Complete: No references to '$FEATURE' remain"
else
  echo "✗ Incomplete: Found $MATCHES references. Review and remove:"
  grep -r "$FEATURE" --include="*.md" --include="*.rs" --include="*.js" \
    --include="*.html" --include="*.json" . 2>/dev/null | grep -v ".git"
fi
```

**Step 5: Update Core Documentation**
- [ ] Update `README.md` if feature is mentioned
- [ ] Update Table of Contents in `AGENTS.md` if sections were added
- [ ] Update project status in relevant documentation

**Examples of Incomplete Cleanups (What NOT to do):**
- **Bad**: Deleted source code but left documentation → Search for "angular" still finds references
- **Bad**: Removed code but left `console.log()` debug statements → Code still has artifacts
- **Bad**: Removed `/frontend/` but left `/docs/ANGULAR_MIGRATION_*.md` → Confusing documentation remains
- **Bad**: Deleted files but kept build outputs → `/target/`, `/dist/` still contain old artifacts

**Rule of Thumb:**
If `grep -r "FEATURE_NAME"` returns zero results, cleanup is complete. If it returns any results, you're not done.

### When in Doubt

1. Check `AGENTS.md` (this file) for conventions
2. Look at similar existing code (patterns are established)
3. Run all tests with `cargo test -- --test-threads=1`
4. Consult project documentation files (README.md, DATABASE_TESTING.md, etc.)
