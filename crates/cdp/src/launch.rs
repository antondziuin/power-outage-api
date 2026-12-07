//! Starting chromium-headless-shell as the pinned driver (rebrowser-playwright 1.64.100,
//! playwright-core 1.64) starts it: the same command line, except that the DevTools connection
//! is a WebSocket on a loopback port (`--remote-debugging-port=0`) where Playwright uses
//! `--remote-debugging-pipe`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};

use crate::error::Error;

/// The chromium-headless-shell revision of the pinned driver (`browsers.json`).
pub const HEADLESS_SHELL_REVISION: &str = "1248";

/// The features Playwright 1.64 turns off (`chromiumSwitches.ts`).
const DISABLED_FEATURES: [&str; 18] = [
    "AvoidUnnecessaryBeforeUnloadCheckSync",
    "DestroyProfileOnBrowserClose",
    "DialMediaRouteProvider",
    "GlobalMediaControls",
    "HttpsUpgrades",
    "LensOverlay",
    "MediaRouter",
    "PaintHolding",
    "ThirdPartyStoragePartitioning",
    "BlockOriginHeaderModificationOnRedirect",
    "AvoidCorsURLLoaderRestartOnRedirect",
    "Translate",
    "AutoDeElevate",
    "OptimizationHints",
    "NetworkTimeServiceQuerying",
    "AimEnabled",
    "msForceBrowserSignIn",
    "msEdgeUpdateLaunchServicesPreferredVersion",
];

/// Playwright 1.64's switch list (`chromiumSwitches()`), `--disable-features` at its place.
const SWITCHES: &str = "--disable-field-trial-config --disable-background-networking \
    --disable-background-timer-throttling --disable-backgrounding-occluded-windows \
    --disable-back-forward-cache --disable-breakpad --disable-client-side-phishing-detection \
    --disable-component-extensions-with-background-pages --disable-component-update \
    --no-default-browser-check --disable-default-apps --disable-dev-shm-usage \
    --disable-edgeupdater --disable-extensions FEATURES \
    --enable-features=CDPScreenshotNewSurface --allow-pre-commit-input --disable-hang-monitor \
    --disable-ipc-flooding-protection --disable-popup-blocking --disable-prompt-on-repost \
    --disable-renderer-backgrounding --disable-updater-scheduler --force-color-profile=srgb \
    --metrics-recording-only --no-first-run --password-store=basic --use-mock-keychain \
    --no-service-autorun --export-tagged-pdf --disable-search-engine-choice-screen \
    --unsafely-disable-devtools-self-xss-warnings --edge-skip-compat-layer-relaunch \
    --disable-infobars --disable-sync \
    --enable-unsafe-swiftshader --headless --hide-scrollbars --mute-audio \
    --blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4 \
    --no-sandbox";

const BLINK_PREFIX: &str = "--disable-blink-features=";
const BLINK_SETTINGS_PREFIX: &str = "--blink-settings=";

/// A proxy of the browser or of a context, as Playwright's `proxy` option.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ProxySettings {
    pub server: String,
    pub bypass: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl std::fmt::Debug for ProxySettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxySettings")
            .field("server", &redact_proxy_server(&self.server))
            .field("bypass", &self.bypass)
            .field("username", &self.username.as_ref().map(|_| "[redacted]"))
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

fn redact_proxy_server(server: &str) -> String {
    let (prefix, rest) = match server.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => (String::new(), server),
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{prefix}[redacted]@{host}{tail}"),
        None => server.to_string(),
    }
}

impl ProxySettings {
    /// `normalizeProxySettings`: the server as `<scheme>://<host>` (`http://` when the text has
    /// no scheme), the bypass entries trimmed; SOCKS with credentials refused.
    pub fn normalized(&self) -> Result<ProxySettings, Error> {
        let server = self.server.as_str();
        let (scheme, rest) = match server.split_once("://") {
            Some((scheme, rest)) if !scheme.is_empty() && !rest.is_empty() => {
                (scheme.to_ascii_lowercase(), rest)
            }
            _ => ("http".to_string(), server),
        };
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host = host
            .rsplit_once('@')
            .map_or(host, |p| p.1)
            .to_ascii_lowercase();
        let host = match (scheme.as_str(), host.rsplit_once(':')) {
            ("http", Some((h, "80"))) | ("https", Some((h, "443"))) => h.to_string(),
            _ => host.clone(),
        };
        let credentials = self.username.as_deref().is_some_and(|u| !u.is_empty())
            || self.password.as_deref().is_some_and(|p| !p.is_empty());
        if scheme == "socks4" && credentials {
            return Err(Error::plain(
                "Socks4 proxy protocol does not support authentication",
            ));
        }
        if scheme == "socks5" && credentials {
            return Err(Error::plain(
                "Browser does not support socks5 proxy authentication",
            ));
        }
        let bypass = self.bypass.as_ref().map(|b| {
            b.split(',')
                .map(|t| t.trim().to_string())
                .collect::<Vec<_>>()
                .join(",")
        });
        Ok(ProxySettings {
            server: format!("{}//{host}", scheme_with_colon(&scheme)),
            bypass,
            username: self.username.clone(),
            password: self.password.clone(),
        })
    }

