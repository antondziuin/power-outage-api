//! Optional private phone relay. Only used before any HTTP data was sent.
use proxy_rs::port::api::{Conn, ProxyError};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{Duration, timeout};

fn socket() -> Option<String> {
    let path = std::env::var("POWER_MOBILE_SOCKET").ok()?;
    (path.starts_with('/') && net_guard::mode() == net_guard::Mode::Any).then_some(path)
}

fn allowed(host: &str, port: u16) -> bool {
    port == 443
        && matches!(
            host,
            "www.dtek-kem.com.ua"
                | "www.dtek-krem.com.ua"
                | "www.dtek-dnem.com.ua"
                | "www.dtek-oem.com.ua"
                | "www.dtek-dem.com.ua"
        )
}

pub(crate) fn unavailable(e: &ProxyError) -> bool {
    matches!(
        e.class.as_str(),
        "ConnectError" | "ConnectTimeout" | "ReadTimeout" | "WriteTimeout"
    ) || matches!(
        e.message.as_str(),
        "upstream proxy closed during CONNECT"
            | "upstream CONNECT rejected with HTTP 502"
            | "upstream CONNECT rejected with HTTP 503"
            | "upstream CONNECT rejected with HTTP 504"
    )
}

#[cfg(unix)]
async fn local(path: &str) -> Option<Conn> {
    tokio::net::UnixStream::connect(path)
        .await
        .ok()
        .map(Conn::new)
}
#[cfg(not(unix))]
async fn local(_: &str) -> Option<Conn> {
    None
}

async fn open(conn: Conn, host: &str) -> Option<Conn> {
    let (mut io, _) = conn.into_parts();
    io.write_all(format!("OPEN {host}\n").as_bytes())
        .await
        .ok()?;
    (io.read_u8().await.ok()? == b'+').then(|| Conn::from_parts(io, Vec::new()))
}

pub(crate) async fn fallback(host: &str, port: u16) -> Option<Conn> {
    if !allowed(host, port) {
        return None;
    }
    let path = socket()?;
    let conn = timeout(Duration::from_secs(8), async {
        open(local(&path).await?, host).await
    })
    .await
    .ok()??;
    log::info!("mobile transport connected for {host}");
    Some(conn)
}

/// Already behind the authenticated workers endpoint. An offline relay never
/// delays worker management for longer than the local status deadline.
pub async fn status() -> Option<Value> {
    let path = socket()?;
    let result = timeout(Duration::from_millis(350), async {
        let (mut io, _) = local(&path).await?.into_parts();
        io.write_all(b"STATS\n").await.ok()?;
        let mut bytes = Vec::new();
        io.take(4 * 1024 * 1024)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        serde_json::from_slice::<Value>(&bytes).ok()
    })
    .await
    .ok()
    .flatten();
    Some(result.unwrap_or_else(|| serde_json::json!({"available":false})))
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct DeviceAction {
    id: String,
    action: String,
    #[serde(default)]
    name: String,
}

fn command(body: &[u8]) -> Option<String> {
    let mut req: DeviceAction = serde_json::from_slice(body).ok()?;
    req.name = req.name.trim().to_owned();
    if req.id.len() != 20
        || !req
            .id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        || !matches!(req.action.as_str(), "allow" | "revoke" | "rename")
        || req.name.chars().count() > 40
        || req.name.chars().any(char::is_control)
    {
        return None;
    }
    Some(format!("MANAGE {}\n", serde_json::to_string(&req).ok()?))
}

/// Only callable behind AdminGate. The phone-facing socket cannot issue these commands.
pub async fn manage(body: &[u8]) -> u16 {
    let Some(cmd) = command(body) else {
        return 422;
    };
    let Some(path) = socket() else {
        return 503;
    };
    let ack = timeout(Duration::from_secs(2), async {
        let (mut io, _) = local(&path).await?.into_parts();
        io.write_all(cmd.as_bytes()).await.ok()?;
        io.read_u8().await.ok()
    })
    .await
    .ok()
    .flatten();
    match ack {
        Some(b'+') => 200,
        Some(b'-') => 409,
        _ => 503,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_device_actions_are_serialized() {
        let id = "0123456789abcdef0123";
        for action in ["allow", "revoke", "rename"] {
            let body = serde_json::json!({"id":id,"action":action,"name":"Телефон 1"});
            let encoded = command(body.to_string().as_bytes()).unwrap();
            assert!(encoded.starts_with("MANAGE "));
            assert_eq!(encoded.lines().count(), 1);
        }
        for body in [
            serde_json::json!({"id":id,"action":"other"}),
            serde_json::json!({"id":"not-an-id","action":"allow"}),
            serde_json::json!({"id":id,"action":"allow","name":"aa\nSTATS"}),
            serde_json::json!({"id":id,"action":"allow","name":"a".repeat(41)}),
            serde_json::json!({"id":id,"action":"revoke","unknown":true}),
        ] {
            assert!(command(body.to_string().as_bytes()).is_none());
        }
    }

    #[test]
    fn strict_destinations_and_no_retry_on_denial() {
        assert!(allowed("www.dtek-kem.com.ua", 443));
        assert!(!allowed("www.dtek-kem.com.ua", 80));
        for host in [
            "localhost",
            "www.dtek-kem.com.ua.example",
            "www.dtek-kem.com.ua\nSTATS",
        ] {
            assert!(!allowed(host, 443));
        }
        for code in [401, 403, 407, 429, 502, 503, 504] {
            assert_eq!(
                unavailable(&ProxyError::new(
                    "ProxyError",
                    format!("upstream CONNECT rejected with HTTP {code}")
                )),
                code >= 502
            );
        }
    }

    #[tokio::test]
    async fn pending_tunnel_cannot_relay_until_acknowledged() {
        for ack in *b"+-" {
            let (client, mut peer) = tokio::io::duplex(256);
            let server = async {
                let mut buf = [0; 25];
                peer.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"OPEN www.dtek-kem.com.ua\n");
                peer.write_all(&[ack, 42]).await.unwrap();
            };
            let (result, ()) = tokio::join!(open(Conn::new(client), "www.dtek-kem.com.ua"), server);
            assert_eq!(result.is_some(), ack == b'+');
            if let Some(conn) = result {
                assert_eq!(conn.into_parts().0.read_u8().await.unwrap(), 42);
            }
        }
    }
}
