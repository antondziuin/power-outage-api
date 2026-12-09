#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use worker_protocol::{
    JobPriority, PressureState, RejectReason, WorkerLimitsOverride, WorkerTelemetry,
};

const SWAP_WINDOW: Duration = Duration::from_secs(30);
const PSI_TIGHT_AVG10: f32 = 10.0;
const PSI_SHEDDING_AVG10: f32 = 25.0;

#[derive(Debug, Clone, Copy)]
pub struct MemoryLimits {
    pub max_browser_slots: u32,
    pub min_mem_available_mb: u64,
    pub soft_mem_available_mb: u64,
    pub max_swap_used_mb: u64,
    pub max_swap_growth_30s_mb: u64,
    pub chromium_recycle_rss_mb: u64,
}

#[derive(Debug, Clone, Default)]
pub struct HostSample {
    pub mem_total_mb: u64,
    pub mem_available_mb: u64,
    pub swap_total_mb: u64,
    pub swap_used_mb: u64,
    pub mem_psi_some_avg10: Option<f32>,
    pub worker_rss_mb: u64,
    pub chromium_rss_mb: u64,
    pub chromium_running: bool,
    pub cpu_load_1m: Option<f32>,
}

/// Parses Linux `/proc/meminfo` -> `(mem_total_mb, mem_available_mb, swap_total_mb, swap_used_mb)`.
pub fn parse_proc_meminfo(text: &str) -> (u64, u64, u64, u64) {
    let mut mem_total_kb = 0u64;
    let mut mem_avail_kb = None;
    let mut mem_free_kb = 0u64;
    let mut swap_total_kb = 0u64;
    let mut swap_free_kb = 0u64;

    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let val = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        match key.trim() {
            "MemTotal" => mem_total_kb = val,
            "MemAvailable" => mem_avail_kb = Some(val),
            "MemFree" => mem_free_kb = val,
            "SwapTotal" => swap_total_kb = val,
            "SwapFree" => swap_free_kb = val,
            _ => {}
        }
    }
    let avail_kb = mem_avail_kb.unwrap_or(mem_free_kb);
    let swap_used_kb = swap_total_kb.saturating_sub(swap_free_kb);
    (
        mem_total_kb / 1024,
        avail_kb / 1024,
        swap_total_kb / 1024,
        swap_used_kb / 1024,
    )
}

/// Parses Linux `/proc/pressure/memory` (`some avg10=1.23 avg60=...`).
pub fn parse_proc_pressure_memory(text: &str) -> Option<f32> {
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("some ") {
            continue;
        }
        for token in trimmed.split_whitespace().skip(1) {
            if let Some(v) = token.strip_prefix("avg10=")
                && let Ok(parsed) = v.parse::<f32>()
                && parsed.is_finite()
            {
                return Some(parsed.max(0.0));
            }
        }
    }
    None
}

/// Parses Linux `/proc/loadavg` -> 1-minute load average.
pub fn parse_proc_loadavg(text: &str) -> Option<f32> {
    text.split_whitespace()
        .next()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite())
}

/// Parses `Pss:` in KiB from Linux `/proc/<pid>/smaps_rollup` (avoids double-counting shared
/// Chromium binary pages across multi-process zygote/renderer/GPU trees).
pub fn parse_proc_smaps_pss_kb(text: &str) -> Option<u64> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Pss:") {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

/// Parses `VmRSS:` in KiB from Linux `/proc/<pid>/status`.
pub fn parse_proc_status_rss_kb(text: &str) -> u64 {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    0
}

/// Parses parent PID (`PPid:`) from Linux `/proc/<pid>/status`.
pub fn parse_proc_status_ppid(text: &str) -> Option<u32> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("PPid:") {
            return rest.split_whitespace().next()?.parse::<u32>().ok();
        }
    }
    None
}

/// Reads live memory/PSI/RSS telemetry on Linux; returns synthetic safe defaults on non-Linux dev hosts.
pub fn sample_host(chromium_root_pid: Option<u32>) -> HostSample {
    #[cfg(target_os = "linux")]
    {
        let (mem_total_mb, mem_available_mb, swap_total_mb, swap_used_mb) =
            std::fs::read_to_string("/proc/meminfo")
                .map(|s| parse_proc_meminfo(&s))
                .unwrap_or((1024, 512, 0, 0));
        let mem_psi_some_avg10 = std::fs::read_to_string("/proc/pressure/memory")
            .ok()
            .and_then(|s| parse_proc_pressure_memory(&s));
        let cpu_load_1m = std::fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|s| parse_proc_loadavg(&s));
        let worker_rss_mb = std::fs::read_to_string("/proc/self/status")
            .map(|s| parse_proc_status_rss_kb(&s) / 1024)
            .unwrap_or(0);
        let (chromium_running, chromium_rss_mb) = match chromium_root_pid {
            Some(pid) => {
                let rss_kb = process_tree_rss_kb(pid);
                (rss_kb > 0, rss_kb / 1024)
            }
            None => (false, 0),
        };
        HostSample {
            mem_total_mb,
            mem_available_mb,
            swap_total_mb,
            swap_used_mb,
            mem_psi_some_avg10,
            worker_rss_mb,
            chromium_rss_mb,
            chromium_running,
            cpu_load_1m,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        HostSample {
            mem_total_mb: 2048,
            mem_available_mb: 1024,
            swap_total_mb: 0,
            swap_used_mb: 0,
            mem_psi_some_avg10: Some(0.0),
            worker_rss_mb: 16,
            chromium_rss_mb: 0,
            chromium_running: chromium_root_pid.is_some(),
            cpu_load_1m: Some(0.1),
        }
    }
}