    /// The host of the server URL (`new URL(server).hostname`).
    pub fn hostname(&self) -> String {
        let rest = self.server.split_once("://").map_or(&*self.server, |p| p.1);
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host = host.rsplit_once('@').map_or(host, |p| p.1);
        if host.starts_with('[') {
            return host.split(']').next().unwrap_or_default().to_string() + "]";
        }
        host.split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
    }
}

fn scheme_with_colon(scheme: &str) -> String {
    format!("{scheme}:")
}

/// `shouldProxyLoopback(bypass)`: loopback goes through the proxy unless the bypass list names
/// a loopback host itself.
pub fn should_proxy_loopback(bypass: Option<&str>) -> bool {
    let hosts: Vec<&str> = bypass.unwrap_or("").split(',').map(str::trim).collect();
    ![
        "localhost",
        "127.0.0.1",
        "::1",
        "[::]",
        "[::1]",
        "<loopback>",
        "<-loopback>",
    ]
    .iter()
    .any(|h| hosts.contains(h))
}

/// What `chromium.launch(headless=True, args=..., proxy=...)` is given.
#[derive(Clone, Debug, Default)]
pub struct LaunchArgs {
    /// The caller's `args`.
    pub args: Vec<String>,
    /// The launch `proxy`, already normalized.
    pub proxy: Option<ProxySettings>,
    /// `REBROWSER_PATCHES_WEBDRIVER_FIX` is not `"0"`: `--disable-blink-features` merged with
    /// `AutomationControlled`.
    pub webdriver_fix: bool,
}

fn merge_blink_settings(entries: &[&str]) -> String {
    let mut merged: Vec<(String, String)> = Vec::new();
    for entry in entries {
        let body = entry.strip_prefix(BLINK_SETTINGS_PREFIX).unwrap_or(entry);
        for raw in body.split(',') {
            let item = raw.trim();
            if item.is_empty() {
                continue;
            }
            let key = item.split_once('=').map_or(item, |(k, _)| k.trim());
            if let Some((_, existing)) = merged.iter_mut().find(|(k, _)| k == key) {
                *existing = item.to_string();
            } else {
                merged.push((key.to_string(), item.to_string()));
            }
        }
    }
    let joined: Vec<&str> = merged.iter().map(|(_, v)| v.as_str()).collect();
    format!("{BLINK_SETTINGS_PREFIX}{}", joined.join(","))
}

/// Playwright's `_innerDefaultArgs(options)` for a headless launch without the sandbox: the
/// switches (with merged `--blink-settings=` and exact duplicates removed), the proxy switches,
/// then the caller's arguments.
pub fn default_args(launch: &LaunchArgs) -> Result<Vec<String>, Error> {
    if launch.args.iter().any(|a| a.starts_with("--user-data-dir")) {
        return Err(Error::plain(
            "Pass userDataDir parameter to `browserType.launchPersistentContext(userDataDir, options)` instead of specifying '--user-data-dir' argument",
        ));
    }
    if launch
        .args
        .iter()
        .any(|a| a.starts_with("--remote-debugging-pipe"))
    {
        return Err(Error::plain(
            "Playwright manages remote debugging connection itself.",
        ));
    }
    if launch.args.iter().any(|a| !a.starts_with('-')) {
        return Err(Error::plain("Arguments can not specify page to be opened"));
    }
    let disable_swiftshader = launch
        .args
        .iter()
        .any(|a| a == "--disable-software-rasterizer");
    let features = format!("--disable-features={}", DISABLED_FEATURES.join(","));
    let mut out: Vec<String> = SWITCHES
        .split_whitespace()
        .filter(|s| !(disable_swiftshader && *s == "--enable-unsafe-swiftshader"))
        .map(|s| {
            if s == "FEATURES" {
                features.clone()
            } else {
                s.to_string()
            }
        })
        .collect();
    // Merge all `--blink-settings=` entries across `SWITCHES` and `launch.args` into a single
    // switch (preserving key order, later key wins) so Chromium does not silently discard earlier
    // `--blink-settings=` flags.
    let mut blink_entries: Vec<&str> = Vec::new();
    let mut blink_slot: Option<usize> = None;
    for (idx, arg) in out.iter().enumerate() {
        if arg.starts_with(BLINK_SETTINGS_PREFIX) {
            if blink_slot.is_none() {
                blink_slot = Some(idx);
            }
            blink_entries.push(arg.as_str());
        }
    }
    for arg in &launch.args {
        if arg.starts_with(BLINK_SETTINGS_PREFIX) {
            blink_entries.push(arg.as_str());
        }
    }
    if let Some(slot) = blink_slot {
        let merged = merge_blink_settings(&blink_entries);
        if let Some(entry) = out.get_mut(slot) {
            *entry = merged;
        }
    }
    if let Some(proxy) = &launch.proxy {
        if proxy.server.starts_with("socks5:") {
            out.push(format!(
                "--host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE {}",
                proxy.hostname()
            ));
        }
        out.push(format!("--proxy-server={}", proxy.server));
        let mut rules: Vec<String> = Vec::new();
        if let Some(bypass) = proxy.bypass.as_deref().filter(|b| !b.is_empty()) {
            rules.extend(bypass.split(',').map(|t| {
                let t = t.trim();
                if t.starts_with('.') {
                    format!("*{t}")
                } else {
                    t.to_string()
                }
            }));
        }
        if should_proxy_loopback(proxy.bypass.as_deref()) {
            rules.push("<-loopback>".into());
        }
        if !rules.is_empty() {
            out.push(format!("--proxy-bypass-list={}", rules.join(";")));
        }
    }
    let push_unique = |out: &mut Vec<String>, arg: String| {
        if !out.iter().any(|existing| existing == &arg) {
            out.push(arg);
        }
    };
    if launch.webdriver_fix {
        let mut features = vec!["AutomationControlled".to_string()];
        for arg in launch.args.iter().filter(|a| a.starts_with(BLINK_PREFIX)) {
            for f in arg[BLINK_PREFIX.len()..].split(',').map(str::trim) {
                if !f.is_empty() && !features.iter().any(|x| x == f) {
                    features.push(f.to_string());
                }
            }
        }
        push_unique(&mut out, format!("{BLINK_PREFIX}{}", features.join(",")));
        for arg in launch
            .args
            .iter()
            .filter(|a| !a.starts_with(BLINK_PREFIX) && !a.starts_with(BLINK_SETTINGS_PREFIX))
        {
            push_unique(&mut out, arg.clone());
        }
    } else {
        for arg in launch
            .args
            .iter()
            .filter(|a| !a.starts_with(BLINK_SETTINGS_PREFIX))
        {
            push_unique(&mut out, arg.clone());
        }
    }
    Ok(out)
}

