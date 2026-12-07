//! The core's one wall clock (`edge::Clock`: `POWER_TEST_NOW`, else the real clock; ADR-020) in
//! the shapes the unit crates take it (rust/notes/p5-routes-plan.md section 4.10): every Env,
//! Options and `with_clock` seam of the service graph gets one of these, so that no production
//! path of core mode reads the real wall clock while the test clock is frozen.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::edge::Clock;

/// `datetime.now(timezone.utc)` as a jiff instant (db-rs's `Clock`, and every `utcnow`/`now`
/// seam that takes a `jiff::Timestamp`).
pub fn timestamp(clock: Clock) -> jiff::Timestamp {
    jiff::Timestamp::from_nanosecond(i128::from(clock.now_ns()))
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

/// `time.time()`.
pub fn seconds(clock: Clock) -> Arc<dyn Fn() -> f64 + Send + Sync> {
    Arc::new(move || clock.now())
}

/// `int(time.time())`: the cookie jars' expiry clock (proxy-rs `ProxyClient::with_clock`,
/// yasno-client-rs `with_clock`).
pub fn whole_seconds(clock: Clock) -> Arc<dyn Fn() -> i64 + Send + Sync> {
    Arc::new(move || clock.now_ns().div_euclid(1_000_000_000))
}

/// `utcnow()` as a naive UTC datetime in microseconds (group-lookup-rs, kyiv-group-sweep-rs).
pub fn naive(clock: Clock) -> Arc<dyn Fn() -> py_datetime::Naive + Send + Sync> {
    Arc::new(move || group_lookup_rs::port::api::naive(timestamp(clock)))
}

/// `datetime.now(timezone.utc)` as `SystemTime` (address-client-rs's `AddressEnv.now`).
pub fn system_time(clock: Clock) -> Arc<dyn Fn() -> SystemTime + Send + Sync> {
    Arc::new(move || {
        let ns = clock.now_ns();
        let magnitude = Duration::from_nanos(ns.unsigned_abs());
        if ns >= 0 {
            UNIX_EPOCH + magnitude
        } else {
            UNIX_EPOCH - magnitude
        }
    })
}

/// The UTC wall time of logs-rs's provider request log (`utcnow()` as a civil datetime).
pub fn civil_utc(clock: Clock) -> logs_rs::port::api::Clock {
    Arc::new(move || {
        timestamp(clock)
            .to_zoned(jiff::tz::TimeZone::UTC)
            .datetime()
    })
}

/// The clock of [`google_env`]: google-fcm's `Env` holds plain `fn` pointers, so the core's
/// clock reaches it through this process-wide value, set once by [`install`].
static GOOGLE_CLOCK: OnceLock<Clock> = OnceLock::new();

/// Makes `clock` the clock of every process-wide seam: google-fcm's `Env` ([`google_env`]) and
/// logs-rs's provider request log, which exists once per process (`provider_logs_with`). Call
/// it once, before any service is built; a second call keeps the first clock.
pub fn install(clock: Clock) {
    let _ = GOOGLE_CLOCK.set(clock);
    logs_rs::port::api::provider_logs_with(civil_utc(clock));
}

/// logs-rs's provider request log of the process (`provider_logs`), which [`install`] made with
/// `clock` before any service existed; the proxy admin routes read and clear it (slice R2).
pub fn provider_log(clock: Clock) -> &'static logs_rs::port::api::ProviderRequestLog {
    logs_rs::port::api::provider_logs_with(civil_utc(clock))
}

fn google_now_secs() -> f64 {
    // Before `install`, the real clock (as google-fcm's own default).
    GOOGLE_CLOCK.get().copied().unwrap_or(Clock::Real).now()
}

/// google-fcm's clock and random generator for Google checkin, register3 and the pushes'
/// `received_at` (kd-service-rs `Io::google_env`, yasno-google-rs's `*_in` functions): the
/// core's clock and the operating system's random generator.
pub fn google_env() -> google_fcm::Env {
    google_fcm::Env {
        now_secs: google_now_secs,
        randbelow: google_fcm::os_randbelow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: i64 = 1_795_680_000_123_456_789;

    #[test]
    fn every_shape_reads_the_frozen_clock() {
        let clock = Clock::Frozen(AT);
        assert_eq!(timestamp(clock).as_nanosecond(), i128::from(AT));
        assert_eq!(seconds(clock)(), AT as f64 / 1e9);
        assert_eq!(whole_seconds(clock)(), 1_795_680_000);
        assert_eq!(
            system_time(clock)()
                .duration_since(UNIX_EPOCH)
                // Windows keeps 100 ns.
                .map(|d| d.as_nanos() / 100)
                .ok(),
            Some(AT as u128 / 100)
        );
        assert_eq!(
            civil_utc(clock)().to_string(),
            "2026-11-26T08:00:00.123456789"
        );
        assert_eq!(
            naive(clock)(),
            group_lookup_rs::port::api::naive(timestamp(clock))
        );
    }

    #[test]
    fn times_before_the_epoch_keep_their_sign() {
        let clock = Clock::Frozen(-1_500_000_000);
        assert_eq!(whole_seconds(clock)(), -2);
        assert_eq!(
            UNIX_EPOCH.duration_since(system_time(clock)()).ok(),
            Some(Duration::from_millis(1500))
        );
    }
}
