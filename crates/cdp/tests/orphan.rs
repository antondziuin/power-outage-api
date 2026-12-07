//! The browser ends with the process that launched it, also when that process ends without
//! running destructors (a kill, `panic=abort`, an OOM kill, an IIS recycle), and its profile is
//! swept afterwards: no chrome-headless-shell, no open DevTools port and no profile outlive the
//! service.
//!
//! `browser_dies_with_its_owner` starts this test binary again as a child that runs only
//! `owner_child` (selected by `DTEK_CDP_ORPHAN_CHILD`): it launches the browser, opens a page so
//! that helper processes exist, prints the browser's id and profile, and waits. The parent kills
//! the child (`TerminateProcess` on Windows, `SIGKILL` on Unix: no destructor runs), then checks
//! that the browser and its helpers end and that `sweep_stale_profiles` removes the profile.
//! Leftovers are stopped and removed by the test before it fails.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cdp::{Browser, ContextOptions, LaunchArgs, LaunchOptions, WaitUntil};

const CHILD: &str = "DTEK_CDP_ORPHAN_CHILD";

fn local_shell() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("DTEK_TEST_HEADLESS_SHELL") {
        return Some(PathBuf::from(path));
    }
    let base = cdp::browsers_path(|k| std::env::var(k).ok());
    let mut found: Vec<(u64, PathBuf)> = std::fs::read_dir(&base)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let rev = name
                .strip_prefix("chromium_headless_shell-")?
                .parse()
                .ok()?;
            Some((rev, e.path()))
        })
        .collect();
    found.sort();
    let (_, dir) = found.pop()?;
    let pinned = cdp::headless_shell(base.as_path());
    let path = dir
        .join(pinned.parent()?.file_name()?)
        .join(pinned.file_name()?);
    path.is_file().then_some(path)
}

/// The ids of the processes whose parent is `pid`.
fn children_of(pid: u32) -> Vec<u32> {
    let output = if cfg!(windows) {
        Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!(
                    "Get-CimInstance Win32_Process -Filter 'ParentProcessId={pid}' | ForEach-Object {{ $_.ProcessId }}"
                ),
            ])
            .stdin(Stdio::null())
            .output()
    } else {
        Command::new("ps")
            .args(["-o", "pid=", "--ppid", &pid.to_string()])
            .stdin(Stdio::null())
            .output()
    };
    let output = output.expect("list child processes");
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .filter_map(|t| t.parse().ok())
        .collect()
}

fn kill(pid: u32) {
    let _ = if cfg!(windows) {
        Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    } else {
        Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    };
}

fn remove_with_retries(profile: &Path) {
    for _ in 0..100 {
        if std::fs::remove_dir_all(profile).is_ok() || !profile.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_child() {
    if std::env::var_os(CHILD).is_none() {
        // Only as the child of `browser_dies_with_its_owner`.
        return;
    }
    let executable = local_shell().expect("a chromium-headless-shell");
    let browser = Browser::launch(LaunchOptions {
        executable,
        launch: LaunchArgs {
            args: vec!["--no-sandbox".into(), "--disable-gpu".into()],
            ..LaunchArgs::default()
        },
        utility_world: "util".into(),
        message_log: None,
        start_timeout: Duration::from_secs(60),
    })
    .await
    .expect("launch");
    let context = browser
        .new_context(ContextOptions::default())
        .await
        .expect("context");
    let page = context.new_page().await.expect("page");
    page.goto(
        "data:text/html,<p>owner child</p>",
        WaitUntil::Load,
        30_000.0,
    )
    .await
    .expect("goto");
    let (pid, profile) = browser.process_info().await.expect("process");
    println!(
        "OWNER-CHILD {} {}",
        pid.expect("pid"),
        profile.to_string_lossy()
    );
    tokio::time::sleep(Duration::from_secs(600)).await;
}

#[test]
fn browser_dies_with_its_owner() {
    let Some(shell) = local_shell() else {
        eprintln!("SKIPPED: no chromium-headless-shell found (set DTEK_TEST_HEADLESS_SHELL)");
        return;
    };
    let mut owner = Command::new(std::env::current_exe().expect("test binary"))
        .args(["owner_child", "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env("DTEK_TEST_HEADLESS_SHELL", &shell)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the owner");
    let stdout = owner.stdout.take().expect("stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            // libtest prints `test owner_child ... ` without a line end before it.
            if let Some((_, rest)) = line.split_once("OWNER-CHILD ") {
                let _ = tx.send(rest.to_string());
                return;
            }
        }
    });
    let Ok(line) = rx.recv_timeout(Duration::from_secs(90)) else {
        let _ = owner.kill();
        let _ = owner.wait();
        panic!("the owner did not launch the browser");
    };
    let (pid, profile) = line.split_once(' ').expect("pid and profile");
    let pid: u32 = pid.parse().expect("pid");
    let profile = PathBuf::from(profile);
    let helpers = children_of(pid);

    // No destructor runs in the owner: TerminateProcess / SIGKILL.
    owner.kill().expect("kill the owner");
    let _ = owner.wait();

    let all: Vec<u32> = std::iter::once(pid)
        .chain(helpers.iter().copied())
        .collect();
    let started = Instant::now();
    let mut left: Vec<u32> = all.clone();
    while started.elapsed() < Duration::from_secs(20) {
        left.retain(|p| cdp::process_alive(*p) != Some(false));
        if left.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // The sweep may meet files the dying processes still hold for a moment.
    let started = Instant::now();
    while profile.exists() && started.elapsed() < Duration::from_secs(20) {
        cdp::sweep_stale_profiles();
        if profile.exists() {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let swept = !profile.exists();
    for p in &left {
        kill(*p);
    }
    if !swept {
        std::thread::sleep(Duration::from_secs(1));
        remove_with_retries(&profile);
    }
    assert!(
        !helpers.is_empty(),
        "the browser {pid} had no helper process to check"
    );
    assert!(
        left.is_empty(),
        "still running after the owner was killed (stopped by the test now): {left:?} of browser {pid} and helpers {helpers:?}"
    );
    assert!(swept, "sweep_stale_profiles kept {}", profile.display());
}
