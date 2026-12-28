//! Rolling 60-second publish limiter matching `iot-device-sdk`'s
//! `device_core::limiter` semantics.

use std::collections::VecDeque;
use std::fmt;

const WINDOW_MS: i64 = 60_000;

/// Per-device publish ceiling matching `platform.toml` `[limits]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishLimits {
    /// Maximum publishes admitted in any rolling 60 s window.
    pub publishes_per_minute: u32,
    /// Maximum payload size in bytes for a single publish.
    pub max_message_bytes: usize,
}

impl Default for PublishLimits {
    fn default() -> Self {
        Self {
            publishes_per_minute: 10,
            max_message_bytes: 5_120,
        }
    }
}

/// Why a publish was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Payload exceeds `max_message_bytes`.
    TooLarge {
        /// Actual payload size in bytes.
        bytes: usize,
        /// Allowed ceiling in bytes.
        max: usize,
    },
    /// Rolling 60 s budget exhausted; `retry_in_ms` until the next slot frees.
    RateLimited {
        /// Milliseconds until the oldest publish leaves the window.
        retry_in_ms: i64,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::TooLarge { bytes, max } => {
                write!(f, "payload of {bytes} B is over the {max} B limit")
            }
            Refusal::RateLimited { retry_in_ms } => write!(
                f,
                "publish limit reached; next slot in {} s",
                ((*retry_in_ms).max(0) as u64).div_ceil(1000)
            ),
        }
    }
}

/// Rolling-window publish rate and size limiter.
#[derive(Debug, Clone)]
pub struct PublishLimiter {
    limits: PublishLimits,
    sent: VecDeque<i64>,
    refused_total: u64,
}

impl PublishLimiter {
    /// Creates a new limiter with the given `limits`.
    pub fn new(limits: PublishLimits) -> Self {
        Self {
            limits,
            sent: VecDeque::new(),
            refused_total: 0,
        }
    }

    /// Configured limits.
    pub fn limits(&self) -> PublishLimits {
        self.limits
    }

    fn prune(&mut self, now_ms: i64) {
        while self
            .sent
            .front()
            .is_some_and(|&t| now_ms.saturating_sub(t) >= WINDOW_MS)
        {
            self.sent.pop_front();
        }
    }

    /// Checks whether a publish of `bytes` would be admitted at `now_ms` without
    /// consuming a slot or bumping refusal counters.
    pub fn can_admit(&mut self, bytes: usize, now_ms: i64) -> Result<(), Refusal> {
        if bytes > self.limits.max_message_bytes {
            return Err(Refusal::TooLarge {
                bytes,
                max: self.limits.max_message_bytes,
            });
        }
        if self.limits.publishes_per_minute == 0 {
            return Err(Refusal::RateLimited {
                retry_in_ms: WINDOW_MS,
            });
        }
        self.prune(now_ms);
        if self.sent.len() >= self.limits.publishes_per_minute as usize {
            let retry_in_ms = self.sent.front().map_or(WINDOW_MS, |&oldest| {
                (WINDOW_MS - now_ms.saturating_sub(oldest)).max(0)
            });
            return Err(Refusal::RateLimited { retry_in_ms });
        }
        Ok(())
    }

    /// Admits and records a publish of `bytes` at `now_ms`, or returns a
    /// [`Refusal`] and increments `refused_total`.
    pub fn admit(&mut self, bytes: usize, now_ms: i64) -> Result<(), Refusal> {
        if let Err(refusal) = self.can_admit(bytes, now_ms) {
            self.refused_total += 1;
            return Err(refusal);
        }
        self.sent.push_back(now_ms);
        Ok(())
    }

    /// Remaining publishes available in the rolling 60 s window at `now_ms`.
    pub fn available(&mut self, now_ms: i64) -> u32 {
        self.prune(now_ms);
        self.limits
            .publishes_per_minute
            .saturating_sub(self.sent.len() as u32)
    }

    /// Cumulative refusals observed by this limiter.
    pub fn refused_total(&self) -> u64 {
        self.refused_total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_publishes_per_minute_refuses_without_panicking() {
        let mut limiter = PublishLimiter::new(PublishLimits {
            publishes_per_minute: 0,
            max_message_bytes: 5_120,
        });
        assert_eq!(
            limiter.admit(16, 1_000),
            Err(Refusal::RateLimited {
                retry_in_ms: WINDOW_MS
            })
        );
        assert_eq!(limiter.available(1_000), 0);
        assert_eq!(limiter.refused_total(), 1);
    }
}