/// The folder Playwright keeps its browsers in: `PLAYWRIGHT_BROWSERS_PATH` (unless empty or
/// `"0"`), else `%LOCALAPPDATA%\ms-playwright` on Windows, `$XDG_CACHE_HOME/ms-playwright` or
/// `~/.cache/ms-playwright` on Linux, `~/Library/Caches/ms-playwright` on macOS.
pub fn browsers_path(env: impl Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(path) = env("PLAYWRIGHT_BROWSERS_PATH").filter(|p| !p.is_empty() && p != "0") {
        return PathBuf::from(path);
    }
    let home = || {
        PathBuf::from(
            env("HOME")
                .or_else(|| env("USERPROFILE"))
                .unwrap_or_default(),
        )
    };
    let cache = if cfg!(windows) {
        env("LOCALAPPDATA")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join("AppData").join("Local"))
    } else if cfg!(target_os = "macos") {
        home().join("Library").join("Caches")
    } else {
        env("XDG_CACHE_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".cache"))
    };
    cache.join("ms-playwright")
}

/// The chromium-headless-shell executable of the pinned revision under `browsers`.
pub fn headless_shell(browsers: &Path) -> PathBuf {
    let dir = browsers.join(format!("chromium_headless_shell-{HEADLESS_SHELL_REVISION}"));
    let (subdir, binary) = headless_shell_subpath();
    dir.join(subdir).join(binary)
}

fn headless_shell_subpath() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("chrome-headless-shell-win64", "chrome-headless-shell.exe")
    } else if cfg!(target_os = "macos") {
        let arch = if cfg!(target_arch = "aarch64") {
            "chrome-headless-shell-mac-arm64"
        } else {
            "chrome-headless-shell-mac-x64"
        };
        (arch, "chrome-headless-shell")
    } else {
        let arch = if cfg!(target_arch = "aarch64") {
            "chrome-headless-shell-linux-arm64"
        } else {
            "chrome-headless-shell-linux64"
        };
        (arch, "chrome-headless-shell")
    }
}

/// Candidate relative paths inside a Playwright `chromium_headless_shell-<rev>` directory.
fn headless_shell_candidates() -> &'static [(&'static str, &'static str)] {
    if cfg!(windows) {
        &[
            ("chrome-headless-shell-win64", "chrome-headless-shell.exe"),
            ("chrome-win", "headless_shell.exe"),
        ]
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            &[
                ("chrome-headless-shell-mac-arm64", "chrome-headless-shell"),
                ("chrome-mac", "headless_shell"),
            ]
        } else {
            &[
                ("chrome-headless-shell-mac-x64", "chrome-headless-shell"),
                ("chrome-mac", "headless_shell"),
            ]
        }
    } else if cfg!(target_arch = "aarch64") {
        &[
            ("chrome-headless-shell-linux-arm64", "chrome-headless-shell"),
            ("chrome-linux", "headless_shell"),
        ]
    } else {
        &[
            ("chrome-headless-shell-linux64", "chrome-headless-shell"),
            ("chrome-linux", "headless_shell"),
        ]
    }
}

/// Candidate relative paths inside a Playwright `chromium-<rev>` directory.
fn chromium_candidates() -> &'static [(&'static str, &'static str)] {
    if cfg!(windows) {
        &[("chrome-win64", "chrome.exe"), ("chrome-win", "chrome.exe")]
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            &[
                (
                    "chrome-mac-arm64",
                    "Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                ),
                ("chrome-mac", "Chromium.app/Contents/MacOS/Chromium"),
            ]
        } else {
            &[
                (
                    "chrome-mac-x64",
                    "Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                ),
                ("chrome-mac", "Chromium.app/Contents/MacOS/Chromium"),
            ]
        }
    } else if cfg!(target_arch = "aarch64") {
        &[("chrome-linux-arm64", "chrome"), ("chrome-linux", "chrome")]
    } else {
        &[("chrome-linux64", "chrome"), ("chrome-linux", "chrome")]
    }
}

