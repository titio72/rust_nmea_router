// Vessel Monitoring & Status Tracking
// Core business logic for processing NMEA2000 messages and maintaining vessel state.
// Unit standards: Speed in knots, distance in nautical miles, positions in decimal degrees.
// Important: Never call now() in this module except in event handlers. Timestamps are parameters.
// See: AGENTS.md for conventions and calculation methods (Haversine, angle averaging, etc.)
//
use crate::mooring_detection::MooringDetectionQueue;
use crate::position_utils::{Position, PositionQueue, PositionSample};
use crate::utilities::{average_angle, calculate_true_wind, EngineStatus, TimedQueue};
use crate::wind_correction::majority_correction_tag;
use nmea2k::pgns::{CogSogRapidUpdate, HeadingReference, PositionRapidUpdate};
use std::time::{Duration, Instant};

const MOORING_DETECTION_WINDOW: Duration = Duration::from_secs(180); // 3 minutes
const MOORING_POSITION_REFERENCE_WINDOW: Duration = Duration::from_secs(600); // 10 minutes
const MOORING_THRESHOLD_METERS: f64 = 45.0; // 45 meters radius
const MOORING_THRESHOLD_VMG_KNOTS: f64 = 0.25; // 0.25 knots
const MOORING_ACCURACY: f64 = 0.85; // 85% of positions within threshold
const MAX_VALID_SOG_KN: f64 = 25.0; // 25 knots (noise filter)
const MAX_POSITION_DEVIATION_METERS: f64 = 100.0; // Maximum distance from median (noise filter)
const MIN_SAMPLES_FOR_VALIDATION: usize = 10; // Minimum samples required for validation
const TIME_WINDOW_POSITION_NOISE_FILTER: Duration = Duration::from_secs(10); // 10 seconds
// Departure backfill: recording the path travelled while the departure was being detected
const DEPARTURE_RADIUS_METERS: f64 = 15.0; // Within this of the resting position = not left yet
const MAX_BACKFILL_LOOKBACK: Duration = Duration::from_secs(300);
const MIN_REST_BEFORE_BACKFILL: Duration = MOORING_DETECTION_WINDOW;
const MAX_POSITION_GAP: Duration = Duration::from_secs(30); // A longer gap voids the rest period

#[derive(Debug, Clone)]
pub struct VesselStatus {
    pub current_position: Position,
    pub median_position: Option<Position>,
    pub number_of_samples: usize,
    pub max_speed_kn: f64, // Knots
    pub is_moored: bool,
    pub engine_on: EngineStatus,
    pub wind_speed_kn: Option<f64>,
    #[allow(dead_code)] // Used in database writes but not in internal logic
    pub max_wind_speed_kn: Option<f64>,
    pub wind_speed_variance: Option<f64>,
    pub wind_angle_deg: Option<f64>,
    pub wind_angle_variance: Option<f64>,
    pub apparent_wind_speed_kn: Option<f64>,
    pub apparent_wind_angle_deg: Option<f64>,
    pub average_heading_deg: Option<f64>,
    /// Majority PGN 130306 correction tag of the period (`table_id & 0x0F`); `None` = uncorrected.
    pub wind_correction_tag: Option<u8>,
    /// The correction table that tag resolves to. The monitor leaves it `None`; the router
    /// loop fills it from the `WindCorrectionTracker` before the report is written.
    pub wind_correction_table_id: Option<u32>,
    pub timestamp: Instant,
    pub period: Duration,
}

pub struct VesselVector {
    #[allow(dead_code)]
    pub position_1: Position,
    #[allow(dead_code)]
    pub position_2: Position,
    pub delta_time_ms: u64,
    pub distance_nm: f64,
    pub course_deg: f64,
}

impl VesselVector {
    pub fn average_speed_kn(&self) -> f64 {
        if self.delta_time_ms > 0 {
            self.distance_nm / (self.delta_time_ms as f64 / 3600000.0)
        } else {
            0.0
        }
    }
}

impl VesselStatus {
    pub fn is_valid(&self) -> bool {
        self.number_of_samples > 0
    }

    pub fn get_effective_position(&self) -> Position {
        if self.is_moored {
            if let Some(median_pos) = self.median_position {
                return median_pos;
            }
        }
        self.current_position
    }

    pub fn get_vector_from(&self, position: Position, timestamp: Instant) -> Option<VesselVector> {
        let position_1 = position;
        let position_2 = self.get_effective_position();
        let distance_nm = position_1.distance_to_nm(&position_2);
        let course_from_deg = position_1.course_from_deg(&position_2);
        let time_msecs = self.timestamp.duration_since(timestamp).as_millis() as u64;
        Some(VesselVector {
            position_1,
            position_2,
            delta_time_ms: time_msecs,
            distance_nm,
            course_deg: course_from_deg,
        })
    }
}

#[derive(Debug)]
pub struct VesselMonitor {
    status_report_period: Duration,
    status_report_moored_period: Duration,
    positions: PositionQueue,
    speeds: TimedQueue<f64>,
    vmg_for_mooring: MooringDetectionQueue,
    wind_speeds: TimedQueue<f64>,
    wind_angles: TimedQueue<f64>,
    apparent_wind_speeds: TimedQueue<f64>,
    apparent_wind_angles: TimedQueue<f64>,
    wind_correction_tags: TimedQueue<Option<u8>>,
    headings: TimedQueue<f64>,
    last_event_time: Instant,
    engine_on: EngineStatus,
    engine_pending_status: Option<EngineStatus>,
    engine_pending_since: Option<Instant>,
    status_report_ready: bool,
    first_report: bool,
    mooring_status: Option<bool>, // None = unknown, Some(true) = moored, Some(false) = underway
    rest_since: Option<Instant>,  // Start of the current uninterrupted moored period
    history_since: Option<Instant>, // First position after startup or the last position gap
    departure_pending: bool,      // The boat left after a real rest and has not been backfilled
    last_report_at: Option<Instant>, // Timestamp of the last generated report
}

impl VesselMonitor {
    pub fn new(status_report_period: Duration, status_report_moored_period: Duration) -> Self {
        let now = Instant::now();
        let time_window_secs = std::cmp::max(
            std::cmp::max(
                status_report_moored_period.as_secs(),
                status_report_period.as_secs(),
            ),
            MOORING_POSITION_REFERENCE_WINDOW.as_secs(),
        ) + 30;
        let sample_age_window = Duration::from_secs(time_window_secs);
        VesselMonitor {
            status_report_period,
            status_report_moored_period,
            positions: PositionQueue::new(sample_age_window),
            speeds: TimedQueue::new(sample_age_window),
            vmg_for_mooring: MooringDetectionQueue::new(
                MOORING_DETECTION_WINDOW,
                MOORING_ACCURACY,
                MOORING_THRESHOLD_VMG_KNOTS,
            ),
            wind_speeds: TimedQueue::new(sample_age_window),
            wind_angles: TimedQueue::new(sample_age_window),
            apparent_wind_speeds: TimedQueue::new(sample_age_window),
            apparent_wind_angles: TimedQueue::new(sample_age_window),
            wind_correction_tags: TimedQueue::new(sample_age_window),
            headings: TimedQueue::new(sample_age_window),
            last_event_time: now,
            engine_on: EngineStatus::Unknown,
            engine_pending_status: None,
            engine_pending_since: None,
            status_report_ready: false,
            first_report: true,
            mooring_status: None,
            rest_since: None,
            history_since: None,
            departure_pending: false,
            last_report_at: None,
        }
    }

