use crate::config::LimitsConfig;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const WINDOW_MINUTE: Duration = Duration::from_secs(60);
const WINDOW_HOUR: Duration = Duration::from_secs(3600);
const WINDOW_DAY: Duration = Duration::from_secs(86400);

#[derive(Debug, Error)]
pub enum LimitError {
    #[error("rate limit exceeded for {window} window; retry after {retry_after_secs}s")]
    RateLimited {
        window: &'static str,
        retry_after_secs: u64,
    },
    #[error("concurrency limit ({max_concurrent}) reached; retry after {retry_after_secs}s")]
    ConcurrencyLimited {
        max_concurrent: usize,
        retry_after_secs: u64,
    },
}

impl LimitError {
    pub fn retry_after_secs(&self) -> u64 {
        match self {
            LimitError::RateLimited {
                retry_after_secs, ..
            }
            | LimitError::ConcurrencyLimited {
                retry_after_secs, ..
            } => *retry_after_secs,
        }
    }
}

struct RateState {
    minute: VecDeque<Instant>,
    hour: VecDeque<Instant>,
    day: VecDeque<Instant>,
}

impl RateState {
    fn new() -> Self {
        Self {
            minute: VecDeque::new(),
            hour: VecDeque::new(),
            day: VecDeque::new(),
        }
    }

    fn prune(&mut self, now: Instant) {
        prune_queue(&mut self.minute, now, WINDOW_MINUTE);
        prune_queue(&mut self.hour, now, WINDOW_HOUR);
        prune_queue(&mut self.day, now, WINDOW_DAY);
    }
}

fn prune_queue(q: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while let Some(&front) = q.front() {
        if now.saturating_duration_since(front) >= window {
            q.pop_front();
        } else {
            break;
        }
    }
}

fn retry_after(q: &VecDeque<Instant>, now: Instant, window: Duration) -> u64 {
    match q.front() {
        Some(&front) => {
            let elapsed = now.saturating_duration_since(front);
            window.saturating_sub(elapsed).as_secs().max(1)
        }
        None => 1,
    }
}

pub struct Guardrails {
    max_concurrent: usize,
    rpm: usize,
    rph: usize,
    rpd: usize,
    semaphore: Arc<Semaphore>,
    rate_state: Mutex<RateState>,
}

impl Guardrails {
    pub fn new(limits: &LimitsConfig) -> Self {
        Self {
            max_concurrent: limits.max_concurrent,
            rpm: limits.requests_per_minute,
            rph: limits.requests_per_hour,
            rpd: limits.requests_per_day,
            semaphore: Arc::new(Semaphore::new(limits.max_concurrent)),
            rate_state: Mutex::new(RateState::new()),
        }
    }

    pub fn check_rate_limit(&self) -> Result<(), LimitError> {
        let now = Instant::now();
        let mut state = self
            .rate_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.prune(now);

        if state.minute.len() >= self.rpm {
            return Err(LimitError::RateLimited {
                window: "minute",
                retry_after_secs: retry_after(&state.minute, now, WINDOW_MINUTE),
            });
        }
        if state.hour.len() >= self.rph {
            return Err(LimitError::RateLimited {
                window: "hour",
                retry_after_secs: retry_after(&state.hour, now, WINDOW_HOUR),
            });
        }
        if state.day.len() >= self.rpd {
            return Err(LimitError::RateLimited {
                window: "day",
                retry_after_secs: retry_after(&state.day, now, WINDOW_DAY),
            });
        }

        state.minute.push_back(now);
        state.hour.push_back(now);
        state.day.push_back(now);
        Ok(())
    }

    pub fn try_acquire_concurrency(&self) -> Result<OwnedSemaphorePermit, LimitError> {
        self.semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| LimitError::ConcurrencyLimited {
                max_concurrent: self.max_concurrent,
                retry_after_secs: 2,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_minute_window_limit() {
        let limits = LimitsConfig {
            requests_per_minute: 2,
            requests_per_hour: 100,
            requests_per_day: 1000,
            ..LimitsConfig::default()
        };
        let g = Guardrails::new(&limits);
        assert!(g.check_rate_limit().is_ok());
        assert!(g.check_rate_limit().is_ok());
        match g.check_rate_limit() {
            Err(LimitError::RateLimited {
                window,
                retry_after_secs,
            }) => {
                assert_eq!(window, "minute");
                assert!(retry_after_secs >= 1);
            }
            other => panic!("expected minute rate limit, got {other:?}"),
        }
    }

    #[test]
    fn enforces_hour_and_day_limits() {
        let limits = LimitsConfig {
            requests_per_minute: 10,
            requests_per_hour: 1,
            requests_per_day: 10,
            ..LimitsConfig::default()
        };
        let g = Guardrails::new(&limits);
        assert!(g.check_rate_limit().is_ok());
        assert!(matches!(
            g.check_rate_limit(),
            Err(LimitError::RateLimited { window: "hour", .. })
        ));

        let day_limits = LimitsConfig {
            requests_per_minute: 10,
            requests_per_hour: 10,
            requests_per_day: 1,
            ..LimitsConfig::default()
        };
        let g2 = Guardrails::new(&day_limits);
        assert!(g2.check_rate_limit().is_ok());
        assert!(matches!(
            g2.check_rate_limit(),
            Err(LimitError::RateLimited { window: "day", .. })
        ));
    }

    #[test]
    fn enforces_concurrency_limit_and_releases_on_drop() {
        let limits = LimitsConfig {
            max_concurrent: 1,
            ..LimitsConfig::default()
        };
        let g = Guardrails::new(&limits);
        let permit = g.try_acquire_concurrency().expect("first permit");
        assert!(matches!(
            g.try_acquire_concurrency(),
            Err(LimitError::ConcurrencyLimited {
                max_concurrent: 1,
                ..
            })
        ));
        drop(permit);
        assert!(g.try_acquire_concurrency().is_ok());
    }
}