fn find_highest_installed(
    browsers: &Path,
    prefix: &str,
    candidates: &[(&str, &str)],
) -> Option<PathBuf> {
    let entries = std::fs::read_dir(browsers).ok()?;
    let mut found: Vec<(u64, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rev) = name
            .to_str()
            .and_then(|n| n.strip_prefix(prefix))
            .and_then(|r| r.parse::<u64>().ok())
        else {
            continue;
        };
        let dir = entry.path();
        for &(subdir, bin) in candidates {
            let candidate = dir.join(subdir).join(bin);
            if candidate.is_file() {
                found.push((rev, candidate));
                break;
            }
        }
    }
    found.sort_by_key(|(rev, _)| *rev);
    found.pop().map(|(_, path)| path)
}

/// Resolves the headless browser executable:
/// 1. Explicit environment override (`POWER_BROWSER_EXECUTABLE`,
///    `DTEK_CHROME_HEADLESS_SHELL_EXECUTABLE`, or `CHROME_EXECUTABLE`) when set and non-blank.
/// 2. The pinned `chromium_headless_shell-<HEADLESS_SHELL_REVISION>` under `browsers_path(&env)`.
/// 3. The highest installed `chromium_headless_shell-*` (or `chromium-*`) revision under
///    `browsers_path(&env)` matching the host OS/architecture.
/// 4. Falls back to returning the pinned path so missing-browser diagnostics remain consistent.
pub fn resolve_headless_shell(env: impl Fn(&str) -> Option<String>) -> PathBuf {
    for var in [
        "POWER_BROWSER_EXECUTABLE",
        "DTEK_CHROME_HEADLESS_SHELL_EXECUTABLE",
        "CHROME_EXECUTABLE",
    ] {
        if let Some(raw) = env(var) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    let browsers = browsers_path(&env);
    let pinned = headless_shell(&browsers);
    if pinned.is_file() {
        return pinned;
    }
    if let Some(found) = find_highest_installed(
        &browsers,
        "chromium_headless_shell-",
        headless_shell_candidates(),
    ) {
        return found;
    }
    if let Some(found) = find_highest_installed(&browsers, "chromium-", chromium_candidates()) {
        return found;
    }
    pinned
}

/// A started browser process and its temporary profile, removed when it ends.
///
/// The browser's life is tied to this process's, also when this process ends without running
/// destructors (a kill, `panic=abort`, an OOM kill, an IIS recycle): on Windows the browser is in
/// a job object that kills it and its helpers when its last handle closes; on Linux it joins its
/// own process group (`setpgid`) and gets `SIGKILL` as its parent-death signal, and explicit
/// kill/drop signals the whole process group (`kill_process_group`). The profile of a hard crash
/// is left behind; `sweep_stale_profiles` removes it later.
pub(crate) struct Process {
    child: Option<Child>,
    #[cfg_attr(
        not(target_os = "linux"),
        expect(dead_code, reason = "Linux process-group kill uses pgid")
    )]
    pgid: Option<u32>,
    profile: Option<PathBuf>,
    #[cfg(windows)]
    job: Option<win32job::Job>,
}

static PROFILES: AtomicU64 = AtomicU64::new(0);

/// The name of every temporary profile starts with this, then `<pid of the owner>-`.
pub const PROFILE_PREFIX: &str = "dtek_chromium_profile-";

fn random_hex_128() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::with_capacity(32);
    for _ in 0..2 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(PROFILES.fetch_add(1, Ordering::SeqCst));
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

fn new_profile() -> Result<PathBuf, Error> {
    new_profile_in(&std::env::temp_dir())
}

fn new_profile_in(base: &Path) -> Result<PathBuf, Error> {
    let pid = std::process::id();
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    for _ in 0..16 {
        let dir = base.join(format!("{PROFILE_PREFIX}{pid}-{}", random_hex_128()));
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Error::plain(format!("{e}"))),
        }
    }
    Err(Error::plain(
        "Failed to create an exclusive temporary browser profile directory",
    ))
}

/// Removes the temporary profiles in the temporary folder whose owner process is gone (left by
/// an owner that ended without running destructors); returns how many were removed. Profiles of
/// this process and of running processes are kept; so is a profile whose owner cannot be told.
pub fn sweep_stale_profiles() -> usize {
    sweep_profiles_in(&std::env::temp_dir(), process_alive)
}

fn sweep_profiles_in(folder: &Path, alive: impl Fn(u32) -> Option<bool>) -> usize {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return 0;
    };
    let own = std::process::id();
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(owner) = name
            .to_str()
            .and_then(|n| n.strip_prefix(PROFILE_PREFIX))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if owner == own || alive(owner) != Some(false) || !is_plain_directory(&entry) {
            continue;
        }
        if std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(windows)]
fn is_plain_directory(entry: &std::fs::DirEntry) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    let Ok(ft) = entry.file_type() else {
        return false;
    };
    if !ft.is_dir() || ft.is_symlink() {
        return false;
    }
    std::fs::symlink_metadata(entry.path())
        .is_ok_and(|meta| (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) == 0)
}

#[cfg(not(windows))]
fn is_plain_directory(entry: &std::fs::DirEntry) -> bool {
    entry.file_type().is_ok_and(|ft| ft.is_dir())
}

