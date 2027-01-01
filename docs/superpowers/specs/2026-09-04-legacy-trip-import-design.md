# Legacy Trip Import — Design

> **Revised 2026-12-31** after checking the plan against the data: clock offset
> per trip, pressure units, cleaning of meteo rows, fixed trip UUIDs. The
> pre-2020 `environmental_data` rows that the live database already held (with
> unshifted local timestamps) were deleted before the import.

## Background

`nmearouter` (MariaDB, localhost, credentials `nmearouter`/`nmearouter`) is the
predecessor system to this project. Investigation confirmed:

- `nmearouter.vessel_status` and the live `nmea_router.vessel_status` are the
  **same data** from 2020-01-03 onward (identical per-year row counts through
  2025, and live `trips.id=2` starts at `2020-01-03 07:43:03`, the same as
  `nmearouter`'s `2020-01-03 07:43:03` local time exactly). `nmearouter` stops
  being written on `2026-02-07`; live `nmea_router` picks up seamlessly from
  there. So `nmearouter` was cut over into what is now the production
  database at some point, and everything from 2020-01-03 onward is already
  present live — **it must not be re-imported.**
- The only genuinely missing data is the **pre-2020 legacy window**:
  `2016-08-14 09:52:52` (local) → `2020-01-03 07:43:03` (local), stored in
  `nmearouter`'s old-style tables (`trip`, `track`, `meteo`), which predate
  the `vessel_status`-shaped table.
- The boundary is clean: zero legacy `trip` rows straddle the cutover
  (`toTS <= cutover` for exactly 106 of the 231 legacy trips; the rest are
  already covered live).

## Source schema (`nmearouter`, legacy tables only)

```
trip  (106 rows in scope)
  id, description, fromTS, toTS (local time), dist, distSail, distMotor
  — distSail/distMotor NULL on 106 of 231 rows; not trustworthy as a source
    of truth for aggregates.

track (151,260 rows in scope)
  lat, lon, TS (local time), id, anchor (0/1), dTime (seconds since
  previous row — same semantics as vessel_status.total_time_ms),
  dist (nm, since previous row), speed (avg kn), maxSpeed (kn),
  engine (0/1/2, same encoding as engine_on)
  — no wind, COG, or heading columns.

meteo (831,715 rows in scope)
  type (3-char code), TS (local time), vMin, v (avg), vMax, metric_id (1-7,
  identical numbering to environmental_data.metric_id), unit
  — metric_id 5 = TWS (true wind speed, kn), 6 = TWD (true wind DIRECTION,
    compass-referenced — see below, this is NOT the same quantity as
    vessel_status.average_wind_angle_deg).
```

## Target: reuse `VesselDatabase::import_trip`

`src/db/operations/import_export.rs:286` already does everything hard:
UUID-based dedup, transactional insert of one trip + its `vessel_status` +
`environmental_data` rows, full aggregate recompute (including the
upwind/reaching/running point-of-sail split) via `recalculate_and_update_trip`,
and heatmap-cache invalidation. It is already unit-tested
(`test_import_trip_computes_point_of_sail`).

The import tool's only job is **ETL**: for each of the 106 legacy trips,
build the same JSON shape `export_trip_to_string` produces
(`{trip: {...}, vs: [...], em: [...]}`) from the legacy tables, then call
`import_trip()`.

## Field-by-field translation

### Timestamps
Legacy timestamps are local time. The clock offset was measured by fitting the
recorded pressure against ERA5 hourly pressure (true UTC):

- It showed Europe/Rome time (UTC+1 winter, UTC+2 summer) until October 2019.
- A DST change was only picked up **between trips**: in the trips crossing a DST
  night (86 and 123) the clock runs straight through it. Converting each row by
  Rome time would give trip 86 repeated and backward timestamps.
- The change of 2019-10-27 was never applied: trips from then on are at UTC+2.
  (The already live 2020 to early 2022 trips were copied from this clock without
  conversion and are still about 2 h ahead of UTC. Not addressed here.)

So each trip gets **one offset**: Rome time at the trip's start, or UTC+2 for
trips starting on or after 2019-10-27.

### `vessel_status` rows, one per `track` row
| Field | Source |
|---|---|
| `ts` | `track.TS`, converted to UTC |
| `lat` / `lon` | `track.lat` / `track.lon` |
| `sog` / `sog_max` | `track.speed` / `track.maxSpeed` (already kn) |
| `moor` | `track.anchor != 0` |
| `eng` | `track.engine` (already 0/1/2) |
| `dist` | `track.dist` (already nm) |
| `dur` | `track.dTime * 1000` (already "since previous row", matches `total_time_ms` semantics) |

### Course / heading — synthesized from consecutive positions
`track` carries no COG or heading. Confirmed via the 2020-2026 overlap
window that this boat has **never** had a real compass heading sensor:
`nmearouter.vessel_status.cog_deg == average_heading_deg` on every sampled
row. The project's own `gap_filler/synthesizer.rs` already implements this
exact synthesis for a different missing-data scenario — reuse the same
building block:

- **Underway rows** (`anchor = 0`; `NULL` if the position did not change): `cog_deg = haversine_heading(prev_point,
  this_point)` (existing `utilities::haversine_heading`, already used by
  `gap_filler`); `average_heading_deg = cog_deg`.
- **Moored rows** (`anchor = 1`): both `cog_deg` and `average_heading_deg` =
  `NULL`. (Decision: matches `nmearouter`'s own historical data exactly —
  every moored sample checked has `cog_deg = NULL`. This diverges from
  `gap_filler/synthesizer.rs`'s carry-forward-while-moored convention, which
  was rejected in favor of fidelity to what the historical data actually
  contains, per user decision 2026-09-04.)

### Wind — `average_wind_speed_kn` joined, `average_wind_angle_deg` derived
`meteo.TWD` (metric_id 6) is an **absolute**, compass-referenced True Wind
Direction — not the boat-relative TWA that `vessel_status.average_wind_angle_deg`
actually stores (confirmed against `calculate_true_wind` in
`utilities.rs:27`, which operates on boat-relative angles throughout).
Empirically verified across the overlap window, holding to 2-3 decimal
places on every sampled row:

```
TWD = (average_wind_angle_deg + cog_deg) mod 360
  ⇒ average_wind_angle_deg = (TWD − cog_deg) mod 360
```

- `average_wind_speed_kn`: nearest `meteo` TWS (metric_id 5) reading to the
  track row's timestamp, only if within the track row's own `dTime` window;
  (at least 60 s, at most 30 min); otherwise `NULL`. No heading dependency — works moored or underway.
- `average_wind_angle_deg`: only computable where `cog_deg` is known, i.e.
  **underway rows only**; nearest TWD (metric_id 6) reading within the same
  bound, combined with the just-derived `cog_deg`. `NULL` while moored — an
  anchored boat swings freely, so a boat-relative wind angle isn't a
  meaningful quantity there anyway, consistent with `cog_deg` also being
  unknown.

### `environmental_data` rows, from the `meteo` rows
`metric_id` numbering is identical between `meteo` and `environmental_data`;
`value_avg/max/min` = `v/vMax/vMin`; `unit` copied. Metric 7 (roll) was not
recorded before 2020. Exceptions:

- **Pressure** is stored in hPa (although `unit` says `Pa`): multiplied by 100.
  Readings outside 900-1100 hPa are dropped, and such a min/max becomes `NULL`.
- **Cabin temperature and humidity** readings that are entirely zero come from an
  absent sensor and are dropped (57,158 rows).
- **Duplicates** on (timestamp, metric) are dropped, keeping the first:
  `environmental_data` has a unique key on them.

### Trip JSON
`desc` = `trip.description` (fallback `"Trip {id}"` if NULL); `start`/`end`
= converted UTC bounds; `uuid` fixed per legacy trip id, so
importing again replaces the trip instead of duplicating it;
`dist_sail`/`dist_motor`/`t_sail`/`t_motor`/`t_moor` sent as `0` placeholders
— `import_trip` recomputes the real values from the inserted `vs[]` rows
whenever any exist, so the legacy `trip.dist*` columns (incomplete on 106 of
231 rows) are never trusted as a source of truth.

## Implementation shape

New standalone binary `src/bin/import_legacy_trips.rs`, following the
`gap_filler.rs` pattern (`#[path]` module includes, `Config::load_for_context`,
`--dry-run`, `--config`):

1. Two DB connections: a raw `mysql::Pool` (read-only) against `nmearouter`,
   and `VesselDatabase::new()` against the target `nmea_router`.
2. For each of the 106 legacy `trip` rows (`toTS <= 2020-01-03 07:43:03`
   local): build the ETL'd JSON per the mapping above, call
   `db.import_trip(&json, false)`.
3. `--dry-run`: report per-trip counts (track rows, meteo rows, wind-join
   hit rate) without writing.
4. Flag (don't silently insert) any trip whose window yields zero `track`
   rows.

## Safety / operational plan

- Take a `mysqldump` backup of `nmea_router` first (per `DB_ANALYST.md`'s
  >1000-row rule — this is about 720k rows across the run).
- Dry-run first, review the report.
- After a live run: verify `COUNT(*)` / `MIN`/`MAX(timestamp)` per newly
  imported trip against the legacy `track`/`meteo` window it was sourced
  from, and spot-check total distance against the old `trip.dist` value as a
  sanity bound (not a source of truth).

- The sync deletes trips on the receiving side that the sender lacks. Local pushes
  to Railway, but the import marks its trips "do not sync" (`trips.no_sync`), so
  they stay on local and never reach Railway
  (see 2026-12-31-trip-no-sync-design.md).

## Known limits of the imported data

- `engine` is 2 (unknown) on every legacy row, so all distance counts as sailed.
- 47 of the 106 trips have no wind angle: no wind direction was recorded.

## Explicitly out of scope

- Re-importing anything from 2020-01-03 onward (already live).
- Trusting `trip.dist`/`distSail`/`distMotor` for aggregates.
- Any attempt to recover a real compass heading — none ever existed for this
  boat.