    /// Process a position rapid update message
    /// Expected maximum rate is 10 Hz
    pub fn process_position(&mut self, position_msg: &PositionRapidUpdate, timestamp: Instant) {
        let position = Position {
            latitude: position_msg.latitude,
            longitude: position_msg.longitude,
        };

        let median_position = self.positions.get_rolling_median_position(
            TIME_WINDOW_POSITION_NOISE_FILTER,
            MIN_SAMPLES_FOR_VALIDATION,
            timestamp,
        );

        // if we have enough samples, validate against median and reject if too far
        if let Some(median) = median_position.1 {
            let distance = position.distance_to_nm(&median) * 1852.0; // Convert nm to meters
            if distance > MAX_POSITION_DEVIATION_METERS {
                return; // Reject noisy position
            }
        }

        let after_gap = self
            .positions
            .get_latest_position_timestamp()
            .is_some_and(|last| timestamp.saturating_duration_since(last) > MAX_POSITION_GAP);

        self.positions.add_sample(position, timestamp);

        let moored = self.is_moored(timestamp);
        if after_gap || self.history_since.is_none() {
            self.history_since = Some(timestamp);
            self.rest_since = None;
            self.departure_pending = false;
        }
        self.update_departure_state(moored, timestamp);

        if self.should_generate_event(timestamp, moored) {
            self.status_report_ready = true;
        }
    }

    /// Latches `departure_pending` when the boat stops being moored after a rest long enough
    /// to be genuine (not startup noise or a brief flicker).
    ///
    /// A rest only starts counting once the uninterrupted position history covers the whole
    /// reference window: before that, the reference is the median of a short track, so a boat
    /// moving slowly since a restart or a GPS dropout reads as moored without having stopped.
    fn update_departure_state(&mut self, moored: bool, now: Instant) {
        let history_complete = self.history_since.is_some_and(|since| {
            now.saturating_duration_since(since) >= MOORING_POSITION_REFERENCE_WINDOW
        });
        if moored {
            if history_complete {
                self.rest_since.get_or_insert(now);
            }
            self.departure_pending = false;
        } else if let Some(since) = self.rest_since.take() {
            self.departure_pending = now.saturating_duration_since(since) >= MIN_REST_BEFORE_BACKFILL;
        }
    }

    /// Process a COG & SOG rapid update message
    /// Expected maximum rate is 10 Hz
    pub fn process_cog_sog(&mut self, cog_sog_msg: &CogSogRapidUpdate, timestamp: Instant) {
        let Some(sog_kn) = cog_sog_msg.sog_knots() else {
            return; // SOG not available
        };

        // Noise filter: Reject unrealistic SOG values (> 25 knots)
        if sog_kn > MAX_VALID_SOG_KN {
            return; // Reject noisy speed reading
        }

        // calculate VMG for mooring detection
        // we use the vmg because the vessel moves sideways at anchor or moored (in the latter case, it does not move at all)
        if let (Some(last_heading), Some(cog_deg)) =
            (self.headings.get_latest(), cog_sog_msg.cog_degrees())
        {
            let vmg_kn = sog_kn * (cog_deg - last_heading).to_radians().cos();
            self.vmg_for_mooring.add_sample(vmg_kn, timestamp);
        } else {
            // No valid heading or COG available (receivers commonly drop COG when stationary), cannot calculate VMG for mooring detection, but the raw sog is almost as good as an approximation for mooring detection, so we can still add the speed sample to the mooring detection queue
            self.vmg_for_mooring.add_sample(sog_kn, timestamp);
        }

        // Update mooring status based on VMG
        let new_status = Some(self.vmg_for_mooring.is_stationary(timestamp));
        if new_status != self.mooring_status {
            self.mooring_status = new_status;
            tracing::info!("Mooring status changed: {:?}", self.mooring_status);
        }

        self.speeds.add_sample(sog_kn, timestamp);
    }

    /// Process a wind data message
    /// Expected maximum rate is 10 Hz
    fn process_wind(&mut self, wind_msg: &nmea2k::pgns::WindData, timestamp: Instant) {
        // Both the apparent-wind record and the true-wind calculation below assume an
        // apparent reading; true/ground-referenced wind messages on the bus are ignored.
        if !matches!(wind_msg.reference, nmea2k::pgns::WindReference::Apparent) {
            return;
        }
        let wind_speed_kn = wind_msg.speed_knots(); // knots
        let wind_angle_deg = wind_msg.angle.to_degrees();
        self.apparent_wind_speeds.add_sample(wind_speed_kn, timestamp);
        self.apparent_wind_angles.add_sample(
            crate::utilities::normalize0_360(wind_angle_deg),
            timestamp,
        );
        self.wind_correction_tags.add_sample(wind_msg.correction_tag, timestamp);
        // verify if the speed sample is recent enough
        let speed_sample = self.speeds.get_latest_sample();
        if let Some(speed) = speed_sample {
            if speed.timestamp + Duration::from_secs(5) < timestamp {
                // the speed sample is not recent enough - calculation of true wind not possible
            } else {
                let (true_wind_speed_kn, true_wind_angle_deg) =
                    calculate_true_wind(wind_speed_kn, wind_angle_deg, speed.value);
                //println!("Calculated true wind: speed {:.3} kn, angle {:.3} deg (apparent speed {:.3} kn, angle {:.3} deg, boat speed {:.3} kn)", true_wind_speed_kn, true_wind_angle_deg, wind_speed_kn, wind_angle_deg, speed.value);
                self.wind_speeds.add_sample(true_wind_speed_kn, timestamp);
                self.wind_angles.add_sample(
                    crate::utilities::normalize0_360(true_wind_angle_deg),
                    timestamp,
                );
            }
        }
    }

    /// Process engine rapid update to determine engine status
    /// Expected maximum rate is 1 Hz
    pub fn process_engine(
        &mut self,
        engine_msg: &nmea2k::pgns::EngineRapidUpdate,
        timestamp: Instant,
    ) {
        // Determine engine status from RPM: > 50 = on, <= 50 = off, missing/invalid = unknown
        let new_status = match engine_msg.engine_speed {
            Some(rpm) if rpm > 50.0 => EngineStatus::On,
            Some(rpm) if rpm <= 50.0 => EngineStatus::Off,
            _ => EngineStatus::Unknown,
        };
        if new_status == self.engine_on {
            // Stable — clear any pending transition
            self.engine_pending_status = None;
            self.engine_pending_since = None;
        } else {
            // Status differs from current — apply 5-second hysteresis
            if self.engine_pending_status == Some(new_status) {
                // Pending transition has been consistent long enough
                if self
                    .engine_pending_since
                    .is_some_and(|t| timestamp.duration_since(t) >= Duration::from_secs(5))
                {
                    self.engine_on = new_status;
                    self.engine_pending_status = None;
                    self.engine_pending_since = None;
                }
            } else {
                // Start tracking a new candidate transition
                self.engine_pending_status = Some(new_status);
                self.engine_pending_since = Some(timestamp);
            }
        }
    }

