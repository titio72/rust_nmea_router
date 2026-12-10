# Wind Correction Capture Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Record, on each `vessel_status` report, which correction table (if any) corrected its wind, and store each distinct correction table the masthead sensor broadcasts, writing a new row only when the table changes.

**Architecture:** The `nmea2k` crate decodes the correction tag in PGN 130306 byte 7 and the proprietary PGN 130900 table broadcast. `VesselMonitor` reduces each period's samples to a majority tag. A new `WindCorrectionTracker` in `router_loop` keeps the current table (seeded from the DB at startup), persists table changes, and turns each report's tag into a `table_id`, which goes into a new `vessel_status` column.

**Tech Stack:** Rust, `nmea2k` workspace crate, MariaDB via the `mysql` crate, `crc32fast` (already in `Cargo.lock`), `serde_json`.

**Spec:** `docs/superpowers/specs/2026-12-08-wind-correction-capture-design.md`. Wire format: `~/Documents/PlatformIO/Projects/n2k_wind/src/CorrectionProtocol.h` and `test/vectors/wind_correction_v1.json`.

## Global Constraints

- **No `git commit`, `git add` or `git push`** (CLAUDE.md git rules). Tasks end with a test run, not a commit.
- PGN 130900 payload (little-endian): bytes 0–1 = manufacturer code (11 bits) | reserved (2 bits) | industry code (3 bits); accept only manufacturer **2046**, industry **4**. Byte 2 = message type **1**, byte 3 = format version **1**, bytes 4–7 = `table_id`, byte 8 = enabled, byte 9 = row count N (**0–10**), then 17·N bytes of rows: TWS `u16` × 0.1 kn, then 3 × [angle `u8` deg, dA `i16` × 0.1°, dS `i16` × 0.1 kn].
- `table_id` = CRC-32 IEEE (`crc32fast::hash`) over bytes 8..end. A bad CRC is dropped with a `warn!`.
- PGN 130306 byte 7: bit 3 (`0x08`) = corrected; bits 4–7 = `table_id & 0x0F`. A missing byte 7 or bit 3 clear means uncorrected.
- A report is corrected when **more than half** its wind samples were corrected; exactly half is not.
- `vessel_status.wind_correction_table_id INT UNSIGNED NULL`: NULL = uncorrected.
- On a tag mismatch, still use the current (previous) `table_id` and `warn!`. Use NULL (and `warn!`) only when no table has ever been seen.
- Units in names (`_kn`, `_deg`); never call `Instant::now()` in business logic; UTC from `dirty_instant_to_systemtime(now)`.
- DB tests are `#[ignore]` and start with `setup_db()`; run them with `--test-threads=1`.

## Review Focus

1. **A different manufacturer's device sends PGN 130900** (the number sits in the shared proprietary range). It must be ignored and never stored. Test `rejects_other_manufacturer` (Task 2).
2. **A truncated or oversized 130900** (length ≠ 10 + 17·N, or N > 10) must decode to `None`, never panic. Tests `rejects_length_mismatch` and `rejects_too_many_rows` (Task 2).
3. **The router restarts while the sensor keeps its table.** No duplicate history row, and reports carry the id straight away. Test `seeded_tracker_does_not_restore_same_table` (Task 4).
4. **The DB is briefly down when a table changes.** The table must be retried on the next broadcast, not lost. Test `unstored_table_is_offered_again` (Task 4).
5. **Tracking is switched off while the table changes.** The table must still be captured, because table handling sits outside the `tracking_enabled` check (Task 6, Step 1; verify by reading the diff).

---

### Task 1: Decode the correction tag in PGN 130306

**Files:**
- Modify: `nmea2k/src/pgns/pgn130306.rs`

**Interfaces:**
- Produces: `WindData.correction_tag: Option<u8>`, which is `Some(byte7 >> 4)` when `byte7 & 0x08 != 0`, else `None`. `WindData::new_apparent` sets `None`.

