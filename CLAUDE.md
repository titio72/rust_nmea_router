# CLAUDE.md — NMEA2000 Router

A marine vessel data collection and monitoring system. Reads NMEA2000 (CAN bus) messages from onboard instruments, persists navigation and environmental data to MariaDB, and serves a REST/WebSocket API with a web dashboard.

For full architecture, specs, and business rules see [AGENTS.md](AGENTS.md).
For trip data analysis, modification protocols, and entity relationships see [DB_ANALYST.md](DB_ANALYST.md).

**Before any task involving the database, trips, vessel status, queries, or schema changes: read DB_ANALYST.md in full before proceeding.**

---

## System Names

There are three systems. Use these names in conversation, docs, and code comments.

| Name | What it is | How it is updated | Database access |
|------|------------|-------------------|-----------------|
| **local** | This development box | Built and run from this checkout | `mariadb` and `nmea_router` MCP tools |
| **boat** (or **remote**) | The system installed on the boat; SSH host `absail` | `./remote_deploy.sh` | `mariadb_boat` MCP tool (read-only) |
| **Railway** | The view-only instance hosted on Railway | Git and Docker: Railway builds the `Dockerfile` (settings in `railway.toml`) from the branch it tracks | `mariadb_railway` MCP tool |

- "Remote" always means the boat, never Railway or a git remote (say "git remote" for that).
- Updating one system does not update the others: `remote_deploy.sh` does not touch Railway, and a git push does not touch the boat.

---

## Directories

```
docs/   # All the documentation goes here. Only docs relevant to agents are in the root: README.md, AGENTS.md, CLAUDE.md, DB_ANALYST.md, TODO.md.
```

---

## Build & Run

```bash
cargo build --release
./target/release/nmea_router                    # Run with config.json in CWD
./target/release/nmea_router --validate-config  # Validate config only
./target/release/gap_filler --logs <dir> --from YYYY-MM-DD --to YYYY-MM-DD [--dry-run]
```

Configuration is loaded from `./config.json`, then `/etc/nmea_router/config.json`, then defaults. See `config.example.json` for all options.

### Platform support

SocketCAN is Linux-only, so `nmea2k::canbus` has two interchangeable backends selected by `#[cfg(target_os = "linux")]`: real SocketCAN (`canbus.rs`) on the vessel, and a silent no-op mock (`canbus_mock.rs`) everywhere else. Both export the same functions and the same `CanSocket` type, so `router_loop` and `main` contain no platform conditionals and the whole app builds, tests, and runs on macOS.

With the mock, every read blocks for the usual 500 ms and then reports `WouldBlock`, which the router already treats as an idle bus — so the pipeline starts and ticks through its periodic work, but no NMEA2000 message ever arrives and nothing is recorded or broadcast. `can.enabled` behaves the same as on Linux; it just has nothing to listen to. A reachable MariaDB is still required either way.

When touching CAN code from macOS, cross-check the Linux build, which needs a C cross-compiler for the vendored OpenSSL (`zig cc` works):

```bash
cargo check --workspace --all-targets --target aarch64-unknown-linux-gnu
```

---

## Testing

```bash
cargo test                    # All non-DB unit tests
cargo test -- --test-threads=1 --include-ignored   # Include DB integration tests (serial required)
cargo test config::tests      # Single module
```

**Database tests** are marked `#[ignore]` and require:
- A live MariaDB instance configured in `test_config.json`
- `--test-threads=1` (shared DB state — parallel runs corrupt results)
- Each test starts with `setup_db()` (from `src/db/test_helpers.rs`), which loads `test_config.json` and calls `reset_test_db()` for a clean slate

Test helpers and where tests live: AGENTS.md §Testing Strategy.

---

## Project Structure

