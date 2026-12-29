//! The limits of an account as the settings give them, and which of them make no sense.

use super::MAX_PAUSE;
use serde::{Deserialize, Serialize};

/// Longest pause one 429 imposes, in seconds. A provider asking for more (a spent daily quota)
/// gets its error surfaced by [`LimitedProvider`](crate::LimitedProvider) instead of a silent
/// wait, and the limiter tries again after this long.
pub(super) const MAX_PAUSE_SECS: u64 = 120;

/// Longest wait computed for a bucket; the queue is checked again after it.
pub(super) const MAX_WAIT_SECS: f64 = 3600.0;

/// Limits for one provider account, as configured (`[providers.<id>.limits]`).
///
/// The defaults fit an account limited to about two request starts per second and not limited
/// in concurrency or tokens.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Streams open at once, an agent budget. Default 64.
    pub max_concurrency: u32,
    /// Request starts per second, at most, unless `climb_rps` allows more. Default 2.
    pub max_rps: f64,
    /// While requests wait and no 429 comes, the start rate goes on climbing slowly past
    /// `max_rps`, up to this; 0 means it stays at `max_rps`. Default 0.
    pub climb_rps: f64,
    /// Starts that may go at once after a quiet spell; 0 means `ceil(max_rps)`. Default 1.
    pub burst: u32,
    /// Tokens per minute; 0 means no token budget. Default 0.
    pub max_tpm: u64,
    /// Permits only the control lane may take. Default 0.
    pub reserve_for_control: u32,
    /// The lowest start rate 429s can push the rate down to. Default 0.25.
    pub min_rps: f64,
    /// What a 429 multiplies the start rate by; between 0 and 1. Default 0.8.
    pub decrease_factor: f64,
    /// Time without a 429 before the rate climbs again. Default 3.
    pub recover_after_secs: f64,
    /// Time between two increases. Default 1.5.
    pub increase_every_secs: f64,
    /// Starts per second added per increase; 0 means a tenth of `max_rps`. Default 0.
    pub increase_step: f64,
    /// Pause after a 429 that came without `Retry-After`; it is capped by `max_pause_secs` and
    /// does not double. Default 1.
    pub default_pause_secs: f64,
    /// Kept for config compatibility; 429 pauses no longer double (see `default_pause_secs` and
    /// `max_pause_secs`). Default 8.
    pub max_backoff_secs: f64,
    /// Hard cap on any 429 pause, including a server `Retry-After`; at most 120. Default 120.
    pub max_pause_secs: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_concurrency: 64,
            max_rps: 2.0,
            climb_rps: 0.0,
            burst: 1,
            max_tpm: 0,
            reserve_for_control: 0,
            min_rps: 0.25,
            decrease_factor: 0.8,
            recover_after_secs: 3.0,
            increase_every_secs: 1.5,
            increase_step: 0.0,
            default_pause_secs: 1.0,
            max_backoff_secs: 8.0,
            max_pause_secs: MAX_PAUSE.as_secs_f64(),
        }
    }
}

/// Why a [`Limits`] is unusable. The message starts with the field's name, so a caller can
/// prefix the config path: `providers.main.limits.{error}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LimitsError {
    #[error("max_concurrency: must be at least 1")]
    MaxConcurrency,
    #[error("reserve_for_control: must be smaller than max_concurrency")]
    ReserveForControl,
    #[error("max_rps: must be greater than 0")]
    MaxRps,
    #[error("climb_rps: must be 0 or a finite number of at least max_rps")]
    ClimbRps,
    #[error("min_rps: must be greater than 0 and at most max_rps")]
    MinRps,
    #[error("decrease_factor: must be greater than 0 and less than 1")]
    DecreaseFactor,
    /// A duration or step that is negative, infinite or not a number.
    #[error("{0}: must be a finite number, 0 or more")]
    NegativeOrNotFinite(&'static str),
    #[error("max_backoff_secs: must be at least default_pause_secs and at most {max}", max = MAX_PAUSE_SECS)]
    MaxBackoff,
    #[error("max_pause_secs: must be greater than 0 and at most {max}", max = MAX_PAUSE_SECS)]
    MaxPause,
}

impl Limits {
    /// Checks that the values make sense together.
    pub fn validate(&self) -> Result<(), LimitsError> {
        if self.max_concurrency == 0 {
            return Err(LimitsError::MaxConcurrency);
        }
        if self.reserve_for_control >= self.max_concurrency {
            return Err(LimitsError::ReserveForControl);
        }
        if !(self.max_rps.is_finite() && self.max_rps > 0.0) {
            return Err(LimitsError::MaxRps);
        }
        if self.climb_rps != 0.0 && !(self.climb_rps.is_finite() && self.climb_rps >= self.max_rps) {
            return Err(LimitsError::ClimbRps);
        }
        if !(self.min_rps.is_finite() && self.min_rps > 0.0 && self.min_rps <= self.max_rps) {
            return Err(LimitsError::MinRps);
        }
        if !(self.decrease_factor > 0.0 && self.decrease_factor < 1.0) {
            return Err(LimitsError::DecreaseFactor);
        }
        for (field, value) in [
            ("recover_after_secs", self.recover_after_secs),
            ("increase_every_secs", self.increase_every_secs),
            ("increase_step", self.increase_step),
            ("default_pause_secs", self.default_pause_secs),
            ("max_backoff_secs", self.max_backoff_secs),
            ("max_pause_secs", self.max_pause_secs),
        ] {
            if !(value.is_finite() && value >= 0.0) {
                return Err(LimitsError::NegativeOrNotFinite(field));
            }
        }
        if !(self.default_pause_secs <= self.max_backoff_secs && self.max_backoff_secs <= MAX_PAUSE.as_secs_f64()) {
            return Err(LimitsError::MaxBackoff);
        }
        if !(self.max_pause_secs > 0.0 && self.max_pause_secs <= MAX_PAUSE.as_secs_f64()) {
            return Err(LimitsError::MaxPause);
        }
        Ok(())
    }

    pub(super) fn burst(&self) -> f64 {
        if self.burst == 0 { self.max_rps.ceil().max(1.0) } else { f64::from(self.burst) }
    }

    /// The highest start rate the limiter may get to.
    pub(super) fn top_rps(&self) -> f64 {
        self.max_rps.max(self.climb_rps)
    }

    pub(super) fn step(&self) -> f64 {
        if self.increase_step > 0.0 { self.increase_step } else { (self.max_rps / 10.0).max(0.01) }
    }

    pub(super) fn tpm_cap(&self) -> f64 {
        self.max_tpm as f64
    }
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;
