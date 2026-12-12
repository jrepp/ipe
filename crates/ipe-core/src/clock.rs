//! Unified trusted clock abstractions for policy evaluation and adapters.
//!
//! All evaluation surfaces (in-process [`crate::engine::PolicyEngine`], HTTP
//! runtime, L7 edge, and local IPC) can share [`Clock`] implementations so
//! wall-clock drift protection and deterministic test clocks follow one
//! contract.

use parking_lot::Mutex;
use std::time::Instant;
use thiserror::Error;

/// Failure returned when a trusted clock cannot provide a valid Unix timestamp.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum ClockError {
    #[error("clock changed; restore trusted time and restart")]
    UntrustedDrift,
}

/// Time source returning Unix seconds for evidence expiry and freshness checks.
pub trait Clock: Send + Sync {
    fn now(&self) -> Result<i64, ClockError>;
}

/// Direct wall-clock implementation backed by `jiff::Timestamp::now()`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Result<i64, ClockError> {
        Ok(jiff::Timestamp::now().as_second())
    }
}

/// Drift-checked monotonic wall clock.
///
/// Anchors the initial wall timestamp against [`Instant::now`] and fails closed
/// with [`ClockError::UntrustedDrift`] if wall time jumps by more than
/// `max_drift_seconds` (default `5`) relative to monotonic elapsed time.
pub struct MonotonicWallClock {
    wall: i64,
    started: Instant,
    max_drift_seconds: i128,
    high_water: Mutex<i64>,
}

impl Default for MonotonicWallClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MonotonicWallClock {
    pub fn new() -> Self {
        Self::with_max_drift(5)
    }

    pub fn with_max_drift(max_drift_seconds: i64) -> Self {
        let wall = jiff::Timestamp::now().as_second();
        Self {
            wall,
            started: Instant::now(),
            max_drift_seconds: i128::from(max_drift_seconds.max(0)),
            high_water: Mutex::new(wall),
        }
    }
}

impl Clock for MonotonicWallClock {
    fn now(&self) -> Result<i64, ClockError> {
        let anchored = self.wall.saturating_add(self.started.elapsed().as_secs() as i64);
        let wall = jiff::Timestamp::now().as_second();
        if (i128::from(wall) - i128::from(anchored)).abs() > self.max_drift_seconds {
            return Err(ClockError::UntrustedDrift);
        }
        let mut high = self.high_water.lock();
        *high = (*high).max(wall).max(anchored);
        Ok(*high)
    }
}

/// Deterministic clock returning a fixed Unix timestamp (seconds).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FixedClock(pub i64);

impl Clock for FixedClock {
    fn now(&self) -> Result<i64, ClockError> {
        Ok(self.0)
    }
}