/// Whether a process with this id runs (`None`: cannot be told).
pub fn process_alive(pid: u32) -> Option<bool> {
    if cfg!(target_os = "linux") {
        return Some(Path::new("/proc").join(pid.to_string()).exists());
    }
    let output = if cfg!(windows) {
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?
    } else {
        let status = std::process::Command::new("ps")
            .args(["-p", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        return Some(status.success());
    };
    if !output.status.success() {
        return None;
    }
    // A match is a CSV row with the id quoted in its second column; no match is a localized
    // message without quotes.
    let text = String::from_utf8_lossy(&output.stdout);
    Some(text.contains(&format!("\",\"{pid}\",\"")))
}

/// A job object that kills the browser and the processes it starts when its last handle closes,
/// which happens when this process ends, however it ends.
#[cfg(windows)]
fn job_for(child: &Child) -> Result<win32job::Job, Error> {
    let fail = |e: &dyn std::fmt::Display| {
        Error::plain(format!(
            "Failed to tie the browser process to this one: {e}"
        ))
    };
    let mut limits = win32job::ExtendedLimitInfo::new();
    limits.limit_kill_on_job_close();
    let job = win32job::Job::create_with_limit_info(&limits).map_err(|e| fail(&e))?;
    let handle = child
        .raw_handle()
        .ok_or_else(|| fail(&"the browser process has already exited"))?;
    job.assign_process(handle as isize).map_err(|e| fail(&e))?;
    Ok(job)
}

/// Isolates the browser into its own process group (`setpgid`) and makes the kernel kill it when
/// the spawning OS thread ends (NOTE: `Process::start` runs `Command::spawn` on permanent Tokio
/// worker threads, NEVER on ephemeral `spawn_blocking` threads, so `PR_SET_PDEATHSIG` fires only
/// when the runtime or process ends).
#[cfg(target_os = "linux")]
#[expect(
    unsafe_code,
    reason = "process-group isolation and the parent-death signal have to be set in the child between fork and exec, which only `pre_exec` allows"
)]
fn die_with_parent(command: &mut Command) {
    use rustix::process::{Signal, getpid, getppid, set_parent_process_death_signal, setpgid};

    let parent = getpid();
    // SAFETY: the closure runs in the forked child before exec, where only async-signal-safe
    // work is allowed. It makes three system calls (setpgid, prctl, and getppid), takes no lock
    // and does not allocate: the errors it returns are built from an errno or an error kind.
    unsafe {
        command.pre_exec(move || {
            // Put the browser and all its renderer/GPU/network helpers into their own process
            // group so `kill_process_group(pgid, Signal::KILL)` reaps the entire tree.
            setpgid(None, None)?;
            set_parent_process_death_signal(Some(Signal::KILL))?;
            // The parent may have died before the signal was set; then nobody would send it.
            if getppid() != Some(parent) {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            Ok(())
        });
    }
}

impl Process {
    /// Starts `executable` with `args` plus the profile, the DevTools port and
    /// `--no-startup-window`; returns the process and its DevTools WebSocket URL.
    pub(crate) async fn start(
        executable: &Path,
        args: &[String],
        timeout: Duration,
    ) -> Result<(Process, String), Error> {
        let exe_check = executable.to_path_buf();
        let exists = tokio::task::spawn_blocking(move || exe_check.is_file())
            .await
            .unwrap_or(false);
        if !exists {
            return Err(Error::plain(format!(
                "Executable doesn't exist at {}",
                executable.display()
            )));
        }
        // The browser's connections are its own: under POWER_OUTBOUND=loopback net-guard (ADR-033
        // D18) refuses the launch after the checks above, so a missing browser fails as it did.
        net_guard::check_launch(&executable.display().to_string())
            .map_err(|e| Error::plain(format!("Failed to launch the browser process: {e}")))?;
        let profile = tokio::task::spawn_blocking(new_profile)
            .await
            .map_err(|e| Error::plain(format!("{e}")))??;
        let mut command = Command::new(executable);
        command
            .args(args)
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--remote-debugging-port=0")
            .arg("--no-startup-window")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(target_os = "linux")]
        die_with_parent(&mut command);
        let child = command
            .spawn()
            .map_err(|e| Error::plain(format!("Failed to launch the browser process: {e}")));
        #[cfg_attr(not(windows), expect(unused_mut, reason = "the Windows job kills it"))]
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                remove_profile_async(profile).await;
                return Err(e);
            }
        };
        let pgid = child.id();
        #[cfg(windows)]
        let job = match job_for(&child) {
            Ok(job) => job,
            Err(e) => {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                remove_profile_async(profile).await;
                return Err(e);
            }
        };
        let port_file = profile.join("DevToolsActivePort");
        let mut process = Process {
            child: Some(child),
            pgid,
            profile: Some(profile),
            #[cfg(windows)]
            job: Some(job),
        };
        let started = Instant::now();
        loop {
            let port_check = port_file.clone();
            if let Ok(Ok(text)) =
                tokio::task::spawn_blocking(move || std::fs::read_to_string(&port_check)).await
            {
                let mut lines = text.lines();
                if let (Some(port), Some(path)) = (lines.next(), lines.next())
                    && !port.trim().is_empty()
                    && path.starts_with('/')
                {
                    let url = format!("ws://127.0.0.1:{}{}", port.trim(), path.trim());
                    return Ok((process, url));
                }
            }
            if let Some(Ok(Some(status))) = process.child.as_mut().map(Child::try_wait) {
                return Err(Error::plain(format!(
                    "Browser process exited early ({status})"
                )));
            }
            if started.elapsed() > timeout {
                process.kill().await;
                return Err(Error::plain(format!(
                    "Timeout {}ms exceeded while the browser was starting",
                    timeout.as_millis()
                )));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits up to `grace` for the process to end, then kills its entire process tree; removes
    /// the temporary profile off Tokio worker threads.
    pub(crate) async fn finish(mut self, grace: Duration) {
        let exited = match self.child.as_mut() {
            Some(child) => tokio::time::timeout(grace, child.wait()).await.is_ok(),
            None => true,
        };
        if !exited {
            self.kill().await;
        } else {
            // Reap any lingering renderer/GPU/network helpers in the group/job even after the
            // browser process exits cleanly.
            self.kill_tree();
            let _ = self.child.take();
        }
        if let Some(profile) = self.profile.take() {
            remove_profile_async(profile).await;
        }
    }

    /// Immediately terminates the browser and all subprocesses in its process tree without
    /// blocking the current thread.
    fn kill_tree(&mut self) {
        #[cfg(windows)]
        {
            // Dropping the sole job handle fires JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE across the
            // entire process tree immediately.
            drop(self.job.take());
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(raw) = self.pgid.and_then(|pid| i32::try_from(pid).ok())
                && let Some(pgid) = rustix::process::Pid::from_raw(raw)
            {
                let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
            }
        }
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
    }

    async fn kill(&mut self) {
        self.kill_tree();
        if let Some(mut child) = self.child.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
    }

    /// Whether the process has ended.
    pub(crate) fn exited(&mut self) -> bool {
        self.child
            .as_mut()
            .is_none_or(|child| !matches!(child.try_wait(), Ok(None)))
    }

    /// The process id (`None` once it has been waited for).
    pub(crate) fn pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
    }

    /// The temporary profile folder.
    pub(crate) fn profile(&self) -> &Path {
        self.profile.as_deref().unwrap_or_else(|| Path::new(""))
    }

    #[cfg(test)]
    pub(crate) fn spawn_sleeper_for_test() -> Result<Self, Error> {
        let profile = new_profile()?;
        let mut command = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 60",
            ]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "sleep 60"]);
            c
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(target_os = "linux")]
        die_with_parent(&mut command);
        let child = command
            .spawn()
            .map_err(|e| Error::plain(format!("spawn sleeper: {e}")))?;
        let pgid = child.id();
        #[cfg(windows)]
        let job = Some(job_for(&child)?);
        Ok(Process {
            child: Some(child),
            pgid,
            profile: Some(profile),
            #[cfg(windows)]
            job,
        })
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill_tree();
        let child = self.child.take();
        let profile = self.profile.take();
        if child.is_none() && profile.is_none() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Some(mut c) = child {
                    let _ = tokio::time::timeout(Duration::from_secs(2), c.wait()).await;
                }
                if let Some(p) = profile {
                    remove_profile_async(p).await;
                }
            });
        } else {
            if let Some(mut c) = child {
                let _ = c.try_wait();
            }
            if let Some(p) = profile {
                let _ = std::fs::remove_dir_all(&p);
            }
        }
    }
}

