//! Where the server listens (ADR-025). This part of the configuration stays after `app lift`.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

/// The interface to listen on; an IP address, `127.0.0.1` when unset.
pub const HOST: &str = "POWER_API_HOST";
/// The port IIS HttpPlatformHandler hands to the process. It wins over `PORT`.
pub const PLATFORM_PORT: &str = "HTTP_PLATFORM_PORT";
/// The port, when `HTTP_PLATFORM_PORT` is not set.
pub const PORT: &str = "PORT";
/// The port, when neither variable is set.
pub const DEFAULT_PORT: u16 = 8080;

/// A variable that is set to something the server cannot use. The process refuses to start
/// rather than fall back to a default the operator did not ask for.
#[derive(Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub variable: &'static str,
    pub problem: String,
}

impl ConfigError {
    pub fn new(variable: &'static str, problem: impl Into<String>) -> Self {
        ConfigError {
            variable,
            problem: problem.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.variable, self.problem)
    }
}

impl std::error::Error for ConfigError {}

/// The value of a variable, trimmed; a variable that is unset, empty or only spaces is `None`.
pub fn setting(env: &impl Fn(&str) -> Option<String>, variable: &str) -> Option<String> {
    let value = env(variable)?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// The address to listen on, read through `env` (the process environment in `main`).
pub fn listen_address(env: &impl Fn(&str) -> Option<String>) -> Result<SocketAddr, ConfigError> {
    let host = match setting(env, HOST) {
        Some(text) => text.parse::<IpAddr>().map_err(|_| {
            ConfigError::new(
                HOST,
                format!("`{text}` is not an IP address (for example 127.0.0.1)"),
            )
        })?,
        None => IpAddr::V4(Ipv4Addr::LOCALHOST),
    };
    let port = match (setting(env, PLATFORM_PORT), setting(env, PORT)) {
        (Some(text), _) => port(PLATFORM_PORT, &text)?,
        (None, Some(text)) => port(PORT, &text)?,
        (None, None) => DEFAULT_PORT,
    };
    Ok(SocketAddr::new(host, port))
}

fn port(variable: &'static str, text: &str) -> Result<u16, ConfigError> {
    match whole_number(text).map(u16::try_from) {
        Some(Ok(port)) if port != 0 => Ok(port),
        _ => Err(ConfigError::new(
            variable,
            format!("`{text}` is not a port (1 to 65535)"),
        )),
    }
}

/// A number written with digits only: no sign, no spaces, no separators.
pub fn whole_number(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        }
    }

    fn listen(pairs: &[(&str, &str)]) -> Result<String, ConfigError> {
        listen_address(&env(pairs)).map(|address| address.to_string())
    }

    #[test]
    fn defaults_to_loopback_port_8080() {
        assert_eq!(listen(&[]).unwrap(), "127.0.0.1:8080");
    }

    #[test]
    fn platform_port_wins_over_port() {
        let both = &[("HTTP_PLATFORM_PORT", "5001"), ("PORT", "5002")];
        assert_eq!(listen(both).unwrap(), "127.0.0.1:5001");
    }

    #[test]
    fn port_is_used_without_a_platform_port() {
        assert_eq!(listen(&[("PORT", "5002")]).unwrap(), "127.0.0.1:5002");
    }

    #[test]
    fn an_empty_variable_counts_as_unset() {
        let empty_platform = &[("HTTP_PLATFORM_PORT", "  "), ("PORT", "5002")];
        assert_eq!(listen(empty_platform).unwrap(), "127.0.0.1:5002");
        let all_empty = &[
            ("HTTP_PLATFORM_PORT", ""),
            ("PORT", ""),
            ("POWER_API_HOST", ""),
        ];
        assert_eq!(listen(all_empty).unwrap(), "127.0.0.1:8080");
    }

    #[test]
    fn surrounding_spaces_are_ignored() {
        let spaced = &[("PORT", " 5002 "), ("POWER_API_HOST", " 0.0.0.0 ")];
        assert_eq!(listen(spaced).unwrap(), "0.0.0.0:5002");
    }

    #[test]
    fn a_bad_platform_port_is_an_error_even_with_a_good_port() {
        for bad in [
            "abc",
            "0",
            "65536",
            "-1",
            "80.0",
            "+80",
            "0x50",
            "8080 8081",
        ] {
            let error = listen(&[("HTTP_PLATFORM_PORT", bad), ("PORT", "5002")]).unwrap_err();
            assert_eq!(error.variable, "HTTP_PLATFORM_PORT", "{bad}");
            assert!(error.problem.contains(bad), "{error}");
        }
    }

    #[test]
    fn a_bad_port_is_an_error() {
        let error = listen(&[("PORT", "http")]).unwrap_err();
        assert_eq!(error.to_string(), "PORT: `http` is not a port (1 to 65535)");
    }

    #[test]
    fn a_bad_port_is_not_read_when_the_platform_port_is_set() {
        let pairs = &[("HTTP_PLATFORM_PORT", "5001"), ("PORT", "nonsense")];
        assert_eq!(listen(pairs).unwrap(), "127.0.0.1:5001");
    }

    #[test]
    fn host_takes_ipv4_and_ipv6_addresses() {
        assert_eq!(
            listen(&[("POWER_API_HOST", "0.0.0.0")]).unwrap(),
            "0.0.0.0:8080"
        );
        assert_eq!(listen(&[("POWER_API_HOST", "::1")]).unwrap(), "[::1]:8080");
    }

    #[test]
    fn a_host_name_is_an_error() {
        for bad in ["localhost", "127.0.0.1:80", "[::1]", "256.0.0.1"] {
            let error = listen(&[("POWER_API_HOST", bad)]).unwrap_err();
            assert_eq!(error.variable, "POWER_API_HOST", "{bad}");
        }
    }
}
