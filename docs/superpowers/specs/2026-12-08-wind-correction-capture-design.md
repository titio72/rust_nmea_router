# Wind Correction Capture — Design

**Date:** 2026-12-08
**Status:** approved, implemented
**Related:** firmware design `~/Documents/PlatformIO/Projects/n2k_wind/docs/superpowers/specs/2026-11-12-wind-correction-table-design.md` (PGN layouts, table semantics), `docs/wind-calibration-investigation.md`.

## Why

The masthead wind sensor (`n2k_wind`) now applies an upwash correction table to its output and broadcasts that table on N2K. The router must record which reports carry corrected wind and which table corrected them, so that the data collected can later be used, offline, to define the optimal correction table.

## Goals

1. Each `vessel_status` report records the `table_id` of the table that corrected its wind. NULL means the wind is uncorrected (raw). (Decided.)
2. Every correction table the sensor broadcasts is stored, but a new row is written only when the table changes.

## Non-goals

- Recovering raw wind in the router (the firmware spec's live inversion). Raw recovery happens offline in the analysis, from the stored averages and the stored tables. (Decided: approach A.)
- Storing STW. The report's average SOG is good enough for the offline analysis. (Decided.)
- Flagging `environmental_data` wind metrics. Only `vessel_status` reports, which the wind analysis uses, carry the flag. *(My call.)*
- Any UI or REST API. The analysis reads the DB directly.

## Approaches

- **A. Record the flag and the tables, then recover raw wind offline from the averages (chosen).** Least router work. Inverting an average isn't exact, but the user judged it good enough for fitting.
- **B. Invert each sample live in the router** and store raw AWA/AWS and the STW. More exact, more work (STW tracking, inversion, tag checks). Not chosen.
- Having the sensor also broadcast raw wind was dropped, because the firmware design already settled on a router-side contract.

## Design

### Decoding (nmea2k crate)

- **PGN 130306:** `WindData` gains `corrected: bool` and `correction_tag: Option<u8>`, taken from byte 7. Bit 3 is the corrected flag. Bits 4–7 are the low 4 bits of the `table_id`, present only when bit 3 is set. A missing byte 7 means not corrected (older firmware sends 0 there).
- **PGN 130900:** a new decoder for the proprietary fast-packet table broadcast, registered as fast-packet in `stream_reader.rs`. It accepts only manufacturer code 2046 with industry code 4, message type 1 and format version 1. It checks the CRC-32 (IEEE) over bytes 8 to the end against bytes 4–7, and drops and logs (at warn level) any message with a bad CRC. Decoded fields: `table_id`, `enabled`, and rows of TWS (0.1 kn), each with three anchors: angle (deg), dA (0.1°) and dS (0.1 kn).

### Per-report table id (vessel_monitor)

- Over each reporting period, count the wind samples (the ones that feed the apparent wind average) and the corrected ones among them.
- A report is corrected if more than half its samples were corrected (exactly half is not). (Decided.)
- `wind_correction_table_id` = the `table_id` of the current table, when the report is corrected. NULL otherwise, including periods with no wind samples. NULL means uncorrected. (Decided.)
- The current table is the last 130900 broadcast received. At startup it is seeded from the newest row of `wind_correction_table`, so a router restart doesn't lose it. *(My call.)*
- Before writing a corrected report, the router checks that the low 4 bits of the current `table_id` match the tag on the majority of the corrected samples. If they don't, the table changed while the router was down and no broadcast has arrived yet (at most 60 s). The report is still written with the current (previous) `table_id`, and a warning is logged. (Decided: the table is assumed not to have changed much, so the previous version is a better approximation than treating the samples as uncorrected. This affects at most a couple of 30 s reports.)
- The only case that still writes NULL for corrected wind is a router that has never received any table (empty history, no broadcast yet). That can happen only on the very first run after this change is deployed, for up to 60 s. A warning is logged.

### Table history

New table `wind_correction_table`:

| Column | Type | Notes |
|---|---|---|
| id | BIGINT AUTO_INCREMENT PK | |
| first_seen | DATETIME(3) | UTC time of the broadcast that introduced this version |
| table_id | INT UNSIGNED | CRC-32 from the broadcast. Indexed, not unique |
| enabled | BOOLEAN | |
| rows_json | JSON | `[{"tws_kn":10.0,"anchors":[{"angle_deg":40,"da_deg":-3.5,"ds_kn":0.0},…]},…]` |

- A row is inserted when a broadcast's `table_id` differs from the newest stored row's `table_id`. That includes switching back to an earlier table (A→B→A writes three rows), so the table holds a timeline of activations. The 60 s repeats of an unchanged table write nothing. *(My call.)*
- At startup, the last stored `table_id` is loaded, so restarting the router does not duplicate the current table.
- The insert goes through `with_db_retry` in `router_loop`, like status reports (a few writes per season). A failed insert is retried on the next 60 s broadcast. Table capture runs whenever system time is synchronized, independent of the tracking and metrics switches, so the current table is always known. *(My call.)*

### Schema and migration

- `vessel_status` gets one column: `wind_correction_table_id INT UNSIGNED NULL`. Existing rows stay NULL, which correctly reads as uncorrected, because they predate the table.
- New file `schema_migration_wind_correction.sql`, plus updates to `schema.sql`. The same `ALTER`/`CREATE IF NOT EXISTS` statements are added to the best-effort startup list in `db/connection.rs`, as for the earlier apparent-wind columns, so the boat migrates itself on deploy.

### Other vessel_status writers

- `mooring_fix` resampling: the bucket's `table_id` is the most frequent value among its rows, with NULL counted as a value, so a bucket that is mostly uncorrected stays NULL (same pattern as `mode_engine_on`).
- `import_export` (trip export/import, and the Railway sync built on it): the export carries each row's `wind_correction_table_id` (`wct`, omitted when NULL) and the table versions the trip uses (top-level `wct`: id, earliest `first_seen`, enabled, rows). The import restores the column and adds every table missing by `table_id`, leaving existing ones untouched. (Decided, revised after implementation.) Because imported tables can be older than local ones but get higher ids, the startup seed takes the newest table by `first_seen`, not by `id`. *(My call.)*
- `gap_fill`: synthesized rows leave the column NULL.

## Testing

- Decoder unit tests: 130306 byte 7 cases (old firmware 0x00, corrected with a tag, uncorrected); 130900 against golden bytes built from the firmware layout (empty table, full table, bad CRC, wrong manufacturer).
- Unit tests for the majority rule: all corrected, all uncorrected, exactly half, no samples, and a tag that doesn't match the current table.
- DB integration tests (`#[ignore]`): change detection (A, A, B, A writes three rows; a restart doesn't duplicate), startup seeding of the current table, new column written and read back.

## Docs to update

`AGENTS.md` (PGN list and data model), `docs/README_DATABASE.md`, `docs/APPLICATION_SPECS.md` if it lists PGNs, `DB_ANALYST.md` (what the new column means for analysis: NULL = raw).

## Left to the builder

Struct and module names, where the sample counters live in `vessel_monitor`, how the table-change event reaches the DB writer, and log wording.
