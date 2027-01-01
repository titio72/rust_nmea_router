# "Do not sync" mark on trips: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let any trip be marked "do not sync", so that it is never pushed to Railway, and mark the 106 pre-2020 trips on local.

**Architecture:** A `trips.no_sync` column. The push builds its manifest from a query that leaves marked trips out; the receiving side already deletes whatever the manifest lacks, so it does not change. A REST endpoint and a trip-card button set the mark, and imports preserve it.

**Tech Stack:** Rust (mysql, axum, serde_json), MariaDB, plain JS web components.

**Spec:** `docs/superpowers/specs/2026-12-31-trip-no-sync-design.md`

## Global Constraints

- No `git add`, `git commit` or `git push`: the user commits. Tasks end with passing tests, not a commit.
- `src/legacy_import/*`, `src/bin/import_legacy_trips.rs`, `Cargo.toml`, `CLAUDE.md` and `docs/ARCHITECTURE.md` hold the user's uncommitted work: make only the edits listed here, and never revert or restore those files.
- Read `DB_ANALYST.md` in full before starting.
- In-place writes to `trips` go through `exec_trip_update`, which bumps `version`.
- No real (non-dry-run) sync from local until Task 5 has marked the 106 trips.
- DB tests are `#[ignore]`, use `setup_db()`, and run with `--test-threads=1` against the database in `test_config.json`.
- "Remote" in new docs means the boat; call the sync target Railway or the trips viewer.

## Review Focus

- A trip marked after it was already synced: Railway drops it at the next sync, and the preview says so (Task 2).
- A trip marked, then unmarked: it is uploaded again (Task 2).
- A marked trip re-imported from a file without the mark: it stays marked (Task 3).
- A marked trip that is edited or trimmed: it stays marked and out of the manifest (Task 2).
- The mark set on a trip deleted in another tab: an error, not a silent success (Task 1).

---

### Task 1: Column, setter and trip summaries

**Files:**
- Create: `schema_migration_trip_no_sync.sql`
- Modify: `schema.sql` (trips table), `src/db/connection.rs:93` (startup migrations), `src/db/types.rs:58` (`TripSummary`), `src/db/operations/query.rs` (three `TripSummary` builders and their SELECTs, near lines 330, 425 and 505), `src/db/operations/trip.rs`
- Test: `src/db/operations/trip.rs` (tests module)

**Interfaces:**
- Produces: `VesselDatabase::set_trip_no_sync(&self, trip_id: i64, no_sync: bool) -> Result<(), AppError>`; `TripSummary.no_sync: bool`

- [ ] **Step 1: Write the failing tests** (`#[test] #[ignore]`; create trips with `add_test_trip`)

```rust
fn test_set_trip_no_sync_round_trip() {
    // one trip, id: u32
    assert!(!db.fetch_trip(id).unwrap().unwrap().no_sync, "unmarked by default");
    db.set_trip_no_sync(id as i64, true).unwrap();
    let trip = db.fetch_trip(id).unwrap().unwrap();
    assert!(trip.no_sync);
    assert_eq!(trip.version, 2);
    assert!(db.fetch_trip_by_uuid(trip.uuid.as_deref().unwrap()).unwrap().unwrap().no_sync);
    // also assert no_sync on the trip as returned by fetch_trips
    db.set_trip_no_sync(id as i64, false).unwrap();
    assert!(!db.fetch_trip(id).unwrap().unwrap().no_sync);
}

fn test_set_trip_no_sync_unknown_trip_is_an_error() {
    assert!(db.set_trip_no_sync(999_999, true).is_err());
}
```

- [ ] **Step 2: Run them and see them fail to compile**

Run: `cargo test no_sync -- --test-threads=1 --include-ignored`
Expected: compile error, no method `set_trip_no_sync`

- [ ] **Step 3: Add the column** to `schema.sql` (after `version`), to the "For existing databases" comments there, to the startup migration list, and to the migration file. Give the migration file the same kind of header as `schema_migration_wind_correction.sql`: the router applies it itself at startup.

```sql
ALTER TABLE trips ADD COLUMN no_sync BOOLEAN NOT NULL DEFAULT FALSE COMMENT 'TRUE = never pushed to the trips viewer by the sync';
```