#[cfg(target_os = "linux")]
fn process_tree_rss_kb(root_pid: u32) -> u64 {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return 0;
    };
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut rss_by_pid: HashMap<u32, u64> = HashMap::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(ToString::to_string) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let rss = std::fs::read_to_string(entry.path().join("smaps_rollup"))
            .ok()
            .and_then(|s| parse_proc_smaps_pss_kb(&s))
            .unwrap_or_else(|| parse_proc_status_rss_kb(&status));
        rss_by_pid.insert(pid, rss);
        if let Some(ppid) = parse_proc_status_ppid(&status) {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut total = 0u64;
    let mut stack = vec![root_pid];
    let mut visited = std::collections::HashSet::new();
    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        if let Some(rss) = rss_by_pid.get(&pid) {
            total = total.saturating_add(*rss);
        }
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids.iter().copied());
        }
    }
    total
}

struct GuardState {
    limits: MemoryLimits,
    paused: bool,
    in_flight_browser: u32,
    swap_history: VecDeque<(Instant, u64)>,
    last_sample: HostSample,
    home_proxy_ok: Option<bool>,
    proxyhub_ok: Option<bool>,
}

/// Adaptive memory & swap admission controller protecting the 1 GB GCP VM from OOM / swap thrash.
pub struct MemoryGuard {
    state: Mutex<GuardState>,
}

impl MemoryGuard {
    pub fn new(limits: MemoryLimits) -> Self {
        Self {
            state: Mutex::new(GuardState {
                limits,
                paused: false,
                in_flight_browser: 0,
                swap_history: VecDeque::with_capacity(16),
                last_sample: HostSample::default(),
                home_proxy_ok: None,
                proxyhub_ok: None,
            }),
        }
    }