    /// Process vessel heading message
    /// Expected maximum rate is 10 Hz
    pub fn process_heading(
        &mut self,
        heading_msg: &nmea2k::pgns::VesselHeading,
        timestamp: Instant,
    ) {
        if heading_msg.reference == HeadingReference::Magnetic {
            // For magnetic heading, we would need to apply variation correction
            // For simplicity, we skip magnetic headings in this implementation
            if let Some(pos) = self.positions.get_latest_position() {
                let heading_deg = heading_msg.heading.to_degrees();
                let var = crate::utilities::get_variation_deg(
                    pos.latitude,
                    pos.longitude,
                    chrono::Utc::now(),
                )
                .unwrap_or(0.0);
                let true_heading_deg = crate::utilities::normalize0_360(heading_deg + var);
                self.headings.add_sample(true_heading_deg, timestamp);
            } else {
                // No position available to calculate variation, but better magnetic than nothing
                self.headings
                    .add_sample(heading_msg.heading.to_degrees(), timestamp);
            }
        }
    }

    /// Check if it's time to generate a status event
    fn should_generate_event(&self, now: Instant, moored: bool) -> bool {
        let period = if !moored || self.first_report {
            // in case we are moored, but it's the first report, use the regular reporting period so we have a status asap
            self.status_report_period
        } else {
            self.status_report_moored_period
        };
        now.duration_since(self.last_event_time) >= period
            && self.positions.len() >= MIN_SAMPLES_FOR_VALIDATION
    }

    pub fn is_moored(&self, now: Instant) -> bool {
        // VMG alone is unreliable at anchor: COG becomes noisy/near-random once SOG drops
        // near the GPS receiver's noise floor, so the VMG projection can stay above threshold
        // even though the boat isn't actually going anywhere. Position stability is immune to
        // that noise (it looks at net displacement, not instantaneous course), so treat the
        // vessel as moored if either signal indicates it.
        self.vmg_for_mooring.is_stationary(now)
            || self.positions.is_stationary(
                MOORING_DETECTION_WINDOW,
                MOORING_POSITION_REFERENCE_WINDOW,
                MIN_SAMPLES_FOR_VALIDATION,
                MOORING_ACCURACY,
                MOORING_THRESHOLD_METERS,
                now,
            )
    }

    /// The reports due at `now`, oldest first: empty if none is due, otherwise the current
    /// status, preceded by the backfilled departure path when the boat has just left.
    pub fn generate_reports(&mut self, now: Instant) -> Vec<VesselStatus> {
        if !self.status_report_ready {
            return Vec::new();
        }

        // The window slides with `now`, so the departure can show here before any position
        // message has latched it (Auto On asks on whichever message detected it).
        let moored = self.is_moored(now);
        self.update_departure_state(moored, now);

        // Built before the current status, which moves `last_report_at` forward.
        let mut reports = if self.departure_pending && !moored {
            self.departure_pending = false;
            self.departure_backfill(now)
        } else {
            Vec::new()
        };
        reports.extend(self.generate_status(now));
        reports
    }

    /// Reports for the stretch between leaving the mooring and `now`: a closing moored report
    /// at the departure instant, then one underway report per reporting period.
    fn departure_backfill(&self, now: Instant) -> Vec<VesselStatus> {
        let lookback_start = now.checked_sub(MAX_BACKFILL_LOOKBACK);
        let Some(from) = lookback_start
            .max(self.last_report_at)
            .or_else(|| self.positions.get_earliest_position_timestamp())
        else {
            return Vec::new();
        };
        let (_, Some(resting)) = self.positions.get_rolling_median_position(
            MOORING_POSITION_REFERENCE_WINDOW,
            MIN_SAMPLES_FOR_VALIDATION,
            now,
        ) else {
            return Vec::new();
        };
        let Some((departure, at_rest)) =
            self.positions
                .departure_sample(from, now, resting, DEPARTURE_RADIUS_METERS)
        else {
            return Vec::new();
        };

        let mut closing = self.status_for_interval(from, departure, true);
        if at_rest {
            closing.median_position = Some(resting);
        }
        let mut reports = vec![closing];

        // Stop half a period short of `now`, which the current status covers.
        let mut previous = departure.timestamp;
        let mut boundary = previous + self.status_report_period;
        while boundary + self.status_report_period / 2 <= now {
            if let Some(&sample) = self
                .positions
                .samples_between(previous, boundary)
                .next_back()
            {
                reports.push(self.status_for_interval(previous, sample, false));
                previous = sample.timestamp;
            }
            boundary += self.status_report_period;
        }
        reports
    }