- [ ] **Step 1: Write the failing tests** in the module's `tests`:

```rust
#[test]
fn correction_tag_set_when_corrected() {
    let d = [0x00, 0xB4, 0x01, 0xAC, 0x58, 0x02, 0x64, 0xE8];
    assert_eq!(WindData::from_bytes(&d).unwrap().correction_tag, Some(0x0E));
}
#[test]
fn correction_tag_none_for_old_firmware_and_uncorrected() {
    for d in [
        [0x00, 0xB4, 0x01, 0xAC, 0x58, 0x02, 0x64, 0x00], // old firmware: byte 7 = 0
        [0x00, 0xB4, 0x01, 0xAC, 0x58, 0x02, 0xFF, 0xF0], // bit 3 clear: tag bits ignored
    ] {
        assert_eq!(WindData::from_bytes(&d).unwrap().correction_tag, None);
    }
    let short = [0x00, 0xB4, 0x01, 0xAC, 0x58, 0x02];
    assert_eq!(WindData::from_bytes(&short).unwrap().correction_tag, None);
}
```

- [ ] **Step 2: Run** `cargo test -p nmea2k pgn130306`. Expected: compile error, because there is no field `correction_tag`.
- [ ] **Step 3: Add the field** and decode it in `from_bytes`. Fix every other `WindData { .. }` literal that the compiler flags.
- [ ] **Step 4: Run** `cargo test -p nmea2k pgn130306`. Expected: PASS.

---

### Task 2: Decode PGN 130900 (correction table)

Follow the `add-pgn` skill for the mechanics: file, `mod.rs` export, `N2kMessage` variant, `from_pgn` arm and any `Display`/name match the compiler flags.

**Files:**
- Create: `nmea2k/src/pgns/pgn130900.rs`
- Modify: `nmea2k/src/pgns/mod.rs`, `nmea2k/src/pgns/message.rs`, `nmea2k/src/stream_reader.rs` (add `130900` to `is_fast_packet_pgn`), `nmea2k/Cargo.toml` (add `crc32fast = "1"`)

**Interfaces:**
- Produces (exported from `nmea2k::pgns`):
  ```rust
  pub struct WindCorrectionTable { pub table_id: u32, pub enabled: bool, pub rows: Vec<CorrectionRow> }
  pub struct CorrectionRow { pub tws_kn: f64, pub anchors: [CorrectionAnchor; 3] }
  pub struct CorrectionAnchor { pub angle_deg: u8, pub da_deg: f64, pub ds_kn: f64 }
  impl WindCorrectionTable { pub fn from_bytes(data: &[u8]) -> Option<Self> }
  ```
  All derive `Debug, Clone, PartialEq`. Plus `N2kMessage::WindCorrectionTable(WindCorrectionTable)`. `table_id` is the value read from bytes 4–7, after checking that it equals the CRC.

- [ ] **Step 1: Write the failing tests** in `pgn130900.rs`. `GOLDEN` is the `payload_hex` from the firmware vectors file: `FE9F0101DEA1305301023C002DC4FF00005FD8FF000096ECFF0000640028DDFF00005FF6FF00009614000500`.

