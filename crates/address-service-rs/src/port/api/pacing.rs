//! A bounded, per-source controller for the interval between real address requests.
//! All times use the service's monotonic clock. No addresses or wall times are stored.
use super::*;

const QUARTER: f64 = 900.0;
const EXTRA: [f64; 6] = [0.0, 0.5, 1.0, 2.0, 3.0, 5.0];

#[derive(Default, Clone, Copy)]
struct Counts {
    requests: u32,
    refused: u32,
}

#[derive(Default)]
pub(super) struct Pacing {
    // Four completed quarters are evaluated before counting the next request.
    quarters: [Counts; 4],
    start: Option<f64>,
    filled: usize,
    level: usize,
    streets: usize,
    next_change: f64,
}

impl Pacing {
    fn ceiling(&self, refresh: f64, base: f64) -> f64 {
        // Reserve at least 20% of the target cycle for network/storage work.
        // Breaker pauses and slow responses can still make the cycle longer.
        if self.streets == 0 || refresh <= 0.0 {
            return 0.0;
        }
        (0.8 * refresh / self.streets as f64 - base).max(0.0)
    }

    fn extra(&self, ceiling: f64) -> f64 {
        EXTRA[self.level].min(ceiling)
    }

    fn set_plan(&mut self, streets: usize, refresh: f64, base: f64) {
        if streets == 0 {
            *self = Self::default();
            return;
        }
        self.streets = streets;
        let cap = self.ceiling(refresh, base);
        // Do not accumulate hidden steps above the cap as the plan grows.
        while self.level > 0 && EXTRA[self.level - 1] >= cap {
            self.level -= 1;
        }
    }

    fn evaluate(&mut self, now: f64, cap: f64) -> Counts {
        let mut hour = Counts::default();
        let mut affected = 0;
        for bucket in self.quarters {
            hour.requests += bucket.requests;
            hour.refused += bucket.refused;
            affected += usize::from(bucket.refused > 0);
        }
        if now < self.next_change || hour.requests < 40 {
            return hour;
        }
        let old = self.level;
        if affected >= 3
            && self.quarters[3].refused > 0
            && hour.refused * 100 >= hour.requests * 5
            && self.level + 1 < EXTRA.len()
            && EXTRA[self.level] < cap
        {
            self.level += 1;
        } else if hour.refused * 100 <= hour.requests {
            self.level = self.level.saturating_sub(1);
        }
        if self.level != old {
            self.next_change = now + 4.0 * QUARTER;
        }
        hour
    }

    fn observe(&mut self, now: f64, refused: bool, cap: f64) -> Option<Counts> {
        let start = *self.start.get_or_insert(now);
        let elapsed = ((now - start) / QUARTER).floor();
        let mut summary = None;
        if !(0.0..4.0).contains(&elapsed) {
            *self = Self {
                streets: self.streets,
                start: Some(now),
                ..Self::default()
            };
        } else {
            for step in 1..=elapsed as usize {
                self.filled = (self.filled + 1).min(4);
                // After a gap, only the latest completed window is actionable.
                if self.filled == 4 && step == elapsed as usize {
                    summary = Some(self.evaluate(now, cap));
                }
                self.quarters.rotate_left(1);
                self.quarters[3] = Counts::default();
                self.start = Some(start + step as f64 * QUARTER);
            }
        }
        let current = &mut self.quarters[3];
        current.requests += 1;
        current.refused += u32::from(refused);
        summary
    }
}

impl AddressService {
    pub(super) fn pace_plan(&self, source: &str, streets: usize) {
        let cfg = self.settings();
        self.st().pacing.entry(source.into()).or_default().set_plan(
            streets,
            cfg.address_refresh_interval,
            cfg.address_min_delay,
        );
    }

    // Called under the source lock, after Pace and the recovery ramp reserved
    // their minimum. A sweep respects the delay but has its own failure policy.
    pub(super) fn pace_result(&self, source: &str, sample: Option<bool>) {
        let now = self.clock();
        let cfg = self.settings();
        let mut state = self.st();
        let Some(pace) = state.pacing.get_mut(source) else {
            return;
        };
        if pace.streets == 0 {
            return;
        }
        let cap = pace.ceiling(cfg.address_refresh_interval, cfg.address_min_delay);
        let summary = sample.and_then(|refused| pace.observe(now, refused, cap));
        let extra = pace.extra(cap);
        let streets = pace.streets;
        if let Some(next) = state.next_request.get_mut(source) {
            *next += extra;
        }
        drop(state);
        if let Some(hour) = summary {
            self.log(log::Level::Info, &format!(
                "[{source}] address pacing requests={} refused={} streets={streets} extra_s={extra:.3} cap_s={cap:.3}",
                hour.requests, hour.refused
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hour(pace: &mut Pacing, start: usize, every: usize, streets: usize) -> f64 {
        pace.set_plan(streets, 300.0, 0.5);
        let cap = pace.ceiling(300.0, 0.5);
        for i in 0..120 {
            pace.observe((start + i * 30) as f64, i % every == every - 1, cap);
        }
        pace.extra(cap)
    }

    #[test]
    fn refuses_to_learn_from_one_burst_sparse_requests_or_an_old_outage() {
        for (n, duration) in [(8, 3600), (120, 900), (120, 2700)] {
            let mut pace = Pacing::default();
            for i in 0..n {
                let t = i * 3600 / n;
                pace.observe(t as f64, t < duration, 5.0);
            }
            pace.observe(3600.0, false, 5.0);
            assert_eq!(pace.level, 0);
        }
    }

    #[test]
    fn gradual_per_source_ramp_hysteresis_and_decay() {
        let mut a = Pacing::default();
        let mut b = Pacing::default();
        for (i, expected) in [0.0, 0.5, 1.0, 2.0, 3.0, 5.0, 5.0].into_iter().enumerate() {
            assert_eq!(hour(&mut a, i * 3600, 5 + i % 2, 20), expected);
            assert_eq!(hour(&mut b, i * 3600, 120, 20), 0.0);
        }
        // 2.5% holds the step. After 45 clean minutes the rolling hour has 1/120.
        assert_eq!(hour(&mut a, 7 * 3600, 40, 20), 5.0);
        assert_eq!(hour(&mut a, 8 * 3600, 500, 20), 3.0);
        assert_eq!(hour(&mut a, 9 * 3600, 500, 20), 2.0);
        a.observe(12.0 * 3600.0, false, 5.0);
        assert_eq!(a.level, 0);
    }

    #[test]
    fn larger_plan_clamps_immediately_and_cannot_bank_excess_steps() {
        let mut p = Pacing::default();
        for h in 0..7 {
            hour(&mut p, h * 3600, 5, 135);
        }
        let cap = p.ceiling(300.0, 0.5);
        assert_eq!(p.level, 3);
        assert!(((0.5 + p.extra(cap)) * 135.0 - 240.0).abs() < 1e-6);
        p.set_plan(240, 300.0, 0.5);
        assert_eq!(p.level, 1);
        p.set_plan(500, 300.0, 0.5);
        assert_eq!(p.level, 0);
        assert_eq!(p.ceiling(0.0, 0.5), 0.0);
        p.set_plan(0, 300.0, 0.5);
        assert_eq!(p.filled, 0);
    }
}
