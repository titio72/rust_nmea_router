//! Masthead wind correction tracking: which correction table (PGN 130900) corrected the wind
//! the router stores. See docs/superpowers/specs/2026-12-08-wind-correction-capture-design.md.

use tracing::warn;

/// The correction tag of a reporting period, from its samples' PGN 130306 tags (oldest first).
/// `None` (uncorrected) unless more than half the samples were corrected; otherwise the most
/// frequent tag among the corrected samples, ties going to the latest sample.
pub fn majority_correction_tag(tags: &[Option<u8>]) -> Option<u8> {
    let corrected: Vec<u8> = tags.iter().flatten().copied().collect();
    if corrected.len() * 2 <= tags.len() {
        return None;
    }
    let mut counts = [0usize; 16];
    for &tag in &corrected {
        counts[(tag & 0x0F) as usize] += 1;
    }
    // Newest first, replacing only on a strictly higher count: a tie keeps the newer tag.
    let mut best: Option<u8> = None;
    for &tag in corrected.iter().rev() {
        match best {
            Some(b) if counts[(b & 0x0F) as usize] >= counts[(tag & 0x0F) as usize] => {}
            _ => best = Some(tag),
        }
    }
    best
}

/// The correction table the wind sensor is using, as far as the router knows, and the last one
/// written to `wind_correction_table`.
#[derive(Debug)]
pub struct WindCorrectionTracker {
    current: Option<u32>,
    last_stored: Option<u32>,
}

impl WindCorrectionTracker {
    /// Starts from the newest stored table: the sensor most likely still uses it, so a router
    /// restart neither loses it for reports nor stores it again.
    pub fn new(last_stored: Option<u32>) -> Self {
        Self { current: last_stored, last_stored }
    }

    /// Records a PGN 130900 broadcast as the current table. Returns true when it differs from the
    /// last stored table, i.e. it must be written (and `mark_stored` called once it is).
    pub fn observe(&mut self, table_id: u32) -> bool {
        self.current = Some(table_id);
        self.last_stored != Some(table_id)
    }

    pub fn mark_stored(&mut self, table_id: u32) {
        self.last_stored = Some(table_id);
    }

    /// The `table_id` to store for a report with this majority tag: `None` for uncorrected wind,
    /// otherwise the current table. A tag that doesn't match the current table means the table
    /// changed and its broadcast hasn't arrived yet; the previous table is the best approximation.
    pub fn resolve(&self, tag: Option<u8>) -> Option<u32> {
        let tag = tag?;
        match self.current {
            Some(table_id) => {
                if (table_id & 0x0F) as u8 != tag {
                    warn!(
                        "Wind correction tag {:X} doesn't match the current table {:08X}; using it anyway",
                        tag, table_id
                    );
                }
                Some(table_id)
            }
            None => {
                warn!(
                    "Corrected wind (tag {:X}) but no correction table known yet; storing it as uncorrected",
                    tag
                );
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn majority_rule() {
        let e = Some(0x0E);
        assert_eq!(majority_correction_tag(&[]), None);
        assert_eq!(majority_correction_tag(&[e, e, e, None, None]), Some(0x0E));
        assert_eq!(majority_correction_tag(&[e, e, None, None]), None); // exactly half
        assert_eq!(majority_correction_tag(&[None, None, None]), None);
        assert_eq!(majority_correction_tag(&[Some(1), Some(2), Some(2)]), Some(2));
        assert_eq!(majority_correction_tag(&[Some(2), Some(1)]), Some(1)); // tie -> latest
    }

    const A: u32 = 0x5330A1DE;
    const B: u32 = 0x41D912FF;

    #[test]
    fn first_table_is_stored_once() {
        let mut t = WindCorrectionTracker::new(None);
        assert!(t.observe(A));
        t.mark_stored(A);
        assert!(!t.observe(A));
    }

    #[test]
    fn switching_back_stores_again() {
        let mut t = WindCorrectionTracker::new(None);
        for id in [A, B, A] {
            assert!(t.observe(id));
            t.mark_stored(id);
        }
    }

    #[test]
    fn seeded_tracker_does_not_restore_same_table() {
        let mut t = WindCorrectionTracker::new(Some(A));
        assert_eq!(t.resolve(Some(0x0E)), Some(A));
        assert!(!t.observe(A));
    }

    #[test]
    fn unstored_table_is_offered_again() {
        let mut t = WindCorrectionTracker::new(None);
        assert!(t.observe(A));
        assert!(t.observe(A));
    }

    #[test]
    fn resolve_rules() {
        let mut t = WindCorrectionTracker::new(None);
        assert_eq!(t.resolve(Some(0x0E)), None); // no table ever seen
        t.observe(A);
        assert_eq!(t.resolve(None), None);
        assert_eq!(t.resolve(Some(0x0E)), Some(A));
        assert_eq!(t.resolve(Some(0x03)), Some(A)); // mismatch -> previous table
    }
}