```rust
#[test] fn decodes_golden_table() {
    let t = WindCorrectionTable::from_bytes(&golden()).unwrap();
    assert_eq!(t.table_id, 0x5330A1DE);
    assert!(t.enabled);
    assert_eq!(t.rows.len(), 2);
    assert_eq!(t.rows[0].tws_kn, 6.0);
    assert_eq!(t.rows[0].anchors[0], CorrectionAnchor { angle_deg: 45, da_deg: -6.0, ds_kn: 0.0 });
    assert_eq!(t.rows[1].tws_kn, 10.0);
    assert_eq!(t.rows[1].anchors[2], CorrectionAnchor { angle_deg: 150, da_deg: 2.0, ds_kn: 0.5 });
}
#[test] fn rejects_bad_crc() { let mut b = golden(); b[12] ^= 0x01; assert!(WindCorrectionTable::from_bytes(&b).is_none()); }
#[test] fn rejects_other_manufacturer() { let mut b = golden(); b[0] = 0x7D; /* mfr 2045 */ assert!(WindCorrectionTable::from_bytes(&b).is_none()); }
#[test] fn rejects_wrong_type_or_version() { for i in [2, 3] { let mut b = golden(); b[i] = 2; assert!(WindCorrectionTable::from_bytes(&b).is_none()); } }
#[test] fn rejects_length_mismatch() { let b = golden(); assert!(WindCorrectionTable::from_bytes(&b[..b.len() - 1]).is_none()); assert!(WindCorrectionTable::from_bytes(&b[..9]).is_none()); }
#[test] fn rejects_too_many_rows() { /* header + enabled=1, N=11, 187 zero bytes, valid CRC (crc32fast::hash over bytes 8..) */ assert!(...is_none()); }
#[test] fn decodes_empty_disabled_table() { /* header + [0x00, 0x00] with valid CRC */ let t = ...unwrap(); assert!(!t.enabled); assert!(t.rows.is_empty()); }
```

Also, in `stream_reader.rs` tests: `assert!(is_fast_packet_pgn(130900));`.

- [ ] **Step 2: Run** `cargo test -p nmea2k pgn130900`. Expected: compile error, because the module doesn't exist yet.
- [ ] **Step 3: Implement** `from_bytes` as follows. Check the length is at least 10. Decode the header `u16`: `& 0x7FF` = manufacturer, `>> 13` = industry. Check type and version. Check N ≤ 10 and `len == 10 + 17 * N`. Check `crc32fast::hash(&data[8..]) == u32 at [4..8]`, logging `tracing::warn!` with both values on mismatch. Then decode the rows.
- [ ] **Step 4: Run** `cargo test -p nmea2k`. Expected: all PASS.

---

### Task 3: Majority tag per report in VesselMonitor

**Files:**
- Create: `src/wind_correction.rs` (register `mod wind_correction;` in `src/main.rs`, and in `src/lib.rs` if the crate has one)
- Modify: `src/utilities.rs` (TimedQueue), `src/vessel_monitor.rs`

**Interfaces:**
- Consumes: `WindData.correction_tag` (Task 1).
- Produces:
  - `TimedQueue<T: Copy>`: `values_between(from, to) -> Vec<T>` (moved from the `f64` impl to a generic `impl<T: Copy>`, same `(from, to]` semantics) and new `values_since(time_window: Duration, now: Instant) -> Vec<T>` (samples with `timestamp >= now - time_window`, the same boundary as `get_average`).
  - `pub fn majority_correction_tag(tags: &[Option<u8>]) -> Option<u8>` in `src/wind_correction.rs`. It returns `None` when `corrected * 2 <= tags.len()` (this covers empty input). Otherwise it returns the most frequent tag among the corrected samples, with ties broken by the latest sample.
  - `VesselStatus.wind_correction_tag: Option<u8>` and `VesselStatus.wind_correction_table_id: Option<u32>`. The monitor fills the tag and always sets the table id to `None`; Task 6 resolves it.

- [ ] **Step 1: Write the failing tests.** In `wind_correction.rs`:

```rust
#[test] fn majority_rule() {
    let e = Some(0x0E);
    assert_eq!(majority_correction_tag(&[]), None);
    assert_eq!(majority_correction_tag(&[e, e, e, None, None]), Some(0x0E));
    assert_eq!(majority_correction_tag(&[e, e, None, None]), None);          // exactly half
    assert_eq!(majority_correction_tag(&[None, None, None]), None);
    assert_eq!(majority_correction_tag(&[Some(1), Some(2), Some(2)]), Some(2));
    assert_eq!(majority_correction_tag(&[Some(2), Some(1)]), Some(1));      // tie → latest
}
```

