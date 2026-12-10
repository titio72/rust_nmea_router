use std::fmt;

use super::pgn59904::IsoRequest;
use super::pgn60928::AddressClaim;
use super::pgn126992::NMEASystemTime;
use super::pgn126996::ProductInformation;
use super::pgn127250::VesselHeading;
use super::pgn127251::RateOfTurn;
use super::pgn127257::Attitude;
use super::pgn127488::EngineRapidUpdate;
use super::pgn128259::SpeedWaterReferenced;
use super::pgn128267::WaterDepth;
use super::pgn129025::PositionRapidUpdate;
use super::pgn129026::CogSogRapidUpdate;
use super::pgn129029::GnssPositionData;
use super::pgn129284::NavigationData;
use super::pgn129539::GnssDops;
use super::pgn129038::AisClassAPositionReport;
use super::pgn129039::AisClassBPositionReport;
use super::pgn129040::AisClassBExtPositionReport;
use super::pgn129041::AisAtonReport;
use super::pgn129793::AisUtcDateReport;
use super::pgn129794::AisClassAStaticData;
use super::pgn129809::AisClassBStaticDataPartA;
use super::pgn129810::AisClassBStaticDataPartB;
use super::pgn130306::WindData;
use super::pgn130310::EnvironmentalParameters;
use super::pgn130312::Temperature;
use super::pgn130313::Humidity;
use super::pgn130314::ActualPressure;
use super::pgn130900::WindCorrectionTable;

fn format_data_bytes(data: &[u8]) -> String {
    data.iter()
        .map(|b| format!("{:02X}", b))
        .collect::<Vec<_>>()
        .join(" ")
}

// Enum to hold any decoded message type
#[derive(Debug, Clone)]
pub enum N2kMessage {
    IsoRequest(IsoRequest),
    AddressClaim(AddressClaim),
    NMEASystemTime(NMEASystemTime),
    ProductInformation(ProductInformation),
    VesselHeading(VesselHeading),
    RateOfTurn(RateOfTurn),
    Attitude(Attitude),
    EngineRapidUpdate(EngineRapidUpdate),
    SpeedWaterReferenced(SpeedWaterReferenced),
    WaterDepth(WaterDepth),
    PositionRapidUpdate(PositionRapidUpdate),
    CogSogRapidUpdate(CogSogRapidUpdate),
    GnssPositionData(GnssPositionData),
    NavigationData(NavigationData),
    GnssDops(GnssDops),
    WindData(WindData),
    WindCorrectionTable(WindCorrectionTable),
    EnvironmentalParameters(EnvironmentalParameters),
    Temperature(Temperature),
    Humidity(Humidity),
    ActualPressure(ActualPressure),
    AisClassAPositionReport(AisClassAPositionReport),
    AisClassBPositionReport(AisClassBPositionReport),
    AisClassBExtPositionReport(AisClassBExtPositionReport),
    AisAtonReport(AisAtonReport),
    AisUtcDateReport(AisUtcDateReport),
    AisClassAStaticData(AisClassAStaticData),
    AisClassBStaticDataPartA(AisClassBStaticDataPartA),
    AisClassBStaticDataPartB(AisClassBStaticDataPartB),
    Unknown(u32, Vec<u8>),
}

impl N2kMessage {
    pub fn from_pgn(pgn: u32, data: &[u8]) -> Self {
        match pgn {
            59904 => IsoRequest::from_bytes(data)
                .map(N2kMessage::IsoRequest)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            60928 => AddressClaim::from_bytes(data)
                .map(N2kMessage::AddressClaim)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            126992 => NMEASystemTime::from_bytes(data)
                .map(N2kMessage::NMEASystemTime)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            126996 => ProductInformation::from_bytes(data)
                .map(N2kMessage::ProductInformation)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            127250 => VesselHeading::from_bytes(data)
                .map(N2kMessage::VesselHeading)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            127251 => RateOfTurn::from_bytes(data)
                .map(N2kMessage::RateOfTurn)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            127257 => Attitude::from_bytes(data)
                .map(N2kMessage::Attitude)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            127488 => EngineRapidUpdate::from_bytes(data)
                .map(N2kMessage::EngineRapidUpdate)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            128259 => SpeedWaterReferenced::from_bytes(data)
                .map(N2kMessage::SpeedWaterReferenced)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            128267 => WaterDepth::from_bytes(data)
                .map(N2kMessage::WaterDepth)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129025 => PositionRapidUpdate::from_bytes(data)
                .map(N2kMessage::PositionRapidUpdate)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129026 => CogSogRapidUpdate::from_bytes(data)
                .map(N2kMessage::CogSogRapidUpdate)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129029 => GnssPositionData::from_bytes(data)
                .map(N2kMessage::GnssPositionData)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129284 => NavigationData::from_bytes(data)
                .map(N2kMessage::NavigationData)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129539 => GnssDops::from_bytes(data)
                .map(N2kMessage::GnssDops)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129038 => AisClassAPositionReport::from_bytes(data)
                .map(N2kMessage::AisClassAPositionReport)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129039 => AisClassBPositionReport::from_bytes(data)
                .map(N2kMessage::AisClassBPositionReport)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129040 => AisClassBExtPositionReport::from_bytes(data)
                .map(N2kMessage::AisClassBExtPositionReport)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129041 => AisAtonReport::from_bytes(data)
                .map(N2kMessage::AisAtonReport)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129793 => AisUtcDateReport::from_bytes(data)
                .map(N2kMessage::AisUtcDateReport)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129794 => AisClassAStaticData::from_bytes(data)
                .map(N2kMessage::AisClassAStaticData)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129809 => AisClassBStaticDataPartA::from_bytes(data)
                .map(N2kMessage::AisClassBStaticDataPartA)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            129810 => AisClassBStaticDataPartB::from_bytes(data)
                .map(N2kMessage::AisClassBStaticDataPartB)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            130306 => WindData::from_bytes(data)
                .map(N2kMessage::WindData)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            130900 => WindCorrectionTable::from_bytes(data)
                .map(N2kMessage::WindCorrectionTable)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            130310 => EnvironmentalParameters::from_bytes(data)
                .map(N2kMessage::EnvironmentalParameters)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            130312 => Temperature::from_bytes(data)
                .map(N2kMessage::Temperature)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            130313 => Humidity::from_bytes(data)
                .map(N2kMessage::Humidity)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            130314 => ActualPressure::from_bytes(data)
                .map(N2kMessage::ActualPressure)
                .unwrap_or(N2kMessage::Unknown(pgn, data.to_vec())),
            _ => N2kMessage::Unknown(pgn, data.to_vec()),
        }
    }
}