    /// A status for the past interval `(from, to.timestamp]`, ending at position `to`.
    /// The engine status is the current one: no history of it is kept.
    fn status_for_interval(&self, from: Instant, to: PositionSample, is_moored: bool) -> VesselStatus {
        let until = to.timestamp;
        let mean = |values: Vec<f64>| {
            (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
        };
        let angle_mean = |values: Vec<f64>| (!values.is_empty()).then(|| average_angle(&values));
        let max = |values: Vec<f64>| values.into_iter().reduce(f64::max);

        VesselStatus {
            current_position: to.position,
            median_position: None,
            number_of_samples: self.positions.samples_between(from, until).count(),
            max_speed_kn: max(self.speeds.values_between(from, until)).unwrap_or(0.0),
            is_moored,
            engine_on: self.engine_on,
            wind_speed_kn: mean(self.wind_speeds.values_between(from, until)),
            max_wind_speed_kn: max(self.wind_speeds.values_between(from, until)),
            wind_speed_variance: None,
            wind_angle_deg: angle_mean(self.wind_angles.values_between(from, until)),
            wind_angle_variance: None,
            apparent_wind_speed_kn: mean(self.apparent_wind_speeds.values_between(from, until)),
            apparent_wind_angle_deg: angle_mean(
                self.apparent_wind_angles.values_between(from, until),
            ),
            average_heading_deg: angle_mean(self.headings.values_between(from, until)),
            wind_correction_tag: majority_correction_tag(
                &self.wind_correction_tags.values_between(from, until),
            ),
            wind_correction_table_id: None,
            timestamp: until,
            period: until.saturating_duration_since(from),
        }
    }

    /// Generate the status event for the current reporting period
    fn generate_status(&mut self, now: Instant) -> Option<VesselStatus> {
        if !self.status_report_ready {
            return None;
        }

        self.status_report_ready = false;

        self.last_event_time = now;

        let current_position = self.positions.get_latest_position().unwrap();
        let start_sampling_time = self
            .positions
            .get_earliest_position_timestamp()
            .unwrap_or(now);
        let (number_of_samples, median_position) = self.positions.get_rolling_median_position(
            self.status_report_period,
            MIN_SAMPLES_FOR_VALIDATION,
            now,
        );
        let max_speed_kn = self
            .speeds
            .get_max(self.status_report_period, now)
            .unwrap_or(0.0);
        let is_moored = self.is_moored(now);
        let wind_speed_kn = self.wind_speeds.get_average(self.status_report_period, now);
        let wind_angle_deg = self
            .wind_angles
            .get_average_as_angle_deg(self.status_report_period, now);
        let max_wind_speed_kn = self.wind_speeds.get_max(self.status_report_period, now);
        let apparent_wind_speed_kn = self
            .apparent_wind_speeds
            .get_average(self.status_report_period, now);
        let apparent_wind_angle_deg = self
            .apparent_wind_angles
            .get_average_as_angle_deg(self.status_report_period, now);

        let average_heading = self
            .headings
            .get_average_as_angle_deg(self.status_report_period, now);
        // Use the timestamp of the last position in the buffer, or current time if no positions
        let timestamp = self.positions.get_latest_position_timestamp().unwrap();

        self.first_report = false;
        self.last_report_at = Some(timestamp);

        Some(VesselStatus {
            current_position,
            median_position,
            number_of_samples,
            max_speed_kn,
            is_moored,
            engine_on: self.engine_on,
            timestamp,
            period: now.duration_since(start_sampling_time),
            wind_speed_kn,
            max_wind_speed_kn,
            wind_speed_variance: None, // Variance calculation not implemented
            wind_angle_deg,
            wind_angle_variance: None, // Variance calculation not implemented
            apparent_wind_speed_kn,
            apparent_wind_angle_deg,
            average_heading_deg: average_heading,
            wind_correction_tag: majority_correction_tag(
                &self
                    .wind_correction_tags
                    .values_since(self.status_report_period, now),
            ),
            wind_correction_table_id: None,
        })
    }
}

impl nmea2k::MessageHandler for VesselMonitor {
    fn handle_message(&mut self, frame: &nmea2k::N2kFrame, timestamp: std::time::Instant) {
        match &frame.message {
            nmea2k::pgns::N2kMessage::WindData(wind) => {
                self.process_wind(wind, timestamp);
            }
            nmea2k::pgns::N2kMessage::PositionRapidUpdate(pos) => {
                self.process_position(pos, timestamp);
            }
            nmea2k::pgns::N2kMessage::CogSogRapidUpdate(cog_sog) => {
                self.process_cog_sog(cog_sog, timestamp);
            }
            nmea2k::pgns::N2kMessage::EngineRapidUpdate(engine) => {
                self.process_engine(engine, timestamp);
            }
            nmea2k::pgns::N2kMessage::VesselHeading(heading) => {
                self.process_heading(heading, timestamp);
            }
            _ => {} // Ignore messages we're not interested in
        }
    }
}

impl Default for VesselMonitor {
    fn default() -> Self {
        Self::new(Duration::from_secs(30), Duration::from_secs(300))
    }
}

#[cfg(test)]
mod tests {
    use nmea2k::pgns::WindData;

    fn make_speed_sample(monitor: &mut VesselMonitor, sog_kn: f64, now: std::time::Instant) {
        // Helper to inject a speed sample
        // SOG in knots, convert to m/s for the message (1 kn = 0.514444 m/s)
        let sog_ms = sog_kn * 0.514444;
        let mut data = [0u8; 8];
        // SOG is at bytes 4-5 as u16, in cm/s
        let sog_cmps = (sog_ms * 100.0) as u16;
        data[4] = (sog_cmps & 0xFF) as u8;
        data[5] = (sog_cmps >> 8) as u8;
        let cog_sog_msg = CogSogRapidUpdate::from_bytes(&data).unwrap();
        monitor.process_cog_sog(&cog_sog_msg, now);
    }

    fn make_wind_sample(
        monitor: &mut VesselMonitor,
        speed_kn: f64,
        angle_deg: f64,
        now: std::time::Instant,
    ) {
        // For test diagnosis: print the encoded and decoded values
        let speed_mps = speed_kn * 0.514444;
        let angle_rad = angle_deg.to_radians();
        println!(
            "Encoding wind: {} kn ({:.3} m/s), angle {} deg ({:.3} rad)",
            speed_kn, speed_mps, angle_deg, angle_rad
        );
        let wind_msg = WindData::new_apparent(speed_mps, angle_rad);
        // Removed print statement for wind_msg
        monitor.process_wind(&wind_msg, now);
    }

    #[test]
    fn test_wind_sample_ignored_if_no_recent_speed() {
        let mut monitor = VesselMonitor::default();
        let base_time = Instant::now();

        // Add position samples using simulated time
        for i in 0..10 {
            let position_msg = PositionRapidUpdate {
                pgn: 129025,
                latitude: 45.0,
                longitude: -122.0,
            };
            let timestamp = base_time + Duration::from_millis(i * 10);
            monitor.process_position(&position_msg, timestamp);
        }
        // No speed sample yet
        make_wind_sample(
            &mut monitor,
            10.0,
            90.0,
            base_time + Duration::from_millis(100),
        );
        // Wind buffer should remain empty
        assert_eq!(monitor.wind_speeds.len(), 0);
    }

    /// Raw PGN 130306 payload, so tests can build a non-apparent wind reference.
    fn wind_with_reference(speed_kn: f64, angle_deg: f64, reference: u8) -> WindData {
        let speed = ((speed_kn * 0.514444) / 0.01).round() as u16;
        let angle = (angle_deg.to_radians() / 0.0001).round() as u16;
        let [s0, s1] = speed.to_le_bytes();
        let [a0, a1] = angle.to_le_bytes();
        WindData::from_bytes(&[0, s0, s1, a0, a1, reference, 0xFF, 0xFF]).unwrap()
    }

    #[test]
    fn test_apparent_wind_recorded_without_boat_speed() {
        let mut monitor = VesselMonitor::default();
        for i in 0..10 {
            let position_msg = PositionRapidUpdate {
                pgn: 129025,
                latitude: 45.0,
                longitude: -122.0,
            };
            monitor.process_position(&position_msg, Instant::now() + Duration::from_millis(i));
        }
        // No speed sample: true wind can't be computed, apparent wind is still recorded.
        // 350° and 10° straddle the bow: the circular mean is 0°, not 180°.
        make_wind_sample(&mut monitor, 10.0, 350.0, Instant::now());
        make_wind_sample(&mut monitor, 14.0, 10.0, Instant::now());
        monitor.status_report_ready = true;

        let status = monitor.generate_status(Instant::now()).unwrap();
        assert!(status.wind_speed_kn.is_none());
        let aws = status.apparent_wind_speed_kn.unwrap();
        assert!((aws - 12.0).abs() < 0.05, "AWS {aws}");
        let awa = status.apparent_wind_angle_deg.unwrap();
        assert!(awa < 0.1 || awa > 359.9, "AWA {awa}");
    }