In `vessel_monitor.rs` tests, add `test_report_carries_majority_correction_tag`. Follow the pattern of `test_apparent_wind_recorded_without_boat_speed`, building `WindData` via `from_bytes` with byte 7 = `0xE8` (corrected) or `0x00`. Feed 3 corrected and 2 uncorrected samples, generate the report, and assert `wind_correction_tag == Some(0x0E)` and `wind_correction_table_id == None`. Then do a second run with 2 and 2 and assert `None`.

- [ ] **Step 2: Run** `cargo test majority` and `cargo test correction_tag`. Expected: compile errors.
- [ ] **Step 3: Implement.** Add a `wind_correction_tags: TimedQueue<Option<u8>>` field to `VesselMonitor`, with the same window as the other queues. Push into it in `process_wind`, after the apparent-reference check, next to `apparent_wind_speeds`. In `generate_status` use `values_since(self.status_report_period, now)`, and in `status_for_interval` use `values_between(from, until)`. Each feeds `majority_correction_tag`.
- [ ] **Step 4: Run** `cargo test`. Expected: all PASS.

---

### Task 4: WindCorrectionTracker

**Files:**
- Modify: `src/wind_correction.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct WindCorrectionTracker { /* current: Option<u32>, last_stored: Option<u32> */ }
  impl WindCorrectionTracker {
      pub fn new(last_stored: Option<u32>) -> Self;           // current = last_stored
      pub fn observe(&mut self, table_id: u32) -> bool;        // sets current; true when table_id != last_stored (needs storing)
      pub fn mark_stored(&mut self, table_id: u32);
      pub fn resolve(&self, tag: Option<u8>) -> Option<u32>;
  }
  pub fn correction_rows_json(table: &nmea2k::pgns::WindCorrectionTable) -> String;
  ```
  `resolve`: `None` → `None`. `Some(tag)` with a current table → `Some(current)`, logging a `warn!` if `(current & 0x0F) as u8 != tag`. `Some(_)` with no current table → `None`, with a `warn!`.
  `correction_rows_json` uses `serde_json`: `[{"tws_kn":6.0,"anchors":[{"angle_deg":45,"da_deg":-6.0,"ds_kn":0.0},...]},...]`.

- [ ] **Step 1: Write the failing tests:**

```rust
const A: u32 = 0x5330A1DE; const B: u32 = 0x41D912FF;
#[test] fn first_table_is_stored_once() { let mut t = WindCorrectionTracker::new(None); assert!(t.observe(A)); t.mark_stored(A); assert!(!t.observe(A)); }
#[test] fn switching_back_stores_again() { let mut t = WindCorrectionTracker::new(None);
    for id in [A, B, A] { assert!(t.observe(id)); t.mark_stored(id); } }
#[test] fn seeded_tracker_does_not_restore_same_table() { let mut t = WindCorrectionTracker::new(Some(A));
    assert_eq!(t.resolve(Some(0x0E)), Some(A)); assert!(!t.observe(A)); }
#[test] fn unstored_table_is_offered_again() { let mut t = WindCorrectionTracker::new(None); assert!(t.observe(A)); assert!(t.observe(A)); }
#[test] fn resolve_rules() { let mut t = WindCorrectionTracker::new(None);
    assert_eq!(t.resolve(Some(0x0E)), None);   // no table ever seen
    t.observe(A);
    assert_eq!(t.resolve(None), None);
    assert_eq!(t.resolve(Some(0x0E)), Some(A));
    assert_eq!(t.resolve(Some(0x03)), Some(A)); // mismatch → previous table
}
#[test] fn rows_json_shape() { /* golden table from Task 2's bytes */
    let v: serde_json::Value = serde_json::from_str(&correction_rows_json(&t)).unwrap();
    assert_eq!(v[1]["anchors"][2], serde_json::json!({"angle_deg":150,"da_deg":2.0,"ds_kn":0.5}));
    assert_eq!(v[0]["tws_kn"], 6.0); }
```

The `golden()` bytes are needed in both crates. Copy them into a test-only `const` here, rather than exporting test helpers from `nmea2k`.