- [ ] **Step 4: Add `no_sync` to `TripSummary`** (after `version`) and to all three SELECTs and builders in `query.rs`, read with `get_or_log(.., "no_sync", false, ..)` or the form the neighbouring fields use.

- [ ] **Step 5: Implement `set_trip_no_sync`** next to `update_trip_description`, through `exec_trip_update`. If `conn.affected_rows()` is 0, return `AppError::Database("Trip <id> not found")`. (`version` always changes, so a trip that exists always counts as affected.)

- [ ] **Step 6: Run the tests**

Run: `cargo test no_sync -- --test-threads=1 --include-ignored`
Expected: 2 passed

### Task 2: Leave marked trips out of the push

**Files:**
- Modify: `src/db/operations/sync.rs`, `src/web/api.rs:1554` (`post_sync_push` only)
- Test: `src/db/operations/sync.rs` (tests module)

**Interfaces:**
- Consumes: `set_trip_no_sync` (Task 1)
- Produces: `VesselDatabase::get_trip_versions_to_sync(&self) -> Result<HashMap<String, u64>, Box<dyn Error>>`

- [ ] **Step 1: Write the failing tests** (`#[test] #[ignore]`; trips from `make_trip`)

```rust
fn test_no_sync_trip_is_left_out_of_the_push() {
    // trips A (id_a, uuid_a) and B (uuid_b); mark A
    let to_sync = db.get_trip_versions_to_sync().unwrap();
    assert_eq!(to_sync.keys().collect::<Vec<_>>(), vec![&uuid_b]);
    // the receiving side's own list stays complete
    assert_eq!(db.get_trip_versions().unwrap().len(), 2);
    // never exported, even if asked for
    let sent = db.get_trips_by_uuids(&[uuid_a.clone(), uuid_b.clone()]).unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["trip"]["uuid"], uuid_b.as_str());
    // an edit does not bring it back
    db.update_trip_description(id_a as i64, "Edited").unwrap();
    assert!(!db.get_trip_versions_to_sync().unwrap().contains_key(&uuid_a));
}

fn test_marking_a_synced_trip_removes_it_and_unmarking_pushes_it_again() {
    // `viewer`: the versions the viewer holds after a full sync of A and B
    let viewer = db.get_trip_versions().unwrap();
    db.set_trip_no_sync(id_a as i64, true).unwrap();
    let manifest = db.get_trip_versions_to_sync().unwrap();
    let keep: Vec<String> = manifest.keys().cloned().collect();
    let orphans = db.find_orphan_trip_details(&keep).unwrap();
    assert_eq!(orphans.len(), 1);
    assert_eq!(orphans[0].uuid, uuid_a);
    assert!(compute_uuids_to_push(&viewer, &manifest).is_empty());

    db.set_trip_no_sync(id_a as i64, false).unwrap();
    let after_removal = HashMap::from([(uuid_b.clone(), viewer[&uuid_b])]);
    assert_eq!(
        compute_uuids_to_push(&after_removal, &db.get_trip_versions_to_sync().unwrap()),
        vec![uuid_a]
    );
}
```

- [ ] **Step 2: Run them and see them fail to compile**

Run: `cargo test db::operations::sync -- --test-threads=1 --include-ignored`
Expected: compile error, no method `get_trip_versions_to_sync`

- [ ] **Step 3: Implement.** `get_trip_versions_to_sync` is `get_trip_versions` with `AND no_sync = FALSE`. Add the same condition to the id query in `get_trips_by_uuids`. In `post_sync_push`, call the new method; leave both calls in `post_sync_manifest` alone. Correct the doc comments on `SyncManifestPayload` ("every local trip") and `get_trip_versions` ("Sent as the manifest payload").

- [ ] **Step 4: Run the tests**

Run: `cargo test db::operations::sync -- --test-threads=1 --include-ignored`
Expected: all pass, the existing ones included

### Task 3: Keep the mark across imports, and set it in the legacy importer

**Files:**
- Modify: `src/db/operations/import_export.rs:355` (`import_trip`), `src/legacy_import/transform.rs:137` (`build_trip_json`)
- Test: the tests modules of both files