    /// Apparent wind sample whose PGN 130306 byte 7 is `status` (0xE8 = corrected, tag 0xE).
    fn wind_with_status(status: u8) -> WindData {
        WindData::from_bytes(&[0, 0xB4, 0x01, 0xAC, 0x58, 0x02, 0x64, status]).unwrap()
    }

    fn status_with_wind_statuses(statuses: &[u8]) -> VesselStatus {
        let mut monitor = VesselMonitor::default();
        for i in 0..10 {
            let position_msg = PositionRapidUpdate { pgn: 129025, latitude: 45.0, longitude: -122.0 };
            monitor.process_position(&position_msg, Instant::now() + Duration::from_millis(i));
        }
        for &status in statuses {
            monitor.process_wind(&wind_with_status(status), Instant::now());
        }
        monitor.status_report_ready = true;
        monitor.generate_status(Instant::now()).unwrap()
    }

    #[test]
    fn test_report_carries_majority_correction_tag() {
        let status = status_with_wind_statuses(&[0xE8, 0xE8, 0xE8, 0x00, 0x00]);
        assert_eq!(status.wind_correction_tag, Some(0x0E));
        assert_eq!(status.wind_correction_table_id, None);

        let status = status_with_wind_statuses(&[0xE8, 0xE8, 0x00, 0x00]);
        assert_eq!(status.wind_correction_tag, None);

        let status = status_with_wind_statuses(&[]);
        assert_eq!(status.wind_correction_tag, None);
    }

    #[test]
    fn test_non_apparent_wind_reference_ignored() {
        let mut monitor = VesselMonitor::default();
        let now = Instant::now();
        make_speed_sample(&mut monitor, 5.0, now);
        monitor.process_wind(&wind_with_reference(10.0, 45.0, 3), now); // TrueBoat
        monitor.process_wind(&wind_with_reference(10.0, 45.0, 0), now); // TrueGroundNorth
        assert_eq!(monitor.apparent_wind_speeds.len(), 0);
        assert_eq!(monitor.wind_speeds.len(), 0);

        monitor.process_wind(&wind_with_reference(10.0, 45.0, 2), now); // Apparent
        assert_eq!(monitor.apparent_wind_speeds.len(), 1);
        assert_eq!(monitor.wind_speeds.len(), 1);
    }

    #[test]
    fn test_wind_sample_ignored_if_speed_outdated() {
        let mut monitor = VesselMonitor::default();
        let base_time = Instant::now();

        // Add position samples using simulated time
        for i in 0..10 {
            let position_msg = PositionRapidUpdate {
                pgn: 129025,
                latitude: 45.0,
                longitude: -122.0,
            };
            let timestamp = base_time + Duration::from_millis(i * 10);
            monitor.process_position(&position_msg, timestamp);
        }

        // Add a speed sample at base_time
        make_speed_sample(&mut monitor, 5.0, base_time);

        // Try to add wind sample >5s later (speed is now outdated)
        let wind_time = base_time + Duration::from_secs(6);
        make_wind_sample(&mut monitor, 10.0, 90.0, wind_time);

        // Wind buffer should remain empty because speed sample is outdated
        assert_eq!(monitor.wind_speeds.len(), 0);
    }

    #[test]
    fn test_wind_rolling_window() {
        let mut monitor = VesselMonitor::default();
        // Add position samples
        for _ in 0..10 {
            let position_msg = PositionRapidUpdate {
                pgn: 129025,
                latitude: 45.0,
                longitude: -122.0,
            };
            monitor.process_position(&position_msg, Instant::now());
        }
        // Add a speed sample
        make_speed_sample(&mut monitor, 5.0, Instant::now());
        // Add wind samples over time
        use std::time::Instant;
        let now = Instant::now();
        for i in 0..15 {
            let timestamp = now - Duration::from_secs(700 + i * 10); // Old timestamps
            make_wind_sample(&mut monitor, 10.0 + i as f64, 45.0, timestamp);
        }
        // Add another wind sample with a current timestamp
        make_wind_sample(&mut monitor, 20.0, 90.0, now);

        // Check that we have some wind samples
        assert!(
            !monitor.wind_speeds.is_empty(),
            "Expected wind speed samples"
        );

        // TimedQueue automatically cleans old samples, so only recent ones remain
        let cutoff = now - Duration::from_secs(10);
        let latest_timestamp = monitor.wind_speeds.get_latest_timestamp().unwrap();
        assert!(latest_timestamp >= cutoff, "Expected recent wind samples");
    }
    use super::*;
    use nmea2k::pgns::{CogSogRapidUpdate, PositionRapidUpdate};

    #[test]
    fn test_vessel_status_creation() {
        let mut monitor = VesselMonitor::default();
        // Add position samples to allow status generation
        for _ in 0..10 {
            let position_msg = PositionRapidUpdate {
                pgn: 129025,
                latitude: 45.0,
                longitude: -122.0,
            };
            monitor.process_position(&position_msg, Instant::now());
        }
        // Add a speed sample (required for true wind calculation)
        let boat_speed_kn = 5.0;
        make_speed_sample(&mut monitor, boat_speed_kn, Instant::now());

        // Add several wind samples
        let wind_samples = vec![(10.0, 45.0), (12.0, 50.0), (8.0, 40.0)];
        let mut expected_speeds = Vec::new();
        let mut expected_angles = Vec::new();
        for (ws, wa) in &wind_samples {
            let (tw_speed, tw_angle) =
                crate::utilities::calculate_true_wind(*ws, *wa, boat_speed_kn);
            expected_speeds.push(tw_speed);
            expected_angles.push(crate::utilities::normalize0_360(tw_angle));
            make_wind_sample(&mut monitor, *ws, *wa, Instant::now());
        }
        // Force last_event_time to the past to allow status generation
        monitor.last_event_time =
            std::time::Instant::now() - monitor.status_report_period - Duration::from_secs(1);
        monitor.status_report_ready = true; // Mark as ready for generation

        let status = monitor.generate_status(Instant::now()).unwrap();
        // Wind statistics should be present
        assert!(status.wind_speed_kn.is_some());
        assert!(status.wind_angle_deg.is_some());
        let speed = status.wind_speed_kn.unwrap();
        let angle = status.wind_angle_deg.unwrap();
        let expected_speed = expected_speeds.iter().sum::<f64>() / expected_speeds.len() as f64;
        let expected_angle = expected_angles.iter().sum::<f64>() / expected_angles.len() as f64;
        // Allow a small margin for floating point error
        println!(
            "Expected avg speed: {:.3}, got: {:.3}",
            expected_speed, speed
        );
        println!(
            "Expected avg angle: {:.3}, got: {:.3}",
            expected_angle, angle
        );
        assert!(
            (speed - expected_speed).abs() < 0.01,
            "Expected {}, got {}",
            expected_speed,
            speed
        );
        assert!(
            (angle - expected_angle).abs() < 0.1,
            "Expected {}, got {}",
            expected_angle,
            angle
        );
    }
    #[test]
    fn test_process_position() {
        let mut monitor = VesselMonitor::default();

        // Add 10 positions to meet minimum requirement
        for _ in 0..10 {
            let position_msg = PositionRapidUpdate {
                pgn: 129025,
                latitude: 45.0,
                longitude: -122.0,
            };
            monitor.process_position(&position_msg, Instant::now());
            std::thread::sleep(Duration::from_millis(50));
        }

        // Add one more position which should be accepted
        let position_msg = PositionRapidUpdate {
            pgn: 129025,
            latitude: 45.0,
            longitude: -122.0,
        };
        monitor.process_position(&position_msg, Instant::now());

        assert_eq!(monitor.positions.len(), 11);
        let pos = monitor.positions.get_latest_position().unwrap();
        assert_eq!(pos.latitude, 45.0);
        assert_eq!(pos.longitude, -122.0);
    }

