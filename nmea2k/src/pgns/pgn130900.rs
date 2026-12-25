//! PGN 130900: proprietary fast-packet broadcast of the masthead wind sensor's correction
//! ("upwash") table, sent by the custom `n2k_wind` firmware at startup, on every change and
//! every 60 s. Wire format: `n2k_wind/src/CorrectionProtocol.h`.
//!
//! Payload, little-endian:
//! - 0..2  manufacturer code (11 bits) | reserved (2 bits) | industry code (3 bits)
//! - 2     message type (1 = correction table)
//! - 3     payload format version (2; 1 was the true-wind table, ignored)
//! - 4..8  table_id = CRC-32 (IEEE) over bytes 8..end
//! - 8     flags: bit 0 enabled, bit 1 always 1 (apparent wind)
//! - 9     row count N (0..=10)
//! - 10..  N rows of 17 bytes: AWS u16 (0.1 kn), then 3 x [angle u8 (deg), dA i16 (0.1 deg), dS i16 (0.1 kn)]

use std::fmt;

/// Manufacturer code of the `n2k_wind` sensor (its `N2K_MANIFACTURER_CODE`).
pub const WIND_SENSOR_MANUFACTURER_CODE: u16 = 2046;
const MARINE_INDUSTRY_CODE: u16 = 4;
const MESSAGE_TYPE_TABLE: u8 = 1;
const PAYLOAD_FORMAT_VERSION: u8 = 2;
const FLAG_ENABLED: u8 = 0x01;
const FLAG_APPARENT: u8 = 0x02;
const HEADER_LEN: usize = 10;
const ROW_LEN: usize = 17;
const MAX_ROWS: usize = 10;

/// One correction anchor of a row: at `angle_deg` of apparent wind angle, correct AWA by `da_deg`
/// and AWS by `ds_kn`.
#[derive(Debug, Clone, PartialEq)]
pub struct CorrectionAnchor {
    pub angle_deg: u8,
    pub da_deg: f64,
    pub ds_kn: f64,
}

/// One row of the table: the corrections that apply at apparent wind speed `aws_kn`.
#[derive(Debug, Clone, PartialEq)]
pub struct CorrectionRow {
    pub aws_kn: f64,
    pub anchors: [CorrectionAnchor; 3],
}

/// The correction table the wind sensor is using, identified by its content CRC.
#[derive(Debug, Clone, PartialEq)]
pub struct WindCorrectionTable {
    pub table_id: u32,
    pub enabled: bool,
    pub rows: Vec<CorrectionRow>,
}

fn u16_at(data: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([data[i], data[i + 1]])
}

fn i16_at(data: &[u8], i: usize) -> i16 {
    i16::from_le_bytes([data[i], data[i + 1]])
}

impl WindCorrectionTable {
    /// Decodes the payload. `None` for another manufacturer's use of this proprietary PGN, an
    /// unknown message type or version, flags that don't mark apparent wind, a length that
    /// doesn't match the row count, more than
    /// 10 rows, or a CRC mismatch (logged).
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < HEADER_LEN {
            return None;
        }
        let header = u16_at(data, 0);
        if header & 0x07FF != WIND_SENSOR_MANUFACTURER_CODE || header >> 13 != MARINE_INDUSTRY_CODE {
            return None;
        }
        if data[2] != MESSAGE_TYPE_TABLE || data[3] != PAYLOAD_FORMAT_VERSION {
            return None;
        }
        if data[8] & !FLAG_ENABLED != FLAG_APPARENT {
            return None;
        }
        let row_count = data[9] as usize;
        if row_count > MAX_ROWS || data.len() != HEADER_LEN + ROW_LEN * row_count {
            return None;
        }
        let table_id = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        let crc = crc32fast::hash(&data[8..]);
        if crc != table_id {
            tracing::warn!(
                "PGN 130900: correction table dropped, CRC mismatch (table_id {:08X}, computed {:08X})",
                table_id,
                crc
            );
            return None;
        }
        let rows = (0..row_count)
            .map(|r| {
                let at = HEADER_LEN + r * ROW_LEN;
                let anchor = |a: usize| {
                    let i = at + 2 + a * 5;
                    CorrectionAnchor {
                        angle_deg: data[i],
                        da_deg: i16_at(data, i + 1) as f64 / 10.0,
                        ds_kn: i16_at(data, i + 3) as f64 / 10.0,
                    }
                };
                CorrectionRow {
                    aws_kn: u16_at(data, at) as f64 / 10.0,
                    anchors: [anchor(0), anchor(1), anchor(2)],
                }
            })
            .collect();
        Some(Self { table_id, enabled: data[8] & FLAG_ENABLED != 0, rows })
    }
}

