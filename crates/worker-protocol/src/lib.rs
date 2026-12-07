#![forbid(unsafe_code)]

use std::io::{Read, Write};

use base64::Engine;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_WS_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_UNCOMPRESSED_HTML_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_HEARTBEAT_INTERVAL_SECS: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PressureState {
    #[default]
    Ok,
    Tight,
    Shedding,
}

impl PressureState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Tight => "tight",
            Self::Shedding => "shedding",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    MemoryPressure,
    SwapGuard,
    Busy,
    Paused,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPriority {
    Interactive,
    Scheduled,
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorkerCapabilities {
    #[serde(default)]
    pub browser_cdp: bool,
    #[serde(default)]
    pub http_fetch: bool,
    #[serde(default)]
    pub home_proxy: bool,
    #[serde(default)]
    pub proxyhub: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorkerLimitsOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_browser_slots: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_mem_available_mb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft_mem_available_mb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_swap_used_mb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chromium_recycle_rss_mb: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct WorkerTelemetry {
    pub mem_total_mb: u32,
    pub mem_available_mb: u32,
    pub swap_total_mb: u32,
    pub swap_used_mb: u32,
    #[serde(default)]
    pub swap_growth_30s_mb: i32,
    #[serde(default)]
    pub mem_psi_some_avg10: Option<f32>,
    #[serde(default)]
    pub worker_rss_mb: u32,
    #[serde(default)]
    pub chromium_rss_mb: u32,
    #[serde(default)]
    pub chromium_running: bool,
    #[serde(default)]
    pub cpu_load_1m: Option<f32>,
    pub in_flight_browser: u32,
    pub max_browser_slots: u32,
    pub available_browser_slots: u32,
    pub pressure_state: PressureState,
    #[serde(default)]
    pub home_proxy_ok: Option<bool>,
    #[serde(default)]
    pub proxyhub_ok: Option<bool>,
    #[serde(default)]
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JobPayload {
    FetchDtekSchedule {
        source_id: String,
        url: String,
        allow_proxy: bool,
    },
    LookupDtekStreet {
        source_id: String,
        url: String,
        settlement: String,
        street: String,
        allow_proxy: bool,
    },
}

impl JobPayload {
    pub fn source_id(&self) -> &str {
        match self {
            Self::FetchDtekSchedule { source_id, .. }
            | Self::LookupDtekStreet { source_id, .. } => source_id,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::FetchDtekSchedule { .. } => "fetch_dtek_schedule",
            Self::LookupDtekStreet { .. } => "lookup_dtek_street",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum JobOutcome {
    DtekSchedule {
        html_gzip_b64: String,
        messages_json: Value,
    },
    DtekStreetLookup {
        raw_json: Value,
        context_json: Value,
        request_data: Vec<(String, String)>,
        invalid_json: bool,
    },
    Error {
        class: String,
        message: String,
        #[serde(default)]
        retryable: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerToServer {
    Hello {
        protocol_version: u32,
        worker_id: String,
        version: String,
        arch: String,
        capabilities: WorkerCapabilities,
        telemetry: WorkerTelemetry,
    },
    Heartbeat {
        telemetry: WorkerTelemetry,
    },
    CapacityUpdate {
        telemetry: WorkerTelemetry,
    },
    JobAccepted {
        job_id: String,
    },
    JobRejected {
        job_id: String,
        reason: RejectReason,
        telemetry: WorkerTelemetry,
    },
    JobResult {
        job_id: String,
        outcome: JobOutcome,
        channel_used: String,
        #[serde(default)]
        proxy_country: Option<String>,
        elapsed_ms: u64,
        #[serde(default)]
        bytes_sent: u64,
        #[serde(default)]
        bytes_received: u64,
        telemetry: WorkerTelemetry,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerToWorker {
    Welcome {
        protocol_version: u32,
        heartbeat_interval_secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assigned_limits: Option<WorkerLimitsOverride>,
    },
    JobDispatch {
        job_id: String,
        priority: JobPriority,
        timeout_ms: u64,
        job: JobPayload,
    },
    JobCancel {
        job_id: String,
    },
    Control {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        paused: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limits: Option<WorkerLimitsOverride>,
        #[serde(default)]
        recycle_browser: bool,
    },
}

/// Gzip-compresses HTML and base64-encodes it for low-egress WSS transfer.
pub fn encode_html_gzip(html: &str) -> Result<String, String> {
    if html.len() > MAX_UNCOMPRESSED_HTML_BYTES {
        return Err(format!(
            "HTML exceeds maximum allowed size ({} > {})",
            html.len(),
            MAX_UNCOMPRESSED_HTML_BYTES
        ));
    }
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(html.as_bytes())
        .map_err(|e| format!("gzip write: {e}"))?;
    let gz = encoder.finish().map_err(|e| format!("gzip finish: {e}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(gz))
}

/// Base64-decodes and gzip-decompresses HTML with a strict zip-bomb limit.
pub fn decode_html_gzip(b64: &str) -> Result<String, String> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .map_err(|e| format!("base64 decode: {e}"))?;
    let decoder = GzDecoder::new(raw.as_slice());
    let limit = (MAX_UNCOMPRESSED_HTML_BYTES + 1) as u64;
    let mut out = Vec::new();
    decoder
        .take(limit)
        .read_to_end(&mut out)
        .map_err(|e| format!("gzip decode: {e}"))?;
    if out.len() > MAX_UNCOMPRESSED_HTML_BYTES {
        return Err("decompressed HTML exceeded maximum allowed size".to_string());
    }
    String::from_utf8(out).map_err(|e| format!("utf8 decode: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_gzip_roundtrip_and_ratio() {
        let html = "<html><body>DisconSchedule.preset = {}; ".repeat(5000);
        let encoded = encode_html_gzip(&html).unwrap();
        assert!(encoded.len() < html.len() / 5);
        let decoded = decode_html_gzip(&encoded).unwrap();
        assert_eq!(decoded, html);
    }

    #[test]
    fn protocol_messages_roundtrip() {
        let hello = WorkerToServer::Hello {
            protocol_version: PROTOCOL_VERSION,
            worker_id: "worker-test-1".into(),
            version: "0.1.0".into(),
            arch: "x86_64".into(),
            capabilities: WorkerCapabilities {
                browser_cdp: true,
                http_fetch: false,
                home_proxy: true,
                proxyhub: true,
            },
            telemetry: WorkerTelemetry {
                mem_total_mb: 969,
                mem_available_mb: 580,
                swap_total_mb: 2048,
                swap_used_mb: 1,
                swap_growth_30s_mb: 0,
                mem_psi_some_avg10: Some(0.0),
                worker_rss_mb: 16,
                chromium_rss_mb: 220,
                chromium_running: true,
                cpu_load_1m: Some(0.25),
                in_flight_browser: 0,
                max_browser_slots: 1,
                available_browser_slots: 1,
                pressure_state: PressureState::Ok,
                home_proxy_ok: Some(true),
                proxyhub_ok: Some(true),
                paused: false,
            },
        };
        let raw = serde_json::to_string(&hello).unwrap();
        let back: WorkerToServer = serde_json::from_str(&raw).unwrap();
        assert_eq!(hello, back);

        let dispatch = ServerToWorker::JobDispatch {
            job_id: "job-1".into(),
            priority: JobPriority::Scheduled,
            timeout_ms: 45_000,
            job: JobPayload::FetchDtekSchedule {
                source_id: "dtek-kyiv".into(),
                url: "https://www.dtek-kem.com.ua/ua/shutdowns".into(),
                allow_proxy: true,
            },
        };
        let raw2 = serde_json::to_string(&dispatch).unwrap();
        let back2: ServerToWorker = serde_json::from_str(&raw2).unwrap();
        assert_eq!(dispatch, back2);
    }

    #[test]
    fn rejects_zip_bomb_over_limit() {
        // Compress 17 MiB of zeros (tiny compressed payload, exceeds 16 MiB limit)
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        let chunk = vec![b'A'; 1024 * 1024];
        for _ in 0..17 {
            encoder.write_all(&chunk).unwrap();
        }
        let gz = encoder.finish().unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(gz);
        let err = decode_html_gzip(&b64).unwrap_err();
        assert!(err.contains("exceeded"));
    }
}