    pub fn set_paused(&self, paused: bool) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.paused = paused;
    }

    pub fn set_egress_health(&self, home_proxy_ok: Option<bool>, proxyhub_ok: Option<bool>) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.home_proxy_ok = home_proxy_ok;
        s.proxyhub_ok = proxyhub_ok;
    }

    pub fn apply_limits(&self, ov: &WorkerLimitsOverride) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slots) = ov.max_browser_slots {
            s.limits.max_browser_slots = slots.clamp(1, 4);
        }
        if let Some(min_mb) = ov.min_mem_available_mb {
            s.limits.min_mem_available_mb = u64::from(min_mb.clamp(64, 4096));
            s.limits.soft_mem_available_mb = s
                .limits
                .soft_mem_available_mb
                .max(s.limits.min_mem_available_mb.saturating_add(32));
        }
        if let Some(soft_mb) = ov.soft_mem_available_mb {
            s.limits.soft_mem_available_mb = u64::from(soft_mb.clamp(96, 4096))
                .max(s.limits.min_mem_available_mb.saturating_add(32));
        }
        if let Some(max_swap) = ov.max_swap_used_mb {
            s.limits.max_swap_used_mb = u64::from(max_swap.clamp(16, 4096));
        }
        if let Some(rss) = ov.chromium_recycle_rss_mb {
            s.limits.chromium_recycle_rss_mb = u64::from(rss.clamp(128, 2048));
        }
    }

    pub fn update_sample(&self, sample: HostSample, now: Instant) -> WorkerTelemetry {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::record_sample_locked(&mut s, sample, now);
        Self::build_telemetry_locked(&s, now)
    }

    pub fn refresh(&self, chromium_root_pid: Option<u32>) -> WorkerTelemetry {
        let sample = sample_host(chromium_root_pid);
        self.update_sample(sample, Instant::now())
    }

    /// Evaluates whether a new browser job can safely be admitted without risking swap thrash.
    pub fn try_acquire_browser(
        &self,
        priority: JobPriority,
        sample: HostSample,
        now: Instant,
    ) -> Result<WorkerTelemetry, (RejectReason, WorkerTelemetry)> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::record_sample_locked(&mut s, sample, now);
        let tel = Self::build_telemetry_locked(&s, now);

        if s.paused {
            return Err((RejectReason::Paused, tel));
        }
        if s.in_flight_browser >= s.limits.max_browser_slots {
            return Err((RejectReason::Busy, tel));
        }
        if u64::from(tel.swap_used_mb) > s.limits.max_swap_used_mb
            || i64::from(tel.swap_growth_30s_mb) > s.limits.max_swap_growth_30s_mb as i64
        {
            return Err((RejectReason::SwapGuard, tel));
        }
        if tel.pressure_state == PressureState::Shedding {
            return Err((RejectReason::MemoryPressure, tel));
        }
        if tel.pressure_state == PressureState::Tight && priority == JobPriority::Background {
            return Err((RejectReason::MemoryPressure, tel));
        }

        s.in_flight_browser += 1;
        Ok(Self::build_telemetry_locked(&s, now))
    }

    pub fn release_browser(&self, chromium_root_pid: Option<u32>) -> WorkerTelemetry {
        let sample = sample_host(chromium_root_pid);
        let now = Instant::now();
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.in_flight_browser = s.in_flight_browser.saturating_sub(1);
        Self::record_sample_locked(&mut s, sample, now);
        Self::build_telemetry_locked(&s, now)
    }

    /// Decrements `in_flight_browser` without sampling `/proc` (used by RAII drop guards on
    /// task abort/cancel/panic so a WebSocket disconnect can never permanently leak a slot).
    pub fn release_browser_slot(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.in_flight_browser = s.in_flight_browser.saturating_sub(1);
    }

    /// Returns true if Chromium RSS exceeds the recycle watermark and no job is currently running.
    pub fn should_recycle_chromium(&self) -> bool {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.in_flight_browser == 0
            && s.last_sample.chromium_running
            && s.last_sample.chromium_rss_mb > s.limits.chromium_recycle_rss_mb
    }

    pub fn in_flight_browser(&self) -> u32 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight_browser
    }

    fn record_sample_locked(s: &mut GuardState, sample: HostSample, now: Instant) {
        while let Some((ts, _)) = s.swap_history.front() {
            if now.saturating_duration_since(*ts) > SWAP_WINDOW {
                s.swap_history.pop_front();
            } else {
                break;
            }
        }
        s.swap_history.push_back((now, sample.swap_used_mb));
        s.last_sample = sample;
    }

    fn swap_growth_locked(s: &GuardState) -> u64 {
        let Some((_, oldest)) = s.swap_history.front() else {
            return 0;
        };
        s.last_sample.swap_used_mb.saturating_sub(*oldest)
    }

    fn classify_pressure_locked(s: &GuardState, swap_growth: u64) -> PressureState {
        let lim = &s.limits;
        let sample = &s.last_sample;
        let psi = sample.mem_psi_some_avg10.unwrap_or(0.0);

        if sample.mem_available_mb < lim.min_mem_available_mb
            || sample.swap_used_mb > lim.max_swap_used_mb
            || swap_growth > lim.max_swap_growth_30s_mb
            || psi >= PSI_SHEDDING_AVG10
        {
            return PressureState::Shedding;
        }
        if sample.mem_available_mb < lim.soft_mem_available_mb || psi >= PSI_TIGHT_AVG10 {
            return PressureState::Tight;
        }
        PressureState::Ok
    }

    fn build_telemetry_locked(s: &GuardState, _now: Instant) -> WorkerTelemetry {
        let swap_growth = Self::swap_growth_locked(s);
        let pressure = Self::classify_pressure_locked(s, swap_growth);
        let available_slots = if s.paused || pressure == PressureState::Shedding {
            0
        } else {
            s.limits
                .max_browser_slots
                .saturating_sub(s.in_flight_browser)
        };
        WorkerTelemetry {
            mem_total_mb: u32::try_from(s.last_sample.mem_total_mb).unwrap_or(u32::MAX),
            mem_available_mb: u32::try_from(s.last_sample.mem_available_mb).unwrap_or(u32::MAX),
            swap_total_mb: u32::try_from(s.last_sample.swap_total_mb).unwrap_or(u32::MAX),
            swap_used_mb: u32::try_from(s.last_sample.swap_used_mb).unwrap_or(u32::MAX),
            swap_growth_30s_mb: i32::try_from(swap_growth).unwrap_or(i32::MAX),
            mem_psi_some_avg10: s.last_sample.mem_psi_some_avg10,
            worker_rss_mb: u32::try_from(s.last_sample.worker_rss_mb).unwrap_or(u32::MAX),
            chromium_rss_mb: u32::try_from(s.last_sample.chromium_rss_mb).unwrap_or(u32::MAX),
            chromium_running: s.last_sample.chromium_running,
            cpu_load_1m: s.last_sample.cpu_load_1m,
            in_flight_browser: s.in_flight_browser,
            max_browser_slots: s.limits.max_browser_slots,
            available_browser_slots: available_slots,
            pressure_state: pressure,
            home_proxy_ok: s.home_proxy_ok,
            proxyhub_ok: s.proxyhub_ok,
            paused: s.paused,
        }
    }
}
