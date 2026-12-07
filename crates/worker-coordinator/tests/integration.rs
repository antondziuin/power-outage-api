use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::io::duplex;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;
use worker_coordinator::{
    AuthDecision, DispatchOutcome, WorkerAuth, WorkerCoordinator, WorkerServerConfig, sha256_hex,
};
use worker_protocol::{
    JobOutcome, JobPayload, JobPriority, PROTOCOL_VERSION, PressureState, RejectReason,
    ServerToWorker, WorkerCapabilities, WorkerTelemetry, WorkerToServer, encode_html_gzip,
};

fn ok_telemetry(slots: u32) -> WorkerTelemetry {
    WorkerTelemetry {
        mem_total_mb: 969,
        mem_available_mb: 520,
        swap_total_mb: 2048,
        swap_used_mb: 2,
        swap_growth_30s_mb: 0,
        mem_psi_some_avg10: Some(0.0),
        worker_rss_mb: 18,
        chromium_rss_mb: 210,
        chromium_running: true,
        cpu_load_1m: Some(0.2),
        in_flight_browser: 0,
        max_browser_slots: slots,
        available_browser_slots: slots,
        pressure_state: PressureState::Ok,
        home_proxy_ok: Some(true),
        proxyhub_ok: Some(true),
        paused: false,
    }
}

#[test]
fn auth_verifies_constant_time_and_locks_out_brute_force() {
    let auth = WorkerAuth::from_config(None, "dtek_worker_super_secret_token_12345").unwrap();
    assert!(matches!(
        auth.verify("1.2.3.4", Some("dtek_worker_super_secret_token_12345")),
        AuthDecision::Allowed(_)
    ));
    for _ in 0..10 {
        assert_eq!(
            auth.verify("5.6.7.8", Some("wrong")),
            AuthDecision::Unauthorized
        );
    }
    assert!(matches!(
        auth.verify("5.6.7.8", Some("dtek_worker_super_secret_token_12345")),
        AuthDecision::RateLimited { .. }
    ));
    assert_eq!(sha256_hex(b"abc").len(), 64);
}

#[tokio::test]
async fn coordinator_dispatches_handles_pressure_rejection_and_disconnect() {
    let auth = Arc::new(WorkerAuth::from_config(None, "secret-tok-123456").unwrap());
    let cfg = WorkerServerConfig {
        enabled: true,
        scheduled_wait_ms: 200,
        ..Default::default()
    };
    let coord = WorkerCoordinator::new(cfg, Arc::clone(&auth), Arc::new(|| 1796000000));

    let (server_io, client_io) = duplex(128 * 1024);
    let server_ws = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
    let mut client_ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;

    let AuthDecision::Allowed(identity) = auth.verify("127.0.0.1", Some("secret-tok-123456"))
    else {
        panic!("expected allowed");
    };

    let coord_bg = Arc::clone(&coord);
    let conn_task = tokio::spawn(async move {
        coord_bg
            .handle_connection(server_ws, identity, "127.0.0.1".into())
            .await;
    });

    // 1. Worker sends Hello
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
        telemetry: ok_telemetry(1),
    };
    client_ws
        .send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();

    // Expect Welcome
    let welcome_msg = client_ws.next().await.unwrap().unwrap();
    let ServerToWorker::Welcome {
        protocol_version, ..
    } = serde_json::from_str(&welcome_msg.into_text().unwrap()).unwrap()
    else {
        panic!("expected Welcome");
    };
    assert_eq!(protocol_version, PROTOCOL_VERSION);

    // 2. Dispatch a normal schedule job -> worker completes it
    let coord_job = Arc::clone(&coord);
    let job_handle = tokio::spawn(async move {
        coord_job
            .dispatch(
                JobPriority::Scheduled,
                5_000,
                JobPayload::FetchDtekSchedule {
                    source_id: "dtek-kyiv".into(),
                    url: "https://www.dtek-kem.com.ua/ua/shutdowns".into(),
                    allow_proxy: true,
                },
            )
            .await
    });

    let disp_msg = client_ws.next().await.unwrap().unwrap();
    let ServerToWorker::JobDispatch { job_id, .. } =
        serde_json::from_str(&disp_msg.into_text().unwrap()).unwrap()
    else {
        panic!("expected JobDispatch");
    };
    let result = WorkerToServer::JobResult {
        job_id,
        outcome: JobOutcome::DtekSchedule {
            html_gzip_b64: encode_html_gzip("<html>DisconSchedule</html>").unwrap(),
            messages_json: json!({}),
        },
        channel_used: "home_proxy".into(),
        proxy_country: Some("UA".into()),
        elapsed_ms: 420,
        bytes_sent: 1000,
        bytes_received: 5000,
        telemetry: ok_telemetry(1),
    };
    client_ws
        .send(Message::Text(
            serde_json::to_string(&result).unwrap().into(),
        ))
        .await
        .unwrap();

    let done = job_handle.await.unwrap();
    assert!(matches!(done, DispatchOutcome::Completed(_)));

    // 3. Dispatch job -> worker rejects with SwapGuard -> instant OverflowLocal
    let coord_job2 = Arc::clone(&coord);
    let job_handle2 = tokio::spawn(async move {
        coord_job2
            .dispatch(
                JobPriority::Scheduled,
                5_000,
                JobPayload::FetchDtekSchedule {
                    source_id: "dtek-odesa".into(),
                    url: "https://www.dtek-oem.com.ua/ua/shutdowns".into(),
                    allow_proxy: true,
                },
            )
            .await
    });

    let disp_msg2 = client_ws.next().await.unwrap().unwrap();
    let ServerToWorker::JobDispatch { job_id: jid2, .. } =
        serde_json::from_str(&disp_msg2.into_text().unwrap()).unwrap()
    else {
        panic!("expected JobDispatch 2");
    };
    let mut shed_tel = ok_telemetry(1);
    shed_tel.available_browser_slots = 0;
    shed_tel.swap_used_mb = 90;
    shed_tel.pressure_state = PressureState::Shedding;
    let rej = WorkerToServer::JobRejected {
        job_id: jid2,
        reason: RejectReason::SwapGuard,
        telemetry: shed_tel,
    };
    client_ws
        .send(Message::Text(serde_json::to_string(&rej).unwrap().into()))
        .await
        .unwrap();

    let res2 = job_handle2.await.unwrap();
    assert!(matches!(res2, DispatchOutcome::OverflowLocal(_)));

    // 4. Because worker is now Shedding, next dispatch overflows immediately without sending over WS!
    let res3 = coord
        .dispatch(
            JobPriority::Scheduled,
            5_000,
            JobPayload::FetchDtekSchedule {
                source_id: "dtek-dnipro".into(),
                url: "https://www.dtek-dnem.com.ua/ua/shutdowns".into(),
                allow_proxy: true,
            },
        )
        .await;
    assert!(matches!(res3, DispatchOutcome::OverflowLocal(_)));

    let status = coord.status_json(false);
    assert_eq!(status["online_workers"], 1);
    assert_eq!(status["workers"][0]["status"], "shedding");
    assert_eq!(status["metrics"]["total_completed"], 1);
    assert_eq!(status["metrics"]["total_rejected_pressure"], 1);

    // 5. Close client -> worker transitions to offline
    let _ = client_ws.close(None).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), conn_task).await;
    let status_after = coord.status_json(false);
    assert_eq!(status_after["online_workers"], 0);
}
