//! Which slots of a run are held by active attempts, and which are free.

/// Which slots of a run are held by active attempts.
///
/// `active_attempts` is the real count of active rows (even when a stored slot is outside the
/// configured cap or beyond the `used` array); `free_slots` lists slots inside `0..cap` that no
/// active attempt holds and never exceeds the remaining room (`cap - active`).
#[derive(Clone, Copy, Debug, Default)]
pub struct SlotTable {
    pub used: [bool; 8],
    pub cap: usize,
    active: usize,
    out_of_cap: usize,
}

impl SlotTable {
    #[must_use]
    pub fn from_active(active: &[andaime_store::GateAttemptRow], cap: usize) -> Self {
        let mut used = [false; 8];
        let cap_slots = cap.min(8);
        let mut out_of_cap = 0usize;
        for attempt in active {
            match usize::try_from(attempt.slot).ok().filter(|slot| *slot < cap_slots) {
                Some(slot) => {
                    if let Some(used) = used.get_mut(slot) {
                        *used = true;
                    }
                }
                None => out_of_cap += 1,
            }
        }
        Self { used, cap, active: active.len(), out_of_cap }
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        self.active
    }

    /// Active attempts whose stored slot lies outside the configured cap or the 8-slot table.
    #[must_use]
    pub fn out_of_cap_count(&self) -> usize {
        self.out_of_cap
    }

    #[must_use]
    pub fn used_count(&self) -> usize {
        self.used.iter().filter(|u| **u).count()
    }

    #[must_use]
    pub fn free_slots(&self) -> Vec<u32> {
        let room = self.cap.saturating_sub(self.active);
        let mut slots: Vec<u32> = (0..self.cap.min(8))
            .filter(|s| !self.used.get(*s).copied().unwrap_or(false))
            .filter_map(|s| u32::try_from(s).ok())
            .collect();
        slots.truncate(room.min(slots.len()));
        slots
    }
}