```
src/
  main.rs                     # Entry point: config, DB, CAN socket, spawns tasks
  router_loop.rs              # CAN read loop: decode, filter, dispatch to monitors
  config.rs                   # Config loading/validation/defaults
  error.rs                    # Top-level typed errors
  frame_filter.rs             # PGN/source filter rules for incoming frames
  app_metrics.rs              # CAN/NMEA processing counters (60 s periodic stats)
  health.rs                   # Health monitor: stale streams, DB failures, loop lag → alarms
  time_monitor.rs             # System time vs NMEA time skew detection
  vessel_monitor.rs           # Core state machine: position, speed, heading, mooring; builds status reports
  vessel_status_handler.rs    # Persistence: status reports, trip state transitions
  trip.rs                     # Trip lifecycle, sailing/motoring breakdown
  mooring_detection.rs        # VMG-based mooring detection (180s window, 85% threshold)
  environmental_monitor.rs    # Wind, pressure, temperature, humidity aggregation
  environmental_status_handler.rs  # Adaptive per-metric persistence of environmental data
  utilities.rs                # True wind calc, angle averaging, haversine
  position_utils.rs           # Position samples, distance/bearing helpers
  ais_target_cache.rs         # In-memory AIS targets (evicted after 4 h)
  signalk_broadcaster.rs      # NMEA2000 → SignalK delta conversion
  udp_broadcaster.rs          # NMEA2000 → NMEA0183 sentences over UDP
  forecast.rs                 # Open-Meteo wind forecast fetch/parse
  forecast_poller.rs          # Background forecast refresh task
  polars.rs                   # Boat polar tables (CSV)
  routing.rs                  # Isochrone weather routing (polars + forecast)
  land_mask.rs                # Land/sea raster from GeoJSON, used by routing
  bus_explorer/               # Router as an NMEA2000 node (address claim, ISO requests, heartbeat),
                              #   device registry and bus warnings; names.rs generated from pgns.json
  db/                         # Database layer
    connection.rs, types.rs
    operations/               # trip, trip_update, vessel_status, environmental, query, gap_fill,
                              #   mooring_fix, forecast, sync, import_export, test_data
    test_helpers.rs           # setup_db(), add_test_trip(), assert_approx_equal()
    test_examples.rs          # Example DB integration tests
  web/                        # Axum REST API + WebSocket (SignalK)
    server.rs                 # Router setup, CORS, static files
    api.rs                    # Endpoint handlers
    auth.rs                   # JWT session cookies / login
    signalk.rs                # /signalk/v1/stream WebSocket handler
    signalk_messages.rs       # SignalK delta paths and vessel context
    broadcast_manager.rs      # SignalK broadcast channels
  gap_filler/                 # Log parser + record synthesizer for the gap_filler binary
  legacy_import/              # Import of pre-2020 trips from the legacy nmearouter DB (import_legacy_trips binary)
  bin/                        # Extra binaries (see [[bin]] in Cargo.toml)
    gap_filler.rs             # Backfill vessel_status/environmental_data from backup logs
    import_legacy_trips.rs    # Import pre-2020 trips from the legacy nmearouter DB
    mcp_server.rs             # The nmea_router MCP server (trip/track/metrics tools)
    backfill_legs.rs          # Rebuild trip_legs_cache for all trips
    backfill_pos_stats.rs     # Backfill point-of-sail columns on trips
    trip_timing.rs            # Diagnostic: replay trip.html DB calls with timing spans
nmea2k/                       # Internal workspace crate: NMEA2000 protocol
  src/canbus.rs               # SocketCAN backend (Linux)
  src/canbus_mock.rs          # No-op backend (other platforms)
  src/stream_reader.rs        # Frame and fast-packet reassembly
  src/fast_packet_writer.rs   # Fast-packet encoder (transmit side)
  src/n2k_id.rs               # 29-bit CAN identifier helpers
  src/message_handler.rs      # MessageHandler trait
  src/pgns/                   # One pgnNNNNN.rs decoder per PGN; N2kMessage enum in message.rs
static/                       # Dashboard pages (*.html), shared.css, js/, components/, images/
                              #   libs/ is gitignored and fetched by download_libs.sh
scripts/                      # backup.sh (MySQL dump), one-off SQL backfills, gen_pgn_names.py
schema.sql                    # DB schema
schema_migration_*.sql        # Schema migrations
pgns.json                     # NMEA2000 PGN reference (1.3 MB)
```

---

## Mandatory Coding Rules, Key Patterns & UI Conventions

These apply to all code, AI-generated or otherwise. Full detail lives in AGENTS.md — don't restate it here, read it there:
- Naming, units, timestamp/duration rules, angle averaging, Haversine, config read-only → AGENTS.md §Rules.
- SQL/transaction rules, test helpers → AGENTS.md §Database & Persistence and §Testing Strategy.
- Error handling, MySQL `DECIMAL`→`Bytes` conversion, transaction pattern → AGENTS.md §Common Patterns.
- Code hygiene / no partial implementations → AGENTS.md §Code Hygiene & Cleanup.
- Page layout, `shared-theme.js`/`shared.css`, `header-bar`/`level-1-container`, theme toggle IDs → AGENTS.md §UI structure.

---

## Production Deployment

```bash
sudo ./install.sh          # Builds (in a source checkout), installs to /usr/local/bin, /opt/nmea_router, /etc/nmea_router, /var/log/nmea_router
sudo ./deploy.sh           # stop service → install.sh → start service
./remote_deploy.sh         # cross-build armv7, rsync to the boat, run deploy.sh there
sudo systemctl enable nmea_router.service
sudo systemctl start nmea_router.service
```

The deployment chain is `remote_deploy.sh` → (remote) `deploy.sh` → `install.sh` → `download_libs.sh`. `install.sh` builds only when `Cargo.toml` is present; the remote staging dir has no sources and installs the cross-built binary.

### Mandatory: keep docs, install and deployment in sync

Before declaring any task done, check whether the change touches the shipped footprint and update **every** affected file in the same change:

| If the change… | Update |
|---|---|
| adds/renames/removes a frontend library (anything under `static/libs/`, which is gitignored) or patches one | `download_libs.sh` (pinned version URL; patches idempotent) |
| references a new static asset | make sure it exists in git under `static/` or is fetched by `download_libs.sh` — never reference a file that is neither |
| adds a new top-level runtime file (data file, schema, migration, CSV, GeoJSON…) | `install.sh` (copy step) **and** `remote_deploy.sh` (rsync list) |
| adds a new binary, script dir, or changes install paths/service unit | `install.sh`, `deploy.sh`, `remote_deploy.sh`, `uninstall.sh`, `nmea_router.service` |
| changes config structs | `config.example.json` and the config docs |
| changes behaviour, API, pages, or deployment | `README.md`, `AGENTS.md`, the relevant `docs/*.md` (`REST_API.md`, `APPLICATION_SPECS.md`, `SYSTEMD_SETUP.md`…) |
| adds a schema change | a `schema_migration_*.sql` file plus `schema.sql`, and note how it is applied on deploy |

In the final summary, state explicitly which of these were updated, or that none applied and why.

## Git Rules
- Do NOT run `git commit` or `git push` at any point.
- Do NOT stage or commit files automatically.
- When you finish writing code, stop. I will review and commit myself.
