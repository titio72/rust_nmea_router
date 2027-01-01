# "Do not sync" mark on trips

Status: approved 2026-12-31

## Intent

The pre-2020 trips imported from the legacy database should stay on **local** and
never appear on **Railway**. More generally, any trip can be marked "do not sync".

As of 2026-12-31, local holds 106 trips that started before 2020 and Railway holds
none. Both hold 137 later trips. **No sync may be run from local until the 106 are
marked**, or they will be uploaded.

## Goals

- Mark or unmark any trip from its card on the dashboard, and see which are marked.
- Marked trips are never sent, and are absent from the receiving side after a sync.
- The legacy import marks its trips; importing a trip again does not lose its mark.

## Non-goals

- A date-based rule, or bulk marking in the UI.
- Changes to the sync protocol or to what the receiving side does.
- Hiding marked trips on the system that holds them.

## Approaches

- **A. A mark on each trip (chosen).** More work (database, API, card, importer),
  but covers any trip and is visible on the dashboard.
- **B. A cutoff date in the config.** Much smaller and covers re-imports by itself,
  but cannot exclude an individual later trip and shows nothing on the dashboard.

## Design

**Database.** `trips.no_sync BOOLEAN NOT NULL DEFAULT FALSE`, in `schema.sql`, a new
`schema_migration_trip_no_sync.sql`, and the best-effort startup migrations in
`src/db/connection.rs` (so every system gets the column when upgraded).

**Sending side.** `post_sync_push` builds the manifest from a new query that leaves
marked trips out. `get_trips_by_uuids`, which only the push uses, also skips them, so
a trip marked during a push, or requested by mistake, is not sent. If the query fails,
the push stops, as today.

**Receiving side.** Unchanged. `get_trip_versions` still returns every trip there. The
receiver already deletes trips missing from the manifest, so marking a trip that was
synced earlier removes it from Railway at the next sync. The existing preview lists it
under "To delete on remote". Unmarking uploads it again.

**API.** `POST /api/trip_no_sync`, body `{"id": 12, "no_sync": true}`, registered only
when the server is not read-only. An unknown id returns an error. It writes through
`exec_trip_update`. `TripSummary` gains `no_sync`, so `/api/trips` and `/api/trip`
return it.

**Dashboard.** A toggle button on the trip card, highlighted when marked, with the
title "Do not sync" / "Not synced: click to sync again". It is hidden in read-only
mode, like the edit button. No confirmation: it is reversible, and the sync preview
shows any deletion before it happens.

**Import.** `import_trip` replaces a trip by deleting and inserting its row, so it reads
the existing mark first and carries it over. It also accepts an optional
`trip.no_sync: true` in the file, which the legacy importer sets. A sync receive ignores
that key. Exports do not include the mark: it belongs to one database, not to the trip.
Running the legacy import again therefore marks its trips again, even any that were
unmarked by hand.

**Existing 106 trips.** One statement, run once on local only, after a preview and
explicit confirmation:

```sql
UPDATE trips SET no_sync = TRUE, version = version + 1
WHERE start_timestamp < '2020-01-01';
```

The oldest later trip starts 2020-01-03 07:43:03, so the 2 h clock error in the old data
does not affect the cutoff.

## Testing

- Marked trips are absent from the manifest and from `get_trips_by_uuids`; unmarked ones
  are present, including after unmarking.
- Marking a previously synced trip makes the receiver report it as an orphan.
- The mark survives a manual re-import and a sync receive; a file with
  `trip.no_sync: true` imports as marked, except on a sync receive.
- The legacy transform emits `no_sync: true`.
- Setting the mark on an unknown trip id is an error.
- Final check on local after marking: the sync preview lists none of the 106 trips.

## Docs and deployment

Update `DB_ANALYST.md`, `AGENTS.md`, `README.md`, `docs/REST_API.md`,
`docs/TRIPS_VIEWER.md` and the legacy import design doc, which currently says the
imported trips reach Railway with the next push. Add the migration file to the
install/deploy scripts only if they already ship migration files. No config change.
Railway does not need redeploying for this to work.