impl fmt::Display for WindCorrectionTable {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "      Wind Correction Table: id {:08X} | enabled {} | {} rows",
            self.table_id,
            self.enabled,
            self.rows.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `payload_hex` from the firmware's shared vectors
    /// (`n2k_wind/test/vectors/wind_correction_v2.json`): table_id 0xA2A00EB5, enabled, 2 rows.
    const GOLDEN_HEX: &str = "FE9F0102B50EA0A203023C002DC4FF00005FD8FF000096ECFF0000640028DDFF00005FF6FF00009614000500";

    fn golden() -> Vec<u8> {
        (0..GOLDEN_HEX.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&GOLDEN_HEX[i..i + 2], 16).unwrap())
            .collect()
    }

    /// A payload with the golden header, the given body (enabled, row count, rows) and a valid CRC.
    fn with_body(body: &[u8]) -> Vec<u8> {
        let mut b = golden()[..4].to_vec();
        b.extend_from_slice(&crc32fast::hash(body).to_le_bytes());
        b.extend_from_slice(body);
        b
    }

    #[test]
    fn decodes_golden_table() {
        let t = WindCorrectionTable::from_bytes(&golden()).unwrap();
        assert_eq!(t.table_id, 0xA2A00EB5);
        assert!(t.enabled);
        assert_eq!(t.rows.len(), 2);
        assert_eq!(t.rows[0].aws_kn, 6.0);
        assert_eq!(
            t.rows[0].anchors[0],
            CorrectionAnchor { angle_deg: 45, da_deg: -6.0, ds_kn: 0.0 }
        );
        assert_eq!(t.rows[1].aws_kn, 10.0);
        assert_eq!(
            t.rows[1].anchors[2],
            CorrectionAnchor { angle_deg: 150, da_deg: 2.0, ds_kn: 0.5 }
        );
    }

    #[test]
    fn rejects_true_wind_table() {
        let v1 = "FE9F0101DEA1305301023C002DC4FF00005FD8FF000096ECFF0000640028DDFF00005FF6FF00009614000500";
        let b: Vec<u8> = (0..v1.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&v1[i..i + 2], 16).unwrap())
            .collect();
        assert!(WindCorrectionTable::from_bytes(&b).is_none());
    }

    #[test]
    fn flags_must_mark_apparent_wind() {
        for flags in [0u8, 1, 4, 7] {
            assert!(WindCorrectionTable::from_bytes(&with_body(&[flags, 0])).is_none());
        }
    }

    #[test]
    fn rejects_bad_crc() {
        let mut b = golden();
        b[12] ^= 0x01;
        assert!(WindCorrectionTable::from_bytes(&b).is_none());
    }

    #[test]
    fn rejects_other_manufacturer() {
        let mut b = golden();
        b[0] = 0xFD; // manufacturer 2045
        assert!(WindCorrectionTable::from_bytes(&b).is_none());
    }

    #[test]
    fn rejects_other_industry() {
        let mut b = golden();
        b[1] = (b[1] & 0x1F) | (1 << 5); // industry 1
        assert!(WindCorrectionTable::from_bytes(&b).is_none());
    }

    #[test]
    fn rejects_wrong_type_or_version() {
        for i in [2, 3] {
            let mut b = golden();
            b[i] = 9;
            assert!(WindCorrectionTable::from_bytes(&b).is_none());
        }
    }

    #[test]
    fn rejects_length_mismatch() {
        let b = golden();
        assert!(WindCorrectionTable::from_bytes(&b[..b.len() - 1]).is_none());
        assert!(WindCorrectionTable::from_bytes(&b[..9]).is_none());
        let mut longer = b.clone();
        longer.push(0);
        assert!(WindCorrectionTable::from_bytes(&longer).is_none());
    }

    #[test]
    fn rejects_too_many_rows() {
        let mut body = vec![3u8, 11];
        body.extend(std::iter::repeat_n(0u8, 17 * 11));
        assert!(WindCorrectionTable::from_bytes(&with_body(&body)).is_none());
    }

    #[test]
    fn decodes_empty_disabled_table() {
        let t = WindCorrectionTable::from_bytes(&with_body(&[2, 0])).unwrap();
        assert!(!t.enabled);
        assert!(t.rows.is_empty());
        assert_eq!(t.table_id, 0x73EF707D);
    }
}
