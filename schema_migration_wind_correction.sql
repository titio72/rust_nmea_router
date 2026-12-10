-- Wind correction capture (2026-12): the masthead wind sensor's correction table.
--   vessel_status.wind_correction_table_id: table that corrected the report's wind, NULL = raw
--   wind_correction_table: history of the tables the sensor broadcast (PGN 130900)
--
-- nmea_router applies both statements itself at startup (VesselDatabase::new(), best-effort),
-- so deploying the new binary is enough. This file is for applying them by hand, e.g. on a
-- database the router connects to with a user that lacks ALTER/CREATE rights.
-- The ALTER is instant on MariaDB 10.3+ (adds a NULL column, no table rebuild).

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
