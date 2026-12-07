//! Tests of the shared FCM code that need no fixture of the original: the TLS dial (against a
//! local server with its own root, no network), `gmtime` text, and varints of any size. The
//! behaviour against the original is proved in rust/kd-google-rs (rust-anything cases and
//! tests/api.rs fixtures).

use std::sync::Arc;
use std::time::Duration;

use google_fcm::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The TLS dial `listen` uses, against a local server with its own root (no network).
#[tokio::test]
async fn connect_speaks_tls_with_sni() {
    use tokio_rustls::rustls::{self, RootCertStore, ServerConfig, pki_types::PrivateKeyDer};
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("cert");
    let key = PrivateKeyDer::try_from(cert.key_pair.serialize_der()).expect("key");
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key)
        .expect("server config");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut tls = acceptor.accept(tcp).await.expect("handshake");
        let sni = tls.get_ref().1.server_name().map(str::to_string);
        let mut first = [0u8; 1];
        tls.read_exact(&mut first).await.expect("version");
        tls.write_all(&[&[MCS_VERSION][..], &encode_frame(TAG_CLOSE, b"bye")].concat())
            .await
            .expect("write");
        tls.shutdown().await.expect("close");
        (sni, first[0])
    });
    let mut roots = RootCertStore::empty();
    roots.add(cert.cert.der().clone()).expect("root");
    let stream = connect("localhost", port, tls_config(roots).expect("config"))
        .await
        .expect("connect");
    let mut state = GoogleState {
        android_id: Some(1),
        security_token: Some(2),
        ..GoogleState::default()
    };
    let result = listen_on(
        stream,
        &mut state,
        |m: &DataMessage| Ok(m.clone()),
        async |_: DataMessage| Ok::<(), String>(()),
        || false,
        Duration::from_secs(5),
    )
    .await;
    assert!(
        matches!(result, Err(ListenError::Google(m)) if m == "MCS: сервер закрив сесію: b'bye'")
    );
    assert_eq!(
        server.await.expect("server"),
        (Some("localhost".to_string()), MCS_VERSION)
    );
}

#[test]
fn utc_timestamp_is_gmtime() {
    assert_eq!(utc_timestamp(0.0), "1970-01-01T00:00:00Z");
    assert_eq!(utc_timestamp(1_700_000_000.9), "2023-11-14T22:13:20Z");
    assert_eq!(utc_timestamp(-0.5), "1969-12-31T23:59:59Z");
    assert_eq!(utc_timestamp(951_782_400.0), "2000-02-29T00:00:00Z");
    assert_eq!(utc_timestamp(4_102_444_799.0), "2099-12-31T23:59:59Z");
}

#[test]
fn varint_of_u64_and_big_ints_agree() {
    for n in [0u64, 1, 127, 128, 300, u64::MAX] {
        assert_eq!(varint(n), varint(BigUint::from(n)));
    }
    assert_eq!(
        varint(BigUint::from(1u8) << 64u32),
        [0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02]
    );
}

#[test]
fn negative_varint_is_refused() {
    use num_bigint::BigInt;
    assert_eq!(varint_int(&BigInt::from(300)), Ok(vec![0xAC, 0x02]));
    assert_eq!(varint_int(&BigInt::from(0)), Ok(vec![0]));
    for n in [
        BigInt::from(-1),
        BigInt::from(-300),
        -(BigInt::from(1u8) << 80u32),
    ] {
        let err = varint_int(&n).unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.to_string(), "varint: від'ємне число не кодується");
        assert_eq!(err.to_string(), NEGATIVE_VARINT);
    }
}