- [ ] **Step 2: Run** `cargo test wind_correction`. Expected: compile errors.
- [ ] **Step 3: Implement** the struct and functions.
- [ ] **Step 4: Run** `cargo test wind_correction`. Expected: PASS.

---

### Task 5: Schema and DB operations

**Files:**
- Modify: `schema.sql`, `src/db/connection.rs` (best-effort startup list), `src/db/types.rs`, `src/db/operations/vessel_status.rs`, `src/db/operations/mod.rs`, `src/db/test_helpers.rs` (`reset_test_db`), and every `VesselStatusOperation { .. }` literal the compiler flags (`vessel_status_handler.rs`, `gap_filler/`, `db/operations/gap_fill.rs`, tests). These set the new field to `None`, except the handler (below).
- Create: `schema_migration_wind_correction.sql`, `src/db/operations/wind_correction.rs`

**Interfaces:**
- Consumes: `WindCorrectionTable` (Task 2), `correction_rows_json` (Task 4), `VesselStatus.wind_correction_table_id` (Task 3).
- Produces:
  - `VesselStatusOperation.wind_correction_table_id: Option<u32>`, written by `insert_status_and_trip` as `:wind_correction_table_id`. `generate_vessel_status_operation` copies it from `VesselStatus`.
  - `VesselDatabase::insert_wind_correction_table(&self, table: &WindCorrectionTable, first_seen: chrono::DateTime<chrono::Utc>) -> Result<(), Box<dyn Error>>`
  - `VesselDatabase::get_last_wind_correction_table_id(&self) -> Result<Option<u32>, Box<dyn Error>>` (the newest row by `id`).

DDL. The same statements go in `schema.sql` (the column inside `CREATE TABLE vessel_status`, the table as a new section), in the migration file, and in the `connection.rs` best-effort list (the `ALTER` and the `CREATE TABLE IF NOT EXISTS`):

```sql
ALTER TABLE vessel_status ADD COLUMN wind_correction_table_id INT UNSIGNED NULL COMMENT 'table_id (CRC-32) of the wind correction table that corrected this report''s wind; NULL = uncorrected (raw)';
CREATE TABLE IF NOT EXISTS wind_correction_table (
    id BIGINT AUTO_INCREMENT PRIMARY KEY,
    first_seen DATETIME(3) NOT NULL COMMENT 'UTC time of the broadcast that introduced this version',
    table_id INT UNSIGNED NOT NULL COMMENT 'CRC-32 from PGN 130900',
    enabled BOOLEAN NOT NULL,
    rows_json JSON NOT NULL COMMENT '[{tws_kn, anchors:[{angle_deg, da_deg, ds_kn} x3]}]',
    INDEX idx_table_id (table_id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci
COMMENT='History of masthead wind correction tables; one row per change';
```

- [ ] **Step 1: Write the failing tests.** In `vessel_status_handler.rs`: `operation_copies_wind_correction_table_id` (a status with `Some(0x5330A1DE)` → the op has the same value). In `db/operations/wind_correction.rs`, add `#[ignore]` DB tests:
  - `last_table_id_empty_then_newest`: `None` on an empty table. After inserting A, B, A, the result is `Some(A)` and `SELECT COUNT(*)` = 3.
  - `stored_rows_json_round_trips`: after inserting the golden table, `JSON_EXTRACT(rows_json, '$[1].anchors[2].ds_kn')` = 0.5.

  In `db/operations/vessel_status.rs`, add `#[ignore]` `status_writes_wind_correction_table_id`: insert an op with `Some(A)` and read the column back as `Some(A)`.
- [ ] **Step 2: Run** `cargo test vessel_status_handler` (expected: compile error), then `cargo test wind_correction -- --ignored --test-threads=1` (expected: FAIL/compile error).
- [ ] **Step 3: Implement.** Apply the DDL to the local test DB through the `connection.rs` startup path (`VesselDatabase::new` runs it). Add `TRUNCATE TABLE wind_correction_table` to `reset_test_db`.
- [ ] **Step 4: Run** `cargo test` and `cargo test -- --include-ignored --test-threads=1`. Expected: all PASS.