    #[test]
    fn test_process_cog_sog() {
        let mut monitor = VesselMonitor::default();

        // Create a valid COG/SOG message using from_bytes
        let data = vec![
            0x01, // SID
            0x00, // COG reference (true)
            0xB8, 0x22, // COG = 8888 * 0.0001 rad ≈ 50.9°
            0xF4, 0x01, // SOG = 500 * 0.01 = 5.0 m/s
            0x00, 0x00, // Reserved
        ];
        let cog_sog_msg = CogSogRapidUpdate::from_bytes(&data).unwrap();

        monitor.process_cog_sog(&cog_sog_msg, Instant::now());

        assert_eq!(monitor.speeds.len(), 1);
    }

    #[test]
    fn test_noise_filter_rejects_high_sog() {
        let mut monitor = VesselMonitor::default();

        // Try to add a speed sample > 25 knots (should be rejected)
        let data_high = vec![
            0x01, 0x00, 0xB8, 0x22, // COG
            0x10, 0x27, // SOG = 10000 * 0.01 = 100 m/s (~194 knots) - unrealistic
            0x00, 0x00,
        ];
        let cog_sog_msg = CogSogRapidUpdate::from_bytes(&data_high).unwrap();
        monitor.process_cog_sog(&cog_sog_msg, Instant::now());

        // Speed buffer should be empty (rejected)
        assert_eq!(monitor.speeds.len(), 0);

        // Try to add a valid speed sample < 25 knots (should be accepted)
        let data_valid = vec![
            0x01, 0x00, 0xB8, 0x22, // COG
            0xC8, 0x00, // SOG = 200 * 0.01 = 2.0 m/s (~3.9 knots) - realistic
            0x00, 0x00,
        ];
        let cog_sog_msg_valid = CogSogRapidUpdate::from_bytes(&data_valid).unwrap();
        monitor.process_cog_sog(&cog_sog_msg_valid, Instant::now());

        // Speed buffer should have one sample
        assert_eq!(monitor.speeds.len(), 1);
    }

    #[test]
    fn test_noise_filter_rejects_distant_position() {
        let mut monitor = VesselMonitor::default();

        // Add several positions at approximately the same location
        // Need at least 10 samples for validation to work
        for _ in 0..10 {
            let position_msg = PositionRapidUpdate {
                pgn: 129025,
                latitude: 45.0,
                longitude: -122.0,
            };
            monitor.process_position(&position_msg, Instant::now());
            std::thread::sleep(Duration::from_millis(50)); // Small delay to ensure timestamps differ
        }

        assert_eq!(monitor.positions.len(), 10);

        // Try to add a position very far away (> 100m from median)
        // ~0.01 degrees latitude ≈ 1.1 km
        let distant_position = PositionRapidUpdate {
            pgn: 129025,
            latitude: 45.01, // ~1.1 km away
            longitude: -122.0,
        };
        monitor.process_position(&distant_position, Instant::now());

        // Should still have 10 positions (distant one rejected)
        assert_eq!(monitor.positions.len(), 10);

        // Add a position close to the median (< 100m)
        let close_position = PositionRapidUpdate {
            pgn: 129025,
            latitude: 45.0001, // ~11 meters away
            longitude: -122.0,
        };
        monitor.process_position(&close_position, Instant::now());

        // Should now have 11 positions (close one accepted)
        assert_eq!(monitor.positions.len(), 11);
    }

    #[test]
    fn test_noise_filter_requires_minimum_samples() {
        let mut monitor = VesselMonitor::default();

        // Add only 5 positions (less than minimum required) - these should be accepted during bootstrap
        for _ in 0..5 {
            let position_msg = PositionRapidUpdate {
                pgn: 129025,
                latitude: 45.0,
                longitude: -122.0,
            };
            monitor.process_position(&position_msg, Instant::now());
            std::thread::sleep(Duration::from_millis(50));
        }

        // Should have 5 positions (accepted during bootstrap phase)
        assert_eq!(monitor.positions.len(), 5);

        // Add more positions to reach the minimum (total 15)
        for _ in 0..10 {
            let position_msg = PositionRapidUpdate {
                pgn: 129025,
                latitude: 45.0,
                longitude: -122.0,
            };
            monitor.process_position(&position_msg, Instant::now());
            std::thread::sleep(Duration::from_millis(50));
        }

        // Now should have 15 positions
        assert_eq!(monitor.positions.len(), 15);

        // Now that we have enough samples, a distant position should be rejected
        let distant_position = PositionRapidUpdate {
            pgn: 129025,
            latitude: 45.01, // ~1.1 km away
            longitude: -122.0,
        };
        monitor.process_position(&distant_position, Instant::now());

        // Should still have 15 positions (distant one rejected)
        assert_eq!(monitor.positions.len(), 15);
    }

    #[test]
    fn test_mooring_detection_stationary() {
        let mut monitor = VesselMonitor::default();

        // Add multiple positions at the same location over time
        let position_msg = PositionRapidUpdate {
            pgn: 129025,
            latitude: 45.0,
            longitude: -122.0,
        };

        // Add 15 positions with delays to ensure we have enough samples
        for _ in 0..15 {
            monitor.process_position(&position_msg, Instant::now());
            std::thread::sleep(Duration::from_millis(50));
        }

        // Check mooring detection using the PositionQueue method
        let is_moored = monitor.positions.is_stationary(
            Duration::from_secs(180), // MOORING_DETECTION_WINDOW
            Duration::from_secs(600), // MOORING_POSITION_REFERENCE_WINDOW
            10,                       // MIN_SAMPLES_FOR_VALIDATION
            0.90,                     // MOORING_ACCURACY
            30.0,                     // MOORING_THRESHOLD_METERS
            Instant::now(),
        );
        // Should detect mooring (all positions within small radius)
        assert!(is_moored);
        // Should have at least 10 samples accepted
        assert!(monitor.positions.len() >= 10);
    }