impl fmt::Display for N2kMessage {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            N2kMessage::IsoRequest(msg) => write!(f, "{}", msg),
            N2kMessage::AddressClaim(msg) => write!(f, "{}", msg),
            N2kMessage::NMEASystemTime(msg) => write!(f, "{}", msg),
            N2kMessage::ProductInformation(msg) => write!(f, "{}", msg),
            N2kMessage::VesselHeading(msg) => write!(f, "{}", msg),
            N2kMessage::RateOfTurn(msg) => write!(f, "{}", msg),
            N2kMessage::Attitude(msg) => write!(f, "{}", msg),
            N2kMessage::EngineRapidUpdate(msg) => write!(f, "{}", msg),
            N2kMessage::SpeedWaterReferenced(msg) => write!(f, "{}", msg),
            N2kMessage::WaterDepth(msg) => write!(f, "{}", msg),
            N2kMessage::PositionRapidUpdate(msg) => write!(f, "{}", msg),
            N2kMessage::CogSogRapidUpdate(msg) => write!(f, "{}", msg),
            N2kMessage::GnssPositionData(msg) => write!(f, "{}", msg),
            N2kMessage::NavigationData(msg) => write!(f, "{}", msg),
            N2kMessage::GnssDops(msg) => write!(f, "{}", msg),
            N2kMessage::WindData(msg) => write!(f, "{}", msg),
            N2kMessage::WindCorrectionTable(msg) => write!(f, "{}", msg),
            N2kMessage::EnvironmentalParameters(msg) => write!(f, "{}", msg),
            N2kMessage::Temperature(msg) => write!(f, "{}", msg),
            N2kMessage::Humidity(msg) => write!(f, "{}", msg),
            N2kMessage::ActualPressure(msg) => write!(f, "{}", msg),
            N2kMessage::AisClassAPositionReport(msg) => write!(f, "{}", msg),
            N2kMessage::AisClassBPositionReport(msg) => write!(f, "{}", msg),
            N2kMessage::AisClassBExtPositionReport(msg) => write!(f, "{}", msg),
            N2kMessage::AisAtonReport(msg) => write!(f, "{}", msg),
            N2kMessage::AisUtcDateReport(msg) => write!(f, "{}", msg),
            N2kMessage::AisClassAStaticData(msg) => write!(f, "{}", msg),
            N2kMessage::AisClassBStaticDataPartA(msg) => write!(f, "{}", msg),
            N2kMessage::AisClassBStaticDataPartB(msg) => write!(f, "{}", msg),
            N2kMessage::Unknown(_pgn, data) => {
                write!(f, "      Raw data: [{}]", format_data_bytes(data))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_pgn_decodes_iso_request_and_address_claim() {
        assert!(matches!(
            N2kMessage::from_pgn(59904, &[0x14, 0xF0, 0x01]),
            N2kMessage::IsoRequest(r) if r.requested_pgn == 126996
        ));
        assert!(matches!(
            N2kMessage::from_pgn(60928, &[0x58, 0x87, 0xb0, 0x2f, 0x00, 0x82, 0xaa, 0xc0]),
            N2kMessage::AddressClaim(c) if c.name.manufacturer_code == 381
        ));
        // Malformed frames fall back to Unknown rather than panicking
        assert!(matches!(N2kMessage::from_pgn(60928, &[0u8; 7]), N2kMessage::Unknown(60928, _)));
        assert!(matches!(N2kMessage::from_pgn(59904, &[0u8; 2]), N2kMessage::Unknown(59904, _)));
    }

    #[test]
    fn from_pgn_decodes_product_information() {
        let mut b = vec![0xFFu8; 134];
        b[4..10].copy_from_slice(b"CORTEX");
        assert!(matches!(
            N2kMessage::from_pgn(126996, &b),
            N2kMessage::ProductInformation(p) if p.model_id == "CORTEX"
        ));
        assert!(matches!(N2kMessage::from_pgn(126996, &[0u8; 133]), N2kMessage::Unknown(126996, _)));
    }
}