---

### Task 6: Wire into RouterLoop

**Files:**
- Modify: `src/router_loop.rs`

**Interfaces:**
- Consumes: everything above.

- [ ] **Step 1: Implement.**
  - Add a `wind_correction: WindCorrectionTracker` field. Seed it in `RouterLoop::new` from `read_db(&vessel_db).get_last_wind_correction_table_id()`; on error, `warn!` and use `None`.
  - In `process_n2k_message`, inside the `Synchronized` branch and **before** the tracking/auto-on checks, handle `N2kMessage::WindCorrectionTable(t)` with a new `handle_wind_correction_table(&mut self, t, now)`. It calls `observe`. When that returns true, it inserts through `with_db_retry(.., "wind correction table write", ..)` with `first_seen = DateTime::<Utc>::from(dirty_instant_to_systemtime(now))`. On success it calls `mark_stored` and logs `info!` with `table_id` (as `{:08X}`), `enabled` and the row count.
  - Before `write_until_failure`, set each report's `wind_correction_table_id = self.wind_correction.resolve(report.wind_correction_tag)`.
- [ ] **Step 2: Run** `cargo build --release && cargo test && cargo clippy --all-targets`. Expected: no errors and no new warnings.
- [ ] **Step 3: Run** `cargo check --workspace --all-targets --target aarch64-unknown-linux-gnu`, if the cross toolchain is present. Expected: OK. Skip if the toolchain is absent, and say so in the summary.

---

### Task 7: Mooring fix resampling

**Files:**
- Modify: `src/db/operations/mooring_fix.rs`

**Interfaces:**
- Produces: `RawSample.wind_correction_table_id: Option<u32>`, read in the SELECT and written in the INSERT. `fn mode_wind_correction_table_id(bucket: &[&RawSample]) -> Option<u32>` returns the most frequent value **counting `None` as a value**, with ties broken by the most recent sample (same as `mode_engine_on`).

- [ ] **Step 1: Write the failing test** `mode_wind_correction_table_id_counts_null`. A bucket of `[Some(A), None, None]` → `None`. `[Some(A), Some(A), None]` → `Some(A)`. `[None, Some(A)]` → `Some(A)` (tie → latest). Update the `sample(..)` test helper to set `None`.
- [ ] **Step 2: Run** `cargo test mooring_fix`. Expected: compile error.
- [ ] **Step 3: Implement** the function, and use it in `resample_buckets` for the new column.
- [ ] **Step 4: Run** `cargo test mooring_fix` and `cargo test mooring_fix -- --ignored --test-threads=1`. Expected: PASS.

---

### Task 8: Docs

**Files:**
- Modify: `AGENTS.md` (supported-PGN lists near lines 81 and 144, and the wind paragraph near line 166: byte 7 tag, PGN 130900, the report column, table history), `DB_ANALYST.md` (the new column, NULL = raw, how to join `vessel_status.wind_correction_table_id` to the newest `wind_correction_table` row with that `table_id` and `first_seen <=` report time), `docs/README_DATABASE.md` (the new table and column), `README.md` (only if it lists PGNs: `grep -n 130306 README.md`), `docs/SOURCE_FILTER.md` (one line: map 130900 to the same source as 130306 if a filter is set for wind).

- [ ] **Step 1: Edit the docs.** Also mark the spec's status as "approved, implemented".
- [ ] **Step 2: Final verification:** `cargo test && cargo test -- --include-ignored --test-threads=1`. Expected: all PASS. List the CLAUDE.md sync-table rows that applied: schema change → `schema_migration_wind_correction.sql` + `schema.sql`, applied automatically on boat startup by the `connection.rs` best-effort list; docs. And the ones that did not: no config, libs, binaries or install paths.
