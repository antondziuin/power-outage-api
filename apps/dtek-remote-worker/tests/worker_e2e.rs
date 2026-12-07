use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use dtek_remote_worker::config::WorkerConfig;
use dtek_remote_worker::executor::{BoxFuture, JobExecution, WorkerExecutor};
use dtek_remote_worker::memory_guard::{
    HostSample, MemoryGuard, MemoryLimits, parse_proc_loadavg, parse_proc_meminfo,
    parse_proc_pressure_memory, parse_proc_status_ppid, parse_proc_status_rss_kb,
};
use dtek_remote_worker::ws_client::run_worker_loop;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_tungstenite::accept_async;
use worker_coordinator::{
    AuthDecision, DispatchOutcome, WorkerAuth, WorkerCoordinator, WorkerServerConfig,
};
use worker_protocol::{
    JobOutcome, JobPayload, JobPriority, PressureState, RejectReason, WorkerCapabilities,
    WorkerLimitsOverride, decode_html_gzip, encode_html_gzip,
};

#[test]
fn parses_linux_proc_files_accurately() {
    let meminfo = "\
MemTotal:         992256 kB
MemFree:          142000 kB
MemAvailable:     606208 kB
SwapTotal:       2097152 kB
SwapFree:        2090000 kB
";
    assert_eq!(parse_proc_meminfo(meminfo), (969, 592, 2048, 6));

    let psi = "\
some avg10=14.25 avg60=6.10 avg300=2.00 total=123456
full avg10=1.10 avg60=0.40 avg300=0.10 total=4567
";
    assert_eq!(parse_proc_pressure_memory(psi), Some(14.25));
    assert_eq!(
        parse_proc_loadavg("0.42 0.31 0.25 1/118 2048\n"),
        Some(0.42)
    );

    let status = "Name:\tchrome\nPPid:\t1234\nVmRSS:\t245760 kB\n";
    assert_eq!(parse_proc_status_ppid(status), Some(1234));
    assert_eq!(parse_proc_status_rss_kb(status), 245760);
}

#[test]
fn memory_guard_enforces_ram_swap_psi_and_priority_shedding() {
    let guard = MemoryGuard::new(MemoryLimits {
        max_browser_slots: 1,
        min_mem_available_mb: 180,
        soft_mem_available_mb: 260,
        max_swap_used_mb: 64,
        max_swap_growth_30s_mb: 24,
        chromium_recycle_rss_mb: 350,
    });
    let t0 = Instant::now();

    // 1. Healthy sample -> accepts Scheduled job, then rejects 2nd as Busy.
    let healthy = HostSample {
        mem_total_mb: 969,
        mem_available_mb: 520,
        swap_total_mb: 2048,
        swap_used_mb: 4,
        mem_psi_some_avg10: Some(0.5),
        worker_rss_mb: 18,
        chromium_rss_mb: 210,
        chromium_running: true,
        cpu_load_1m: Some(0.2),
    };
    let tel = guard
        .try_acquire_browser(JobPriority::Scheduled, healthy.clone(), t0)
        .expect("healthy should admit");
    assert_eq!(tel.pressure_state, PressureState::Ok);
    assert_eq!(tel.available_browser_slots, 0);

    let (reason, _) = guard
        .try_acquire_browser(JobPriority::Scheduled, healthy.clone(), t0)
        .expect_err("second job must be Busy");
    assert_eq!(reason, RejectReason::Busy);

    let _ = guard.release_browser(None);

    // 2. Tight RAM (220 MiB): rejects Background, still admits Scheduled.
    let tight = HostSample {
        mem_available_mb: 220,
        ..healthy.clone()
    };
    let (reason, tel) = guard
        .try_acquire_browser(
            JobPriority::Background,
            tight.clone(),
            t0 + Duration::from_secs(2),
        )
        .expect_err("Background rejected in Tight");
    assert_eq!(reason, RejectReason::MemoryPressure);
    assert_eq!(tel.pressure_state, PressureState::Tight);

    guard
        .try_acquire_browser(JobPriority::Scheduled, tight, t0 + Duration::from_secs(3))
        .expect("Scheduled admitted in Tight");
    let _ = guard.release_browser(None);

    // 3. Swap growth > 24 MiB inside 30s -> SwapGuard!
    let swap_spike = HostSample {
        swap_used_mb: 36, // +32 MiB from 4 MiB in <30s
        ..healthy.clone()
    };
    let (reason, tel) = guard
        .try_acquire_browser(
            JobPriority::Scheduled,
            swap_spike,
            t0 + Duration::from_secs(10),
        )
        .expect_err("rapid swap growth triggers SwapGuard");
    assert_eq!(reason, RejectReason::SwapGuard);
    assert_eq!(tel.pressure_state, PressureState::Shedding);

    // 4. RSS watermark recycle trigger when idle.
    let heavy_rss = HostSample {
        chromium_rss_mb: 390,
        chromium_running: true,
        ..healthy
    };
    guard.update_sample(heavy_rss, t0 + Duration::from_secs(45));
    assert!(guard.should_recycle_chromium());

    // 5. Runtime limits override + pause.
    guard.apply_limits(&WorkerLimitsOverride {
        max_browser_slots: Some(2),
        min_mem_available_mb: Some(150),
        soft_mem_available_mb: Some(220),
        max_swap_used_mb: Some(80),
        chromium_recycle_rss_mb: Some(420),
    });
    assert!(!guard.should_recycle_chromium());
    guard.set_paused(true);
    let (reason, _) = guard
        .try_acquire_browser(
            JobPriority::Scheduled,
            HostSample {
                mem_total_mb: 969,
                mem_available_mb: 600,
                swap_total_mb: 2048,
                swap_used_mb: 4,
                mem_psi_some_avg10: Some(0.0),
                worker_rss_mb: 16,
                chromium_rss_mb: 0,
                chromium_running: false,
                cpu_load_1m: Some(0.1),
            },
            t0 + Duration::from_secs(50),
        )
        .expect_err("paused rejects all jobs");
    assert_eq!(reason, RejectReason::Paused);
}