    #[test]
    fn test_mooring_detection_survives_noisy_sog_at_anchor() {
        // Reproduces the 2026-07-25 anchoring incident: the boat's GPS position is
        // fixed (genuinely stationary), but SOG noise near the GPS receiver's zero-speed
        // floor keeps popping above the VMG threshold, so VMG-based detection alone never
        // reaches the required accuracy. Position stability must catch this instead.
        let mut monitor = VesselMonitor::default();
        let base_time = Instant::now();

        let position_msg = PositionRapidUpdate {
            pgn: 129025,
            latitude: 45.0,
            longitude: -122.0,
        };

        for i in 0..150u64 {
            let t = base_time + Duration::from_millis(i * 1000);
            monitor.process_position(&position_msg, t);
            // Alternate between calm and noisy SOG readings, mirroring the real
            // anchor-swing data where ~40-50% of samples exceeded the 0.25 kn threshold.
            let sog_kn = if i % 2 == 0 { 0.05 } else { 0.35 };
            make_speed_sample(&mut monitor, sog_kn, t);
        }

        let now = base_time + Duration::from_millis(150 * 1000);

        // VMG alone fails to detect mooring due to SOG noise.
        assert!(!monitor.vmg_for_mooring.is_stationary(now));
        // But is_moored() must still report moored via the position fallback.
        assert!(monitor.is_moored(now));
    }

    #[test]
    fn test_mooring_detection_survives_slow_swing_wider_than_window() {
        // Reproduces the 2026-07-26 anchoring incident: a moderate current pushed the
        // boat through a genuine ~20m-radius circular swing with a period (~5 min)
        // longer than the 180s check window. A reference point computed from just that
        // window only ever sees part of one arc, so it's biased toward whichever side
        // of the swing the window happened to catch, making later samples look "far
        // from center" even though the true center never moves. VMG can't help either:
        // a real swing produces real (non-noise) speed the whole time, so it never
        // reads stationary. The position reference must stay stable across a full
        // swing cycle instead.
        let mut monitor = VesselMonitor::default();
        let base_time = Instant::now();

        let center_lat = 45.0;
        let center_lon = -122.0;
        let radius_m = 20.0;
        let period_s = 300.0; // 5 minutes, longer than the 180s check window
        let total_s = 900.0; // 3 full periods, enough to fill the 600s reference window
        let step_s = 5.0;

        let mut t = 0.0;
        while t <= total_s {
            let angle = 2.0 * std::f64::consts::PI * t / period_s;
            let lat = center_lat + (radius_m / 111_320.0) * angle.sin();
            let lon = center_lon
                + (radius_m / (111_320.0 * center_lat.to_radians().cos())) * angle.cos();
            let timestamp = base_time + Duration::from_millis((t * 1000.0) as u64);

            monitor.process_position(
                &PositionRapidUpdate {
                    pgn: 129025,
                    latitude: lat,
                    longitude: lon,
                },
                timestamp,
            );
            // Genuine swing speed, consistently above the 0.25 kn VMG threshold —
            // real motion, not noise, so VMG can never call this stationary.
            make_speed_sample(&mut monitor, 0.35, timestamp);

            t += step_s;
        }

        let now = base_time + Duration::from_millis((total_s * 1000.0) as u64);

        // VMG can't help: the swing speed is real, not noise.
        assert!(!monitor.vmg_for_mooring.is_stationary(now));
        // But is_moored() must still report moored via the stabilized position reference.
        assert!(monitor.is_moored(now));
    }

    #[test]
    fn test_vessel_status_generation() {
        let mut monitor = VesselMonitor::default();
        let base_time = Instant::now();

        // Add enough position samples to meet minimum requirement using simulated time
        for i in 0..10 {
            let position_msg = PositionRapidUpdate {
                pgn: 129025,
                latitude: 45.0,
                longitude: -122.0,
            };
            let timestamp = base_time + Duration::from_millis(i * 5);
            monitor.process_position(&position_msg, timestamp);
        }

        let data = vec![
            0x01, 0x00, 0xB8, 0x22, // COG
            0xC8, 0x00, // SOG = 200 * 0.01 = 2.0 m/s
            0x00, 0x00,
        ];
        let cog_sog_msg = CogSogRapidUpdate::from_bytes(&data).unwrap();
        monitor.process_cog_sog(&cog_sog_msg, base_time + Duration::from_millis(100));

        // Simulate status report period elapsed
        let status_time = base_time + monitor.status_report_period + Duration::from_millis(100);

        // Mark status as ready for generation
        monitor.status_report_ready = true;

        let status = monitor.generate_status(status_time);
        assert!(status.is_some());
    }
}

#[cfg(test)]
pub(crate) mod sim {
    use super::*;

    pub(crate) const BERTH: Position = Position {
        latitude: 45.0,
        longitude: 10.0,
    };

    pub(crate) fn feed_sog(monitor: &mut VesselMonitor, sog_kn: f64, t: Instant) {
        let mut data = [0u8; 8];
        data[4..6].copy_from_slice(&((sog_kn * 0.514444 * 100.0) as u16).to_le_bytes());
        monitor.process_cog_sog(&CogSogRapidUpdate::from_bytes(&data).unwrap(), t);
    }

    /// Feeds one position `north_m` meters north of `BERTH`.
    pub(crate) fn feed_position(monitor: &mut VesselMonitor, north_m: f64, t: Instant) {
        monitor.process_position(
            &PositionRapidUpdate {
                pgn: 129025,
                latitude: BERTH.latitude + north_m / 111_320.0,
                longitude: BERTH.longitude,
            },
            t,
        );
    }

    /// Feeds one COG/SOG then one position per second: the boat rests at `BERTH` until
    /// `depart_s`, then moves north at `speed_kn`. Calls `generate_reports` after each
    /// second and returns the non-empty batches as (second, reports).
    pub(crate) fn drive(
        monitor: &mut VesselMonitor,
        base: Instant,
        secs: std::ops::Range<u64>,
        depart_s: u64,
        speed_kn: f64,
    ) -> Vec<(u64, Vec<VesselStatus>)> {
        let mut batches = Vec::new();
        for s in secs {
            let t = base + Duration::from_secs(s);
            let sog_kn = if s > depart_s { speed_kn } else { 0.0 };
            let north_m = s.saturating_sub(depart_s) as f64 * speed_kn * 0.514444;
            feed_sog(monitor, sog_kn, t);
            feed_position(monitor, north_m, t);
            let reports = monitor.generate_reports(t);
            if !reports.is_empty() {
                batches.push((s, reports));
            }
        }
        batches
    }
}

#[cfg(test)]
mod departure_tests {
    use super::sim::{drive, feed_position, feed_sog, BERTH};
    use super::*;

    type Batches = Vec<(u64, Vec<VesselStatus>)>;

    fn setup() -> (VesselMonitor, Instant) {
        let monitor = VesselMonitor::new(Duration::from_secs(10), Duration::from_secs(600));
        (monitor, Instant::now())
    }

    fn secs(report: &VesselStatus, base: Instant) -> u64 {
        report.timestamp.duration_since(base).as_secs()
    }

    fn meters(report: &VesselStatus) -> f64 {
        report.get_effective_position().distance_to_nm(&BERTH) * 1852.0
    }

    fn flatten(batches: &Batches) -> Vec<&VesselStatus> {
        batches.iter().flat_map(|(_, r)| r).collect()
    }