**Interfaces:**
- Consumes: `set_trip_no_sync`, `TripSummary.no_sync` (Task 1)
- Produces: optional import key `trip.no_sync` (bool)

- [ ] **Step 1: Write the failing tests.** The import ones are `#[ignore]`; `payload(extra)` is a helper returning a minimal trip JSON with a fixed UUID, `"ver": 1`, and `extra` spliced into `trip`.

```rust
fn test_import_keeps_the_no_sync_mark() {
    let id = db.import_trip(&payload(""), false).unwrap();
    assert!(!db.fetch_trip(id as u32).unwrap().unwrap().no_sync);
    db.set_trip_no_sync(id, true).unwrap();
    let id = db.import_trip(&payload(""), false).unwrap();
    assert!(db.fetch_trip(id as u32).unwrap().unwrap().no_sync, "manual re-import");
    let id = db.import_trip(&payload(""), true).unwrap();
    assert!(db.fetch_trip(id as u32).unwrap().unwrap().no_sync, "sync receive");
}

fn test_import_reads_no_sync_except_on_a_sync_receive() {
    let id = db.import_trip(&payload(r#", "no_sync": true"#), true).unwrap();
    assert!(!db.fetch_trip(id as u32).unwrap().unwrap().no_sync);
    let id = db.import_trip(&payload(r#", "no_sync": true"#), false).unwrap();
    assert!(db.fetch_trip(id as u32).unwrap().unwrap().no_sync);
    // the mark belongs to this database, so exports leave it out
    let json: serde_json::Value =
        serde_json::from_str(&db.export_trip_to_string(id).unwrap()).unwrap();
    assert!(json["trip"].get("no_sync").is_none());
}
```

In `transform.rs`, add to `test_trip_header`: `assert_eq!(json["trip"]["no_sync"], true);`

- [ ] **Step 2: Run them and see them fail**

Run: `cargo test no_sync -- --test-threads=1 --include-ignored; cargo test test_trip_header`
Expected: the two import tests and `test_trip_header` fail on assertions

- [ ] **Step 3: Implement.** In `import_trip`, read `no_sync` along with `id, version` before the existing trip is deleted, and insert `existing_no_sync || (!is_sync && trip["no_sync"].as_bool().unwrap_or(false))`. In `build_trip_json`, add `"no_sync": true` to `trip`, with a comment that the legacy trips stay on the importing system.

- [ ] **Step 4: Run the tests**

Run: `cargo test import -- --test-threads=1 --include-ignored; cargo test legacy_import`
Expected: all pass. The two tests in `import_legacy_trips.rs` that read the legacy database need it on localhost; if it is missing, report them as not run.

### Task 4: Endpoint, trip-card button and docs

**Files:**
- Modify: `src/web/api.rs`, `static/components/trip-card-component.js`, `static/index.html`, `static/js/shared-theme.js` (`ICON_MAP`)
- Modify docs: `DB_ANALYST.md`, `AGENTS.md`, `README.md`, `docs/REST_API.md`, `docs/TRIPS_VIEWER.md`, `docs/superpowers/specs/2026-09-04-legacy-trip-import-design.md`

**Interfaces:**
- Consumes: `set_trip_no_sync`, `TripSummary.no_sync` (Task 1)
- Produces: `POST /api/trip_no_sync`, body `{"id": 12, "no_sync": true}`, answering `ApiResponse<()>`

- [ ] **Step 1: Write the failing endpoint tests** in the tests module of `api.rs`, following its `oneshot` tests; `#[ignore]`, on a clean test database
  - `test_trip_no_sync_endpoint`: POST `{"id": <id>, "no_sync": true}` answers `status` = `ok`, and `GET /trip?id=<id>` then has `data.no_sync` = `true`; POST with id 999999 answers `status` = `error`
  - `test_trip_no_sync_absent_when_read_only`: the same POST on the read-only app answers 404

  Run: `cargo test trip_no_sync -- --test-threads=1 --include-ignored`
  Expected: `test_trip_no_sync_endpoint` fails

