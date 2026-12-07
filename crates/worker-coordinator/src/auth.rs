use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use worker_protocol::WorkerLimitsOverride;

const LOCKOUT_WINDOW: Duration = Duration::from_secs(15 * 60);
const MAX_BAD_ATTEMPTS: u32 = 10;
const MAX_TRACKED_IPS: usize = 4096;

#[derive(Debug, Clone, Deserialize)]
pub struct WorkerTokenEntry {
    pub token_sha256: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub limits: Option<WorkerLimitsOverride>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedWorker {
    /// Expected worker_id if bound to a per-worker entry (`None` for shared single token).
    pub bound_worker_id: Option<String>,
    pub limits: Option<WorkerLimitsOverride>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthDecision {
    Allowed(AuthenticatedWorker),
    Unauthorized,
    Forbidden,
    RateLimited { retry_after_secs: u64 },
}

struct StoredCred {
    worker_id: Option<String>,
    sha256: [u8; 32],
    enabled: bool,
    limits: Option<WorkerLimitsOverride>,
}

pub struct WorkerAuth {
    creds: Vec<StoredCred>,
    failures: Mutex<HashMap<String, (Instant, u32)>>,
}

impl WorkerAuth {
    pub fn empty() -> Self {
        Self {
            creds: Vec::new(),
            failures: Mutex::new(HashMap::new()),
        }
    }

    pub fn from_config(tokens_file: Option<&Path>, single_token: &str) -> Result<Self, String> {
        let mut creds = Vec::new();
        if let Some(path) = tokens_file
            && path.exists()
        {
            let raw = std::fs::read_to_string(path)
                .map_err(|e| format!("read worker tokens file {}: {e}", path.display()))?;
            let map: HashMap<String, WorkerTokenEntry> = serde_json::from_str(&raw)
                .map_err(|e| format!("parse worker tokens file {}: {e}", path.display()))?;
            for (worker_id, entry) in map {
                let hash = decode_hex32(&entry.token_sha256)
                    .ok_or_else(|| format!("invalid token_sha256 for worker '{worker_id}'"))?;
                creds.push(StoredCred {
                    worker_id: Some(worker_id),
                    sha256: hash,
                    enabled: entry.enabled,
                    limits: entry.limits,
                });
            }
        }
        if !single_token.is_empty() {
            creds.push(StoredCred {
                worker_id: None,
                sha256: sha256_bytes(single_token.as_bytes()),
                enabled: true,
                limits: None,
            });
        }
        Ok(Self {
            creds,
            failures: Mutex::new(HashMap::new()),
        })
    }

    pub fn is_configured(&self) -> bool {
        !self.creds.is_empty()
    }

    pub fn verify(&self, peer_key: &str, bearer_token: Option<&str>) -> AuthDecision {
        // Check lockout first
        {
            let mut map = self.failures.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((first, count)) = map.get(peer_key).copied() {
                if first.elapsed() >= LOCKOUT_WINDOW {
                    map.remove(peer_key);
                } else if count >= MAX_BAD_ATTEMPTS {
                    let rem = LOCKOUT_WINDOW
                        .saturating_sub(first.elapsed())
                        .as_secs()
                        .max(1);
                    return AuthDecision::RateLimited {
                        retry_after_secs: rem,
                    };
                }
            }
        }

        let Some(token) = bearer_token.map(str::trim).filter(|t| !t.is_empty()) else {
            self.record_failure(peer_key);
            return AuthDecision::Unauthorized;
        };
        let candidate = sha256_bytes(token.as_bytes());
        let mut matched: Option<&StoredCred> = None;
        for cred in &self.creds {
            if bool::from(cred.sha256.ct_eq(&candidate)) {
                matched = Some(cred);
            }
        }
        match matched {
            Some(c) if c.enabled => {
                self.failures
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(peer_key);
                AuthDecision::Allowed(AuthenticatedWorker {
                    bound_worker_id: c.worker_id.clone(),
                    limits: c.limits.clone(),
                })
            }
            Some(_) => {
                self.record_failure(peer_key);
                AuthDecision::Forbidden
            }
            None => {
                self.record_failure(peer_key);
                AuthDecision::Unauthorized
            }
        }
    }

    fn record_failure(&self, peer_key: &str) {
        let mut map = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_TRACKED_IPS && !map.contains_key(peer_key) {
            map.retain(|_, (at, _)| at.elapsed() < LOCKOUT_WINDOW);
            if map.len() >= MAX_TRACKED_IPS {
                let entry = map
                    .entry("*".to_string())
                    .or_insert_with(|| (Instant::now(), 0));
                entry.1 = entry.1.saturating_add(1);
                return;
            }
        }
        let now = Instant::now();
        let entry = map.entry(peer_key.to_string()).or_insert_with(|| (now, 0));
        if entry.0.elapsed() >= LOCKOUT_WINDOW {
            *entry = (now, 1);
        } else {
            entry.1 = entry.1.saturating_add(1);
        }
    }
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

pub fn sha256_hex(data: &[u8]) -> String {
    let bytes = sha256_bytes(data);
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn decode_hex32(hex: &str) -> Option<[u8; 32]> {
    let hex = hex.trim();
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let (chunks, _) = hex.as_bytes().as_chunks::<2>();
    for (i, chunk) in chunks.iter().enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}