    fn assert_departure_recorded(speed_kn: f64, run_to: u64) {
        let (mut monitor, base) = setup();
        let batches = drive(&mut monitor, base, 0..run_to, 900, speed_kn);
        let all = flatten(&batches);
        assert!(all.windows(2).all(|w| w[0].timestamp < w[1].timestamp));

        let closing = all.iter().filter(|r| r.is_moored).last().unwrap();
        assert!(secs(closing, base) >= 900, "closing at {}", secs(closing, base));
        assert!(meters(closing) < 5.0, "closing {} m", meters(closing));

        let underway: Vec<_> = all.iter().filter(|r| !r.is_moored).collect();
        assert!(meters(underway[0]) <= 35.0, "first at {} m", meters(underway[0]));
        assert!(underway
            .windows(2)
            .all(|w| secs(w[1], base) - secs(w[0], base) <= 15));
        assert!(underway.iter().all(|r| r.is_valid()));
        assert!((underway[0].max_speed_kn - speed_kn).abs() < 0.1);
    }

    #[test]
    fn departure_is_backfilled_from_berth() {
        assert_departure_recorded(3.0, 1020)
    }

    #[test]
    fn slow_departure_is_backfilled() {
        assert_departure_recorded(1.0, 1100)
    }

    #[test]
    fn backfill_never_reaches_further_than_300s() {
        let (mut monitor, base) = setup();
        let batches = drive(&mut monitor, base, 0..1600, 900, 0.4);
        for (s, reports) in &batches {
            // The current report is last; everything before it was backfilled.
            assert!(reports.iter().all(|r| secs(r, base) + 300 >= *s));
        }
        assert!(batches.iter().any(|(_, r)| r.len() > 1));
    }

    #[test]
    fn reports_stay_after_a_moored_report_written_mid_departure() {
        // Moored reports fall at 10, 610, 1210 s; the boat leaves at 1190 s.
        let (mut monitor, base) = setup();
        let batches = drive(&mut monitor, base, 0..1320, 1190, 3.0);
        let all = flatten(&batches);
        assert!(batches
            .iter()
            .any(|(s, r)| *s == 1210 && r.len() == 1 && r[0].is_moored));
        assert!(all.windows(2).all(|w| w[0].timestamp < w[1].timestamp));
        assert!(batches.iter().any(|(_, r)| r.len() > 1));
    }

    #[test]
    fn auto_on_backfills_without_earlier_reports() {
        // As the router does while tracking is off: reports are requested only once the
        // boat is under way.
        let (mut monitor, base) = setup();
        let mut first = None;
        for s in 0..1020u64 {
            let t = base + Duration::from_secs(s);
            let speed_kn = if s > 900 { 3.0 } else { 0.0 };
            feed_sog(&mut monitor, speed_kn, t);
            feed_position(&mut monitor, s.saturating_sub(900) as f64 * 3.0 * 0.514444, t);
            if s >= 900 && !monitor.is_moored(t) {
                let reports = monitor.generate_reports(t);
                if !reports.is_empty() && first.is_none() {
                    first = Some((s, reports));
                }
            }
        }
        let (s, reports) = first.expect("departure never detected");
        assert!(reports.len() > 1);
        assert!(reports[0].is_moored);
        assert!(meters(&reports[0]) < 5.0);
        assert!(reports.iter().all(|r| secs(r, base) + 300 >= s));
    }

    #[test]
    fn auto_on_backfills_when_departure_shows_between_positions() {
        // The position window slides with time, so another message (wind, say) can be the
        // first to see the boat under way, before any position message has.
        let (mut monitor, base) = setup();
        for s in 0..1020u64 {
            let t = base + Duration::from_secs(s);
            let speed_kn = if s > 900 { 3.0 } else { 0.0 };
            feed_sog(&mut monitor, speed_kn, t);
            feed_position(&mut monitor, s.saturating_sub(900) as f64 * 3.0 * 0.514444, t);
            let between = t + Duration::from_millis(500);
            if s >= 900 && !monitor.is_moored(between) {
                assert!(monitor.is_moored(t), "scenario not exercised");
                let reports = monitor.generate_reports(between);
                assert!(reports.len() > 1, "got {} report(s)", reports.len());
                assert!(reports[0].is_moored);
                assert!(meters(&reports[0]) < 5.0);
                return;
            }
        }
        panic!("departure never detected");
    }

    #[test]
    fn no_backfill_after_a_restart_while_moving_slowly() {
        // Right after a restart the short position history makes a slowly moving boat read as
        // moored for a few minutes: that is not a rest, and must not produce a closing report.
        for speed_kn in [0.5, 0.8, 1.0] {
            let (mut monitor, base) = setup();
            let batches = drive(&mut monitor, base, 0..700, 0, speed_kn);
            assert!(
                batches.iter().all(|(_, r)| r.len() == 1),
                "{speed_kn} kn: batch sizes {:?}",
                batches.iter().map(|(_, r)| r.len()).collect::<Vec<_>>()
            );
            let all = flatten(&batches);
            assert!(
                all.iter().all(|r| !r.is_moored || secs(r, base) <= 10),
                "{speed_kn} kn: moored row after startup"
            );
        }
    }

    #[test]
    fn no_backfill_after_a_short_rest() {
        // Startup while under way: only 60 s of rest.
        let (mut monitor, base) = setup();
        let batches = drive(&mut monitor, base, 0..300, 60, 3.0);
        assert!(!batches.is_empty());
        assert!(batches.iter().all(|(_, r)| r.len() == 1));
    }

    #[test]
    fn no_backfill_after_a_position_gap() {
        let (mut monitor, base) = setup();
        drive(&mut monitor, base, 0..900, 10_000, 3.0);
        // 120 s without data, then already under way.
        let batches = drive(&mut monitor, base, 1020..1200, 900, 3.0);
        assert!(!batches.is_empty());
        assert!(batches.iter().all(|(_, r)| r.len() == 1));
    }

    #[test]
    fn no_extra_reports_while_swinging_at_anchor() {
        // A real 20 m radius swing with a 5 min period, at 0.35 kn SOG.
        let (mut monitor, base) = setup();
        let mut batches: Batches = Vec::new();
        for s in 0..1800u64 {
            let t = base + Duration::from_secs(s);
            let angle = 2.0 * std::f64::consts::PI * s as f64 / 300.0;
            feed_sog(&mut monitor, 0.35, t);
            monitor.process_position(
                &PositionRapidUpdate {
                    pgn: 129025,
                    latitude: BERTH.latitude + (20.0 / 111_320.0) * angle.sin(),
                    longitude: BERTH.longitude
                        + (20.0 / (111_320.0 * BERTH.latitude.to_radians().cos())) * angle.cos(),
                },
                t,
            );
            let reports = monitor.generate_reports(t);
            if !reports.is_empty() {
                batches.push((s, reports));
            }
        }
        // From the point where the 600 s reference is full.
        let settled: Vec<_> = batches.iter().filter(|(s, _)| *s >= 600).collect();
        assert!(!settled.is_empty());
        assert!(settled.iter().all(|(_, r)| r.len() == 1 && r[0].is_moored));
    }
}