async fn remove_profile_async(profile: PathBuf) {
    // Chromium's helper processes may hold files of the profile for a moment after it exits.
    // Run every removal attempt on the blocking pool and yield asynchronously between retries so
    // Tokio worker threads are never blocked.
    for attempt in 0..20 {
        let target = profile.clone();
        let removed = tokio::task::spawn_blocking(move || {
            std::fs::remove_dir_all(&target).is_ok() || !target.exists()
        })
        .await
        .unwrap_or(false);
        if removed {
            return;
        }
        if attempt < 19 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_normalization() {
        let p = ProxySettings {
            server: "127.0.0.1:8080".into(),
            ..Default::default()
        };
        assert_eq!(p.normalized().unwrap().server, "http://127.0.0.1:8080");
        let p = ProxySettings {
            server: "socks5://H.example:1080".into(),
            username: Some("u".into()),
            ..Default::default()
        };
        assert_eq!(
            p.normalized().unwrap_err().message,
            "Browser does not support socks5 proxy authentication"
        );
        let p = ProxySettings {
            server: "http://h:80".into(),
            bypass: Some(" a , .b ".into()),
            ..Default::default()
        };
        let n = p.normalized().unwrap();
        assert_eq!(
            (n.server.as_str(), n.bypass.as_deref()),
            ("http://h", Some("a,.b"))
        );
        assert!(should_proxy_loopback(Some("a,.b")));
        assert!(!should_proxy_loopback(Some("<-loopback>")));
    }

    #[test]
    fn sweep_keeps_live_and_own_profiles() {
        let root = std::env::temp_dir().join(format!("cdp-sweep-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let own = std::process::id();
        let names = [
            format!("{PROFILE_PREFIX}{own}-0-1"),
            format!("{PROFILE_PREFIX}1001-0-1"),
            format!("{PROFILE_PREFIX}1002-3-ff"),
            format!("{PROFILE_PREFIX}1003-0-1"),
            format!("{PROFILE_PREFIX}x-0-1"),
            "other-1001".to_string(),
        ];
        for name in &names {
            std::fs::create_dir_all(root.join(name).join("Default")).unwrap();
        }
        // 1001 is gone, 1002 runs, 1003 cannot be told.
        let alive = |pid: u32| match pid {
            1001 => Some(false),
            1002 => Some(true),
            _ => None,
        };
        assert_eq!(sweep_profiles_in(&root, alive), 1);
        let left: Vec<bool> = names.iter().map(|n| root.join(n).exists()).collect();
        assert_eq!(left, [true, false, true, true, true, true]);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(process_alive(own), Some(true));
    }

    #[test]
    fn launch_proxy_args() {
        let launch = LaunchArgs {
            args: vec![
                "--disable-blink-features=AutomationControlled".into(),
                "--x".into(),
            ],
            proxy: Some(ProxySettings {
                server: "http://127.0.0.1:3128".into(),
                bypass: Some("<-loopback>".into()),
                ..Default::default()
            }),
            webdriver_fix: true,
        };
        let args = default_args(&launch).unwrap();
        let tail: Vec<&str> = args
            .iter()
            .rev()
            .take(5)
            .rev()
            .map(String::as_str)
            .collect();
        assert_eq!(
            tail,
            [
                "--no-sandbox",
                "--proxy-server=http://127.0.0.1:3128",
                "--proxy-bypass-list=<-loopback>",
                "--disable-blink-features=AutomationControlled",
                "--x"
            ]
        );

        let socks_args = default_args(&LaunchArgs {
            args: Vec::new(),
            proxy: Some(ProxySettings {
                server: "socks5://127.0.0.1:1080".into(),
                bypass: None,
                ..Default::default()
            }),
            webdriver_fix: true,
        })
        .unwrap();
        assert!(
            socks_args
                .iter()
                .any(|a| a == "--host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE 127.0.0.1"),
            "socks5 resolver rule must not embed literal quotes: {socks_args:?}"
        );
    }

    #[test]
    fn default_args_merges_blink_settings_and_deduplicates_switches() {
        let launch = LaunchArgs {
            args: vec![
                "--no-sandbox".into(),
                "--disable-dev-shm-usage".into(),
                "--disable-gpu".into(),
                "--disable-gpu".into(),
                "--blink-settings=imagesEnabled=false,primaryHoverType=1".into(),
                "--blink-settings=imagesEnabled=false".into(),
            ],
            proxy: None,
            webdriver_fix: true,
        };
        let args = default_args(&launch).unwrap();
        // Exactly one `--disable-search-engine-choice-screen`, `--no-sandbox`,
        // `--disable-dev-shm-usage`, `--disable-gpu`, and `--blink-settings=`.
        for flag in [
            "--disable-search-engine-choice-screen",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--disable-gpu",
        ] {
            assert_eq!(
                args.iter().filter(|a| a.as_str() == flag).count(),
                1,
                "flag {flag} duplicated in {args:?}"
            );
        }
        let blink: Vec<&str> = args
            .iter()
            .filter(|a| a.starts_with(BLINK_SETTINGS_PREFIX))
            .map(String::as_str)
            .collect();
        assert_eq!(
            blink,
            [
                "--blink-settings=primaryHoverType=1,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4,imagesEnabled=false"
            ]
        );
    }

    #[test]
    fn default_args_strips_swiftshader_only_when_software_rasterizer_disabled() {
        let baseline = default_args(&LaunchArgs::default()).unwrap();
        assert!(baseline.iter().any(|a| a == "--enable-unsafe-swiftshader"));
        assert!(
            !baseline
                .iter()
                .any(|a| a == "--disable-software-rasterizer")
        );
        assert!(!baseline.iter().any(|a| a == "--disable-gpu-compositing"));

        let disabled = default_args(&LaunchArgs {
            args: vec![
                "--disable-software-rasterizer".into(),
                "--disable-gpu-compositing".into(),
            ],
            proxy: None,
            webdriver_fix: true,
        })
        .unwrap();
        assert!(!disabled.iter().any(|a| a == "--enable-unsafe-swiftshader"));
        assert_eq!(
            disabled
                .iter()
                .filter(|a| a.as_str() == "--disable-software-rasterizer")
                .count(),
            1
        );
        assert_eq!(
            disabled
                .iter()
                .filter(|a| a.as_str() == "--disable-gpu-compositing")
                .count(),
            1
        );

        let compositing_only = default_args(&LaunchArgs {
            args: vec!["--disable-gpu-compositing".into()],
            proxy: None,
            webdriver_fix: true,
        })
        .unwrap();
        assert!(
            compositing_only
                .iter()
                .any(|a| a == "--enable-unsafe-swiftshader")
        );
        assert!(
            !compositing_only
                .iter()
                .any(|a| a == "--disable-software-rasterizer")
        );
        assert_eq!(
            compositing_only
                .iter()
                .filter(|a| a.as_str() == "--disable-gpu-compositing")
                .count(),
            1
        );
    }

    #[test]
    fn proxy_settings_debug_redacts_credentials() {
        let proxy = ProxySettings {
            server: "http://alice:super-secret@proxy.example:8080/path".into(),
            bypass: Some("localhost".into()),
            username: Some("proxy-user".into()),
            password: Some("proxy-pass-999".into()),
        };
        let rendered = format!("{proxy:?}");
        assert!(!rendered.contains("super-secret"), "{rendered}");
        assert!(!rendered.contains("alice"), "{rendered}");
        assert!(!rendered.contains("proxy-user"), "{rendered}");
        assert!(!rendered.contains("proxy-pass-999"), "{rendered}");
        assert!(rendered.contains("proxy.example:8080/path"), "{rendered}");
        assert!(rendered.contains("[redacted]"), "{rendered}");
    }

    #[test]
    fn new_profile_is_exclusive_unpredictable_and_private() {
        let root = std::env::temp_dir().join(format!(
            "cdp-new-profile-test-{}-{}",
            std::process::id(),
            random_hex_128()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let a = new_profile_in(&root).unwrap();
        let b = new_profile_in(&root).unwrap();
        assert_ne!(a, b);
        assert!(a.is_dir());
        assert!(b.is_dir());
        let expected_prefix = format!("{PROFILE_PREFIX}{}-", std::process::id());
        assert!(
            a.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&expected_prefix))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&a).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sweep_profiles_ignores_symlinks_and_junctions() {
        let root = std::env::temp_dir().join(format!(
            "cdp-sweep-symlink-test-{}-{}",
            std::process::id(),
            random_hex_128()
        ));
        let outside = root.join("outside");
        let scan = root.join("scan");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&scan).unwrap();
        std::fs::write(outside.join("keep.txt"), "precious").unwrap();

        let link = scan.join(format!("{PROFILE_PREFIX}1001-deadbeef"));
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &link.to_string_lossy(),
                    &outside.to_string_lossy(),
                ])
                .status()
                .unwrap();
            assert!(status.success());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &link).unwrap();
        }

        let removed = sweep_profiles_in(&scan, |pid| Some(pid != 1001));
        assert_eq!(removed, 0);
        assert!(outside.join("keep.txt").is_file());
        #[cfg(windows)]
        let _ = std::fs::remove_dir(&link);
        #[cfg(unix)]
        let _ = std::fs::remove_file(&link);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolve_headless_shell_honors_env_and_discovers_highest_revision() {
        let root = std::env::temp_dir().join(format!(
            "cdp-resolve-shell-test-{}-{}",
            std::process::id(),
            random_hex_128()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let (subdir, binary) = headless_shell_subpath();

        // 1. Explicit env override takes precedence without silently falling back.
        let explicit = resolve_headless_shell(|k| match k {
            "POWER_BROWSER_EXECUTABLE" => Some(" /custom/chrome-headless-shell ".into()),
            "PLAYWRIGHT_BROWSERS_PATH" => Some(root.to_string_lossy().into_owned()),
            _ => None,
        });
        assert_eq!(explicit, PathBuf::from("/custom/chrome-headless-shell"));

        let explicit_dtek = resolve_headless_shell(|k| match k {
            "DTEK_CHROME_HEADLESS_SHELL_EXECUTABLE" => Some("/opt/chrome/headless".into()),
            _ => None,
        });
        assert_eq!(explicit_dtek, PathBuf::from("/opt/chrome/headless"));

        // 2. Discovers highest installed chromium_headless_shell-* revision when pinned is absent.
        let rev_low = root
            .join("chromium_headless_shell-1190")
            .join(subdir)
            .join(binary);
        let rev_high = root
            .join("chromium_headless_shell-1310")
            .join(subdir)
            .join(binary);
        std::fs::create_dir_all(rev_low.parent().unwrap()).unwrap();
        std::fs::create_dir_all(rev_high.parent().unwrap()).unwrap();
        std::fs::write(&rev_low, b"low").unwrap();
        std::fs::write(&rev_high, b"high").unwrap();
        let discovered = resolve_headless_shell(|k| match k {
            "PLAYWRIGHT_BROWSERS_PATH" => Some(root.to_string_lossy().into_owned()),
            _ => None,
        });
        assert_eq!(discovered, rev_high);

        // 3. Pinned revision wins when present.
        let pinned = headless_shell(&root);
        std::fs::create_dir_all(pinned.parent().unwrap()).unwrap();
        std::fs::write(&pinned, b"pinned").unwrap();
        let picked_pinned = resolve_headless_shell(|k| match k {
            "PLAYWRIGHT_BROWSERS_PATH" => Some(root.to_string_lossy().into_owned()),
            _ => None,
        });
        assert_eq!(picked_pinned, pinned);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn process_drop_does_not_block_tokio_worker() {
        let profile = new_profile().unwrap();
        let mut child = if cfg!(windows) {
            Command::new("cmd")
                .args(["/C", "exit", "0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        } else {
            Command::new("sh")
                .args(["-c", "exit 0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        };
        let pgid = child.id();
        let _ = child.wait().await;
        let process = Process {
            child: Some(child),
            pgid,
            profile: Some(profile.clone()),
            #[cfg(windows)]
            job: None,
        };
        let started = Instant::now();
        drop(process);
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "Process::drop must not block Tokio worker threads"
        );
        // Background cleanup removes the profile shortly afterwards.
        for _ in 0..40 {
            if !profile.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!profile.exists());
    }
}
