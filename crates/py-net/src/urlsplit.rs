//! `urllib.parse.urlsplit(url)` of CPython 3.13 (default scheme `''`, fragments allowed), its
//! `username`/`password`/`hostname`/`port` properties, and `urlunsplit`.

use crate::{ipaddress, tables};

/// The `ValueError` urlsplit or `.port` raise, with CPython's message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UrlError {
    pub message: String,
}

impl UrlError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    fn ipv6() -> Self {
        Self::new("Invalid IPv6 URL")
    }
}

/// `ValueError: <message>`, as Python prints the exception.
impl std::fmt::Display for UrlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ValueError: {}", self.message)
    }
}

impl std::error::Error for UrlError {}

/// `urllib.parse.SplitResult`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitResult {
    pub scheme: String,
    pub netloc: String,
    pub path: String,
    pub query: String,
    pub fragment: String,
}

const SCHEME_CHARS: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+-.";

/// `urlsplit(url)`.
pub fn urlsplit(url: &str) -> Result<SplitResult, UrlError> {
    let url: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = url.as_str();
    let mut scheme = String::new();
    if let Some(i) = rest.find(':')
        && i > 0
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest[..i].chars().all(|c| SCHEME_CHARS.contains(c))
    {
        scheme = rest[..i].to_ascii_lowercase();
        rest = &rest[i + 1..];
    }
    let mut netloc = "";
    if let Some(after) = rest.strip_prefix("//") {
        let delim = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = &after[..delim];
        rest = &after[delim..];
        let (open, close) = (netloc.contains('['), netloc.contains(']'));
        if open != close {
            return Err(UrlError::ipv6());
        }
        if open {
            check_bracketed_netloc(netloc)?;
        }
    }
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    check_netloc(netloc)?;
    Ok(SplitResult {
        scheme,
        netloc: netloc.to_string(),
        path: path.to_string(),
        query: query.to_string(),
        fragment: fragment.to_string(),
    })
}

/// `_check_bracketed_netloc`.
fn check_bracketed_netloc(netloc: &str) -> Result<(), UrlError> {
    let host_and_port = netloc.rsplit_once('@').map_or(netloc, |(_, h)| h);
    let hostname = match host_and_port.split_once('[') {
        Some((before, bracketed)) => {
            if !before.is_empty() {
                return Err(UrlError::ipv6());
            }
            let (hostname, port) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            if !port.is_empty() && !port.starts_with(':') {
                return Err(UrlError::ipv6());
            }
            hostname
        }
        None => host_and_port
            .split_once(':')
            .map_or(host_and_port, |(h, _)| h),
    };
    // _check_bracketed_host
    if let Some(future) = hostname.strip_prefix('v') {
        // \Av[a-fA-F0-9]+\..+\Z: `.` does not match a newline (none is left by urlsplit).
        let hex = future.bytes().take_while(u8::is_ascii_hexdigit).count();
        let ok = hex > 0
            && future[hex..]
                .strip_prefix('.')
                .is_some_and(|tail| !tail.is_empty());
        return if ok {
            Ok(())
        } else {
            Err(UrlError::new("IPvFuture address is invalid"))
        };
    }
    match ipaddress::ip_address(hostname) {
        Ok(ipaddress::IpAddress::V6(_)) => Ok(()),
        Ok(_) => Err(UrlError::new("An IPv4 address cannot be in brackets")),
        Err(_) => Err(UrlError::new(format!(
            "{} does not appear to be an IPv4 or IPv6 address",
            py_text::repr(hostname)
        ))),
    }
}

/// `_checknetloc`: no character may turn into `/?#@:` under NFKC.
fn check_netloc(netloc: &str) -> Result<(), UrlError> {
    if netloc
        .chars()
        .any(|c| tables::NETLOC_NFKC.binary_search(&u32::from(c)).is_ok())
    {
        return Err(UrlError::new(format!(
            "netloc '{netloc}' contains invalid characters under NFKC normalization"
        )));
    }
    Ok(())
}

impl SplitResult {
    fn userinfo(&self) -> Option<&str> {
        self.netloc.rsplit_once('@').map(|(user, _)| user)
    }

    /// `.username`.
    pub fn username(&self) -> Option<&str> {
        self.userinfo()
            .map(|u| u.split_once(':').map_or(u, |(name, _)| name))
    }

    /// `.password`.
    pub fn password(&self) -> Option<&str> {
        self.userinfo()
            .and_then(|u| u.split_once(':').map(|(_, p)| p))
    }

    fn hostinfo(&self) -> (&str, Option<&str>) {
        let hostinfo = self
            .netloc
            .rsplit_once('@')
            .map_or(self.netloc.as_str(), |(_, h)| h);
        let (hostname, port) = match hostinfo.split_once('[') {
            Some((_, bracketed)) => {
                let (hostname, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
                (hostname, after.split_once(':').map_or("", |(_, p)| p))
            }
            None => hostinfo.split_once(':').unwrap_or((hostinfo, "")),
        };
        (hostname, (!port.is_empty()).then_some(port))
    }

    /// `.hostname`: lowercased, except for an IPv6 zone after `%`.
    pub fn hostname(&self) -> Option<String> {
        let (hostname, _) = self.hostinfo();
        if hostname.is_empty() {
            return None;
        }
        Some(match hostname.split_once('%') {
            Some((host, zone)) => format!("{}%{zone}", host.to_lowercase()),
            None => hostname.to_lowercase(),
        })
    }

    /// `.port`: `Err` for a port that is not ASCII digits or is over 65535.
    pub fn port(&self) -> Result<Option<u16>, UrlError> {
        match self.hostinfo().1 {
            None => Ok(None),
            Some(port) if port.bytes().all(|b| b.is_ascii_digit()) => {
                let out_of_range = || UrlError::new("Port out of range 0-65535");
                let digits = port.trim_start_matches('0');
                if digits.len() > 5 {
                    return Err(out_of_range());
                }
                u16::try_from(digits.parse::<u32>().unwrap_or(0))
                    .map(Some)
                    .map_err(|_| out_of_range())
            }
            Some(port) => Err(UrlError::new(format!(
                "Port could not be cast to integer value as {}",
                py_text::repr(port)
            ))),
        }
    }
}

/// `urlunsplit((scheme, netloc, path, query, fragment))` for a non-empty netloc.
pub fn urlunsplit(scheme: &str, netloc: &str, path: &str, query: &str, fragment: &str) -> String {
    let mut url = String::new();
    if !scheme.is_empty() {
        url.push_str(scheme);
        url.push(':');
    }
    if !netloc.is_empty() {
        url.push_str("//");
        url.push_str(netloc);
        if !path.is_empty() && !path.starts_with('/') {
            url.push('/');
        }
    }
    url.push_str(path);
    if !query.is_empty() {
        url.push('?');
        url.push_str(query);
    }
    if !fragment.is_empty() {
        url.push('#');
        url.push_str(fragment);
    }
    url
}
