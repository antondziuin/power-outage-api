//! The exceptions of `proxy.py` and the httpx/httpcore exceptions its transports raise.

use std::fmt;

/// An exception as the original raises it: its class name, `str(exc)`, and the attributes the
/// proxy classes carry (`rep`, `status_code`, an instance `error_code`).
#[derive(Clone, Debug, PartialEq)]
pub struct ProxyError {
    pub class: String,
    pub message: String,
    pub rep: Option<i64>,
    pub status_code: Option<i64>,
    /// An `error_code` set on the instance; [`ProxyError::error_code`] falls back to the class's.
    pub code: Option<String>,
}

/// `f"{value:02X}"` (a minus sign before the digits of a negative value).
pub fn hex2(value: i64) -> String {
    if value < 0 {
        format!("-{:02X}", value.unsigned_abs())
    } else {
        format!("{value:02X}")
    }
}

/// `f"{value:02x}"`.
pub fn hex2_lower(value: i64) -> String {
    hex2(value).to_lowercase()
}

/// The base class of an exception class the port raises (`None` above `Exception`).
fn parent(class: &str) -> Option<&'static str> {
    Some(match class {
        "ProxyProtocolMismatchError"
        | "ProxyAuthenticationError"
        | "ProxyCellularUnavailableError"
        | "Socks4ProxyError"
        | "Socks5ProxyError" => "ProxyTransportError",
        "ProxyHostUnreachableError" | "ProxyBadGatewayError" => "ProxyCellularUnavailableError",
        "ProxyTransportError" => "ProxyError",
        "ProxyError" | "UnsupportedProtocol" => "TransportError",
        "ConnectTimeout" | "ReadTimeout" | "WriteTimeout" | "PoolTimeout" => "TimeoutException",
        "ConnectError" | "ReadError" | "WriteError" | "CloseError" => "NetworkError",
        "RemoteProtocolError" | "LocalProtocolError" => "ProtocolError",
        "TimeoutException" | "NetworkError" | "ProtocolError" => "TransportError",
        "TransportError" | "DecodingError" | "TooManyRedirects" => "RequestError",
        "RequestError" | "HTTPStatusError" => "HTTPError",
        "UnicodeDecodeError" | "UnicodeEncodeError" => "UnicodeError",
        "UnicodeError" | "JSONDecodeError" => "ValueError",
        _ => return None,
    })
}

impl ProxyError {
    pub fn new(class: &str, message: impl Into<String>) -> Self {
        ProxyError {
            class: class.to_string(),
            message: message.into(),
            rep: None,
            status_code: None,
            code: None,
        }
    }

    /// `ProxyHostUnreachableError(message, rep=rep)`.
    pub fn host_unreachable(message: impl Into<String>, rep: i64) -> Self {
        let mut e = Self::new("ProxyHostUnreachableError", message);
        e.rep = Some(rep);
        if rep != 0x04 {
            e.code = Some(format!("SOCKS5_0x{}_UNREACHABLE", hex2(rep)));
        }
        e
    }

    /// `ProxyBadGatewayError(message, status_code=status_code)`.
    pub fn bad_gateway(message: impl Into<String>, status_code: i64) -> Self {
        let mut e = Self::new("ProxyBadGatewayError", message);
        e.status_code = Some(status_code);
        e
    }

    /// `Socks4ProxyError(message, rep=rep)`.
    pub fn socks4(message: impl Into<String>, rep: Option<i64>) -> Self {
        let mut e = Self::new("Socks4ProxyError", message);
        e.rep = rep;
        e.code = rep.map(|rep| format!("SOCKS4_0x{}", hex2(rep)));
        e
    }

    /// `Socks5ProxyError(message, rep=rep)`.
    pub fn socks5(message: impl Into<String>, rep: Option<i64>) -> Self {
        let mut e = Self::new("Socks5ProxyError", message);
        e.rep = rep;
        e.code = rep.map(|rep| format!("SOCKS5_0x{}", hex2(rep)));
        e
    }

    /// `ProxyProtocolMismatchError(message)`.
    pub fn mismatch(message: impl Into<String>) -> Self {
        Self::new("ProxyProtocolMismatchError", message)
    }

    /// `ProxyAuthenticationError(message)`.
    pub fn auth(message: impl Into<String>) -> Self {
        Self::new("ProxyAuthenticationError", message)
    }

    /// `ValueError(message)`.
    pub fn value(message: impl Into<String>) -> Self {
        Self::new("ValueError", message)
    }

    /// `isinstance(self, <class named base>)`.
    pub fn is_a(&self, base: &str) -> bool {
        let mut class = self.class.as_str();
        loop {
            if class == base {
                return true;
            }
            match parent(class) {
                Some(up) => class = up,
                None => return false,
            }
        }
    }

    /// `getattr(exc, "error_code", None)`.
    pub fn error_code(&self) -> Option<String> {
        if let Some(code) = &self.code {
            return Some(code.clone());
        }
        let code = match self.class.as_str() {
            "ProxyTransportError" => "PROXY_ERROR",
            "ProxyProtocolMismatchError" => "PROXY_PROTOCOL_MISMATCH",
            "ProxyAuthenticationError" => "PROXY_AUTH_FAILED",
            "ProxyCellularUnavailableError" => "CELLULAR_UNAVAILABLE",
            "ProxyHostUnreachableError" => "SOCKS5_0x04_HOST_UNREACHABLE",
            "ProxyBadGatewayError" => "HTTP_502_BAD_GATEWAY",
            "Socks4ProxyError" => "SOCKS4_ERROR",
            "Socks5ProxyError" => "SOCKS5_ERROR",
            _ => return None,
        };
        Some(code.to_string())
    }

    /// `f"{type(exc).__name__}: {exc}"`.
    pub fn to_text(&self) -> String {
        format!("{}: {}", self.class, self.message)
    }

    /// The exception as `record_provider_request(error=exc)` reads it.
    pub fn to_request_error(&self) -> logs_rs::port::api::RequestError {
        logs_rs::port::api::RequestError::Exception {
            name: self.class.clone(),
            message: self.message.clone(),
            error_code: self.error_code(),
        }
    }
}

impl fmt::Display for ProxyError {
    /// `str(exc)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProxyError {}