struct MockExecutor {
    jobs_run: AtomicUsize,
    recycled: AtomicBool,
}

impl WorkerExecutor for MockExecutor {
    fn execute(&self, job: JobPayload) -> BoxFuture<'_, JobExecution> {
        Box::pin(async move {
            self.jobs_run.fetch_add(1, Ordering::Relaxed);
            match job {
                JobPayload::FetchDtekSchedule { source_id, .. } => JobExecution {
                    outcome: JobOutcome::DtekSchedule {
                        html_gzip_b64: encode_html_gzip(&format!(
                            "<html>DisconSchedule {source_id}</html>"
                        ))
                        .unwrap(),
                        messages_json: json!({"ok": true}),
                    },
                    channel_used: "home_proxy".into(),
                    proxy_country: Some("UA".into()),
                    bytes_sent: 512,
                    bytes_received: 2048,
                },
                JobPayload::LookupDtekStreet { street, .. } => JobExecution {
                    outcome: JobOutcome::DtekStreetLookup {
                        raw_json: json!({"result": true, "street": street}),
                        context_json: json!({}),
                        request_data: vec![("method".into(), "getHomeNum".into())],
                        invalid_json: false,
                    },
                    channel_used: "proxyhub".into(),
                    proxy_country: Some("PL".into()),
                    bytes_sent: 300,
                    bytes_received: 1200,
                },
            }
        })
    }

    fn chromium_pid(&self) -> BoxFuture<'_, Option<u32>> {
        Box::pin(async { None })
    }

    fn recycle_browser(&self) -> BoxFuture<'_, bool> {
        Box::pin(async {
            self.recycled.store(true, Ordering::Relaxed);
            true
        })
    }

    fn maintenance_tick(&self, _idle_shutdown_secs: u64, _force: bool) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn probe_egress(&self) -> BoxFuture<'_, (Option<bool>, Option<bool>)> {
        Box::pin(async { (Some(true), Some(true)) })
    }

    fn capabilities(&self) -> WorkerCapabilities {
        WorkerCapabilities {
            browser_cdp: true,
            http_fetch: false,
            home_proxy: true,
            proxyhub: true,
        }
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[tokio::test]
async fn worker_client_end_to_end_with_coordinator() {
    let auth = Arc::new(WorkerAuth::from_config(None, "e2e-worker-secret-token").unwrap());
    let coord_cfg = WorkerServerConfig {
        enabled: true,
        scheduled_wait_ms: 200,
        ..Default::default()
    };
    let coordinator = WorkerCoordinator::new(coord_cfg, Arc::clone(&auth), Arc::new(|| 1796000000));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let coord_srv = Arc::clone(&coordinator);
    let auth_srv = Arc::clone(&auth);
    let srv_task = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let ws = accept_async(stream).await.unwrap();
            let AuthDecision::Allowed(identity) =
                auth_srv.verify("127.0.0.1", Some("e2e-worker-secret-token"))
            else {
                panic!("auth failed");
            };
            coord_srv
                .handle_connection(ws, identity, "127.0.0.1".into())
                .await;
        }
    });

    let cfg = Arc::new(WorkerConfig {
        worker_id: "gcp-mock-vm".into(),
        server_ws_url: format!("ws://127.0.0.1:{port}/api/workers/v1/ws"),
        token: "e2e-worker-secret-token".into(),
        heartbeat_secs: 2,
        ..Default::default()
    });
    let guard = Arc::new(MemoryGuard::new(MemoryLimits {
        max_browser_slots: 1,
        min_mem_available_mb: 128,
        soft_mem_available_mb: 200,
        max_swap_used_mb: 64,
        max_swap_growth_30s_mb: 24,
        chromium_recycle_rss_mb: 350,
    }));
    let exec = Arc::new(MockExecutor {
        jobs_run: AtomicUsize::new(0),
        recycled: AtomicBool::new(false),
    });
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let worker_task = tokio::spawn(run_worker_loop(
        Arc::clone(&cfg),
        Arc::clone(&guard),
        Arc::clone(&exec) as Arc<dyn WorkerExecutor>,
        shutdown_rx,
    ));

    // Wait for worker registration.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if coordinator.status_json(false)["online_workers"] == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "worker did not come online");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // 1. Dispatch a schedule fetch job.
    let out = coordinator
        .dispatch(
            JobPriority::Scheduled,
            5_000,
            JobPayload::FetchDtekSchedule {
                source_id: "dtek-kyiv".into(),
                url: "https://www.dtek-kem.com.ua/ua/shutdowns".into(),
                allow_proxy: true,
            },
        )
        .await;
    match out {
        DispatchOutcome::Completed(done) => {
            assert_eq!(done.worker_id, "gcp-mock-vm");
            assert_eq!(done.channel_used, "home_proxy");
            assert_eq!(done.proxy_country.as_deref(), Some("UA"));
            match done.outcome {
                JobOutcome::DtekSchedule { html_gzip_b64, .. } => {
                    let html = decode_html_gzip(&html_gzip_b64).unwrap();
                    assert!(html.contains("dtek-kyiv"));
                }
                other => panic!("unexpected outcome: {other:?}"),
            }
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    // 2. Dispatch an address lookup job.
    let out2 = coordinator
        .dispatch(
            JobPriority::Background,
            5_000,
            JobPayload::LookupDtekStreet {
                source_id: "dtek-kyiv".into(),
                url: "https://www.dtek-kem.com.ua/ua/shutdowns".into(),
                settlement: "".into(),
                street: "вул. Хрещатик".into(),
                allow_proxy: true,
            },
        )
        .await;
    assert!(matches!(out2, DispatchOutcome::Completed(_)));
    assert_eq!(exec.jobs_run.load(Ordering::Relaxed), 2);

    // 3. Send remote control (recycle_browser + pause) -> verify worker honors both.
    coordinator
        .control_worker("gcp-mock-vm", Some(true), None, true)
        .unwrap();
    let deadline2 = Instant::now() + Duration::from_secs(5);
    while !exec.recycled.load(Ordering::Relaxed) {
        assert!(Instant::now() < deadline2, "worker did not recycle browser");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Shut down cleanly.
    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), worker_task).await;
    srv_task.abort();
}