- [ ] **Step 2: Add the endpoint, and see those tests pass.** `TripNoSyncQuery { id: u32, no_sync: bool }` and a handler `set_trip_no_sync`, both modelled on `update_trip_description`. Register the route inside `if !read_only`, after `/trip_description`.

- [ ] **Step 3: Add the button to `trip-card`**, between edit and export and hidden when read-only. It has `data-action="no-sync"` and a new `no-sync` icon: the `sync` paths plus a diagonal stroke. The card reads a `data-no-sync` attribute.
  - Unmarked: title `Do not sync`, `aria-pressed="false"`
  - Marked: title `Not synced: click to sync again`, `aria-pressed="true"`, coloured `var(--primary-color)`
  - Add `no_sync` (the current state) to the `trip-action` event detail.

- [ ] **Step 4: Wire it in `index.html`.** Set `data-no-sync` in `display_trips` when `trip.no_sync`. Add a `no-sync` case calling a new `toggleNoSync(tripId, currentNoSync)`: it POSTs the opposite value, updates the trip in `window.allTrips` and calls `filterTrips()`. On failure it alerts and changes nothing, like `saveEditModal`.

- [ ] **Step 5: Update the docs**
  - `DB_ANALYST.md`: `no_sync` under `trips`; in "Remote sync scope", correct "sends `{uuid: version}` for every trip" and say that marking a synced trip deletes the viewer's copy at the next sync
  - `docs/REST_API.md`: the endpoint, `no_sync` in the trip response, the manifest description, the optional `trip.no_sync` import key
  - `docs/TRIPS_VIEWER.md`: "After sync, both databases contain the same trips" and the "How it works" list
  - `AGENTS.md` (Trip Synchronization) and `README.md` (Trips Viewer Sync): one sentence each
  - Legacy import design: its trips are now marked and do not reach Railway
  - No change to `config.example.json`, `install.sh`, `deploy.sh` or `remote_deploy.sh`: there is no config change, and those scripts ship only `schema.sql`

- [ ] **Step 6: Build and run the whole suite**

Run: `cargo build --all-targets && cargo test && cargo test -- --test-threads=1 --include-ignored`
Expected: no new warnings; all pass, except tests whose external database is missing, which are reported

- [ ] **Step 7: Check the button in a browser.** Copy `config.json` to the scratchpad and, in the copy, point the database at the test one, set `sync.enabled` to `false`, `can.interface` to an unused name such as `vcan99`, and `web.port` to a free port. Keep `can.enabled` true: disabling it forces read-only mode. Insert one trip and run `./target/debug/nmea_router --config <copy>` from the repository root. Delete the copy afterwards, as it holds credentials. Check that:
  - the button toggles, and the state survives a page reload
  - clicking it does not open the trip page
  - it is readable in the light and dark themes
  - it is absent after restarting with `can.enabled` set to `false`
  - `curl` with an unknown id answers `"status": "error"`

### Task 5: Mark the 106 trips on local (needs the user)

**Files:** none; this changes data in the local database only.

- [ ] **Step 1: Get the column onto local.** Ask the user to restart their local router on the new build, or to approve running the `ALTER TABLE` from Task 1 on local.

- [ ] **Step 2: Preview** with the `mariadb` MCP tool, and show the user the result

```sql
SELECT COUNT(*), CAST(MIN(start_timestamp) AS CHAR), CAST(MAX(start_timestamp) AS CHAR)
FROM trips WHERE start_timestamp < '2020-01-01';
```

Expected: 106, 2016-08-14 07:52:52.000, 2019-12-30 13:38:10.000. Stop if it differs.

- [ ] **Step 3: Show the user this statement, and run it only after they confirm**

```sql
UPDATE trips SET no_sync = TRUE, version = version + 1 WHERE start_timestamp < '2020-01-01';
```

- [ ] **Step 4: Verify**

```sql
SELECT no_sync, COUNT(*) FROM trips GROUP BY no_sync;
```

Expected: 106 marked. All others are unmarked.

- [ ] **Step 5: Ask the user to press Sync and read the preview, without confirming it.** It must list no trip from before 2020 under "To add", and nothing unexpected under "To delete on remote". The user decides whether to go on.
