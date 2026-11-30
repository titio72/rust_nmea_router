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
- Each test calls `reset_test_db()` at the start for a clean slate

---

## Project Structure

```
src/
  main.rs                     # Entry point, CAN socket, async runtime
  config.rs                   # Config loading/validation/defaults
  vessel_monitor.rs           # Core state machine: position, speed, heading, mooring
  vessel_status_handler.rs    # Persistence: status reports, trip state transitions
  trip.rs                     # Trip lifecycle, sailing/motoring breakdown
  mooring_detection.rs        # VMG-based mooring detection (180s window, 85% threshold)
  environmental_monitor.rs    # Wind, pressure, temperature, humidity aggregation
  environmental_status_handler.rs
  time_monitor.rs             # System time vs NMEA time skew detection
  utilities.rs                # True wind calc, angle averaging, haversine
  position_utils.rs
  db/                         # Database layer (types, connection, operations)
    operations/               # CRUD: trip.rs, vessel_status.rs, query.rs, gap_fill.rs
    test_helpers.rs           # setup_db(), add_test_trip(), assert_approx_equal()
  web/                        # Axum REST API + WebSocket (SignalK)
    api.rs                    # Endpoint handlers
    server.rs                 # Router setup, CORS, static files
    signalk.rs                # SignalK delta broadcaster
  bin/gap_filler.rs           # Standalone backfill binary
nmea2k/                       # Internal workspace crate: NMEA2000 parsing
static/                       # Frontend HTML/JS/CSS dashboards
scripts/backup.sh             # MySQL dump utility
schema.sql                    # DB schema
pgns.json                     # NMEA2000 PGN reference (1.3 MB)
```

---

## Mandatory Coding Rules, Key Patterns & UI Conventions

These apply to all code, AI-generated or otherwise. Full detail lives in AGENTS.md — don't restate it here, read it there:
- Naming, units, timestamp/duration rules, angle averaging, Haversine, config read-only, SQL/transaction rules → AGENTS.md §Rules and §Code Style & Conventions.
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
