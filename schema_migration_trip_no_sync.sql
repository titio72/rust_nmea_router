-- "Do not sync" mark on trips (2026-12).
--   trips.no_sync: TRUE = the trip is never pushed to the trips viewer by the sync
--
-- nmea_router applies this statement itself at startup (VesselDatabase::new(), best-effort),
-- so deploying the new binary is enough. This file is for applying it by hand, e.g. on a
-- database the router connects to with a user that lacks ALTER rights.
-- The ALTER is instant on MariaDB 10.3+ (adds a column with a constant default, no table rebuild).

ALTER TABLE trips ADD COLUMN no_sync BOOLEAN NOT NULL DEFAULT FALSE COMMENT 'TRUE = never pushed to the trips viewer by the sync';
