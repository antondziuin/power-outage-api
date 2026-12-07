//! `ipaddress.ip_address(text)` of CPython 3.13 and the properties the original reads.

use std::fmt;

/// `ipaddress.AddressValueError`: the text is neither an IPv4 nor an IPv6 address (CPython's
/// `ip_address` raises `ValueError`). The reason is not kept: no caller shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressValueError;

/// `ipaddress.IPv4Address`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ipv4(pub u32);

/// `ipaddress.IPv6Address`, with its scope id (`fe80::1%eth0`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Ipv6 {
    pub ip: u128,
    pub scope_id: Option<String>,
}

/// What `ipaddress.ip_address` returns.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum IpAddress {
    V4(Ipv4),
    V6(Ipv6),
}

/// `ipaddress.ip_address(text)`: IPv4 first, then IPv6.
pub fn ip_address(text: &str) -> Result<IpAddress, AddressValueError> {
    Ipv4::parse(text)
        .map(IpAddress::V4)
        .or_else(|_| Ipv6::parse(text).map(IpAddress::V6))
}

// _IPv4Constants / _IPv6Constants of CPython 3.13 as (network, prefix length).
const V4_PRIVATE: &[(u32, u32)] = &[
    (0x0000_0000, 8),
    (0x0a00_0000, 8),
    (0x7f00_0000, 8),
    (0xa9fe_0000, 16),
    (0xac10_0000, 12),
    (0xc000_0000, 24),
    (0xc000_00aa, 31),
    (0xc000_0200, 24),
    (0xc0a8_0000, 16),
    (0xc612_0000, 15),
    (0xc633_6400, 24),
    (0xcb00_7100, 24),
    (0xf000_0000, 4),
    (0xffff_ffff, 32),
];
const V4_PRIVATE_EXCEPTIONS: &[(u32, u32)] = &[(0xc000_0009, 32), (0xc000_000a, 32)];
const V4_SHARED: (u32, u32) = (0x6440_0000, 10);
const V4_MULTICAST: (u32, u32) = (0xe000_0000, 4);

const V6_PRIVATE: &[(u128, u32)] = &[
    (1, 128),
    (0, 128),
    (0xffff_0000_0000, 96),
    (0x0064_ff9b_0001 << 80, 48),
    (0x0100 << 112, 64),
    (0x2001 << 112, 23),
    (0x2001_0db8 << 96, 32),
    (0x2002 << 112, 16),
    (0x3fff << 112, 20),
    (0xfc00 << 112, 7),
    (0xfe80 << 112, 10),
];
const V6_PRIVATE_EXCEPTIONS: &[(u128, u32)] = &[
    ((0x2001_0001 << 96) | 1, 128),
    ((0x2001_0001 << 96) | 2, 128),
    (0x2001_0003 << 96, 32),
    (0x2001_0004_0112 << 80, 48),
    (0x2001_0020 << 96, 28),
    (0x2001_0030 << 96, 28),
];
const V6_MULTICAST: (u128, u32) = (0xff00 << 112, 8);

fn in_v4(ip: u32, (net, prefix): (u32, u32)) -> bool {
    ip.checked_shr(32 - prefix).unwrap_or(0) == net.checked_shr(32 - prefix).unwrap_or(0)
}

fn in_v6(ip: u128, (net, prefix): (u128, u32)) -> bool {
    ip.checked_shr(128 - prefix).unwrap_or(0) == net.checked_shr(128 - prefix).unwrap_or(0)
}

impl Ipv4 {
    /// `IPv4Address(text)`.
    pub fn parse(text: &str) -> Result<Self, AddressValueError> {
        if text.contains('/') || text.is_empty() {
            return Err(AddressValueError);
        }
        let octets: Vec<&str> = text.split('.').collect();
        if octets.len() != 4 {
            return Err(AddressValueError);
        }
        let mut ip = 0u32;
        for octet in octets {
            ip = (ip << 8) | u32::from(parse_octet(octet)?);
        }
        Ok(Self(ip))
    }

    /// `is_private`.
    pub fn is_private(self) -> bool {
        V4_PRIVATE.iter().any(|&net| in_v4(self.0, net))
            && V4_PRIVATE_EXCEPTIONS.iter().all(|&net| !in_v4(self.0, net))
    }

    /// `is_global`: not private and not in 100.64.0.0/10.
    pub fn is_global(self) -> bool {
        !in_v4(self.0, V4_SHARED) && !self.is_private()
    }

    /// `is_multicast`.
    pub fn is_multicast(self) -> bool {
        in_v4(self.0, V4_MULTICAST)
    }

    /// `is_unspecified`.
    pub fn is_unspecified(self) -> bool {
        self.0 == 0
    }
}

/// `_BaseV4._parse_octet`: 1-3 ASCII digits, no leading zero, at most 255.
fn parse_octet(octet: &str) -> Result<u8, AddressValueError> {
    if octet.is_empty() || octet.len() > 3 || !octet.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AddressValueError);
    }
    if octet != "0" && octet.starts_with('0') {
        return Err(AddressValueError);
    }
    octet.parse::<u8>().map_err(|_| AddressValueError)
}

impl fmt::Display for Ipv4 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d] = self.0.to_be_bytes();
        write!(f, "{a}.{b}.{c}.{d}")
    }
}

impl Ipv6 {
    /// `IPv6Address(text)`, scope id included.
    pub fn parse(text: &str) -> Result<Self, AddressValueError> {
        if text.contains('/') {
            return Err(AddressValueError);
        }
        let (address, scope_id) = match text.split_once('%') {
            None => (text, None),
            Some((_, scope)) if scope.is_empty() || scope.contains('%') => {
                return Err(AddressValueError);
            }
            Some((address, scope)) => (address, Some(scope.to_string())),
        };
        Ok(Self {
            ip: ipv6_int_from_string(address)?,
            scope_id,
        })
    }

    /// `ipv4_mapped`: the IPv4 address of an address in ::ffff:0:0/96.
    pub fn ipv4_mapped(&self) -> Option<Ipv4> {
        (self.ip >> 32 == 0xffff).then_some(Ipv4(self.ip as u32))
    }

    /// `sixtofour`: the IPv4 address of a 2002::/16 address.
    pub fn sixtofour(&self) -> Option<Ipv4> {
        (self.ip >> 112 == 0x2002).then_some(Ipv4((self.ip >> 80) as u32))
    }

    /// `teredo`: (server, client) of a 2001::/32 address.
    pub fn teredo(&self) -> Option<(Ipv4, Ipv4)> {
        (self.ip >> 96 == 0x2001_0000)
            .then_some((Ipv4((self.ip >> 64) as u32), Ipv4(!(self.ip as u32))))
    }

    /// `is_private`; an IPv4-mapped address answers for its IPv4 address.
    pub fn is_private(&self) -> bool {
        if let Some(v4) = self.ipv4_mapped() {
            return v4.is_private();
        }
        V6_PRIVATE.iter().any(|&net| in_v6(self.ip, net))
            && V6_PRIVATE_EXCEPTIONS
                .iter()
                .all(|&net| !in_v6(self.ip, net))
    }

    /// `is_global`.
    pub fn is_global(&self) -> bool {
        match self.ipv4_mapped() {
            Some(v4) => v4.is_global(),
            None => !self.is_private(),
        }
    }

    /// `is_multicast`.
    pub fn is_multicast(&self) -> bool {
        match self.ipv4_mapped() {
            Some(v4) => v4.is_multicast(),
            None => in_v6(self.ip, V6_MULTICAST),
        }
    }

    /// `is_unspecified`.
    pub fn is_unspecified(&self) -> bool {
        match self.ipv4_mapped() {
            Some(v4) => v4.is_unspecified(),
            None => self.ip == 0,
        }
    }
}

/// `_BaseV6._ip_int_from_string`, check by check.
fn ipv6_int_from_string(text: &str) -> Result<u128, AddressValueError> {
    const HEXTETS: usize = 8;
    const MAX_PARTS: usize = HEXTETS + 1;
    if text.is_empty() || text.chars().count() > 45 {
        return Err(AddressValueError);
    }
    // str.split(':', maxsplit=9) gives at most 10 parts.
    let mut parts: Vec<String> = text
        .splitn(MAX_PARTS + 1, ':')
        .map(str::to_string)
        .collect();
    if parts.len() < 3 {
        return Err(AddressValueError);
    }
    if let Some(last) = parts.pop_if(|last| last.contains('.')) {
        let v4 = Ipv4::parse(&last)?;
        parts.push(format!("{:x}", v4.0 >> 16));
        parts.push(format!("{:x}", v4.0 & 0xffff));
    }
    if parts.len() > MAX_PARTS {
        return Err(AddressValueError);
    }
    let mut skip_index = None;
    for (i, part) in parts.iter().enumerate().take(parts.len() - 1).skip(1) {
        if part.is_empty() {
            if skip_index.is_some() {
                return Err(AddressValueError);
            }
            skip_index = Some(i);
        }
    }
    let (parts_hi, parts_lo, parts_skipped) = if let Some(skip) = skip_index {
        let mut hi = skip;
        let mut lo = parts.len() - skip - 1;
        if parts[0].is_empty() {
            hi -= 1;
            if hi != 0 {
                return Err(AddressValueError);
            }
        }
        if parts[parts.len() - 1].is_empty() {
            lo -= 1;
            if lo != 0 {
                return Err(AddressValueError);
            }
        }
        if hi + lo >= HEXTETS {
            return Err(AddressValueError);
        }
        (hi, lo, HEXTETS - (hi + lo))
    } else {
        if parts.len() != HEXTETS || parts[0].is_empty() || parts[HEXTETS - 1].is_empty() {
            return Err(AddressValueError);
        }
        (HEXTETS, 0, 0)
    };
    let mut ip: u128 = 0;
    for part in &parts[..parts_hi] {
        ip = (ip << 16) | u128::from(parse_hextet(part)?);
    }
    ip = ip.checked_shl(16 * parts_skipped as u32).unwrap_or(0);
    for part in &parts[parts.len() - parts_lo..] {
        ip = (ip << 16) | u128::from(parse_hextet(part)?);
    }
    Ok(ip)
}

/// `_BaseV6._parse_hextet`: at most 4 ASCII hex digits (`int('', 16)` raises too).
fn parse_hextet(hextet: &str) -> Result<u16, AddressValueError> {
    if hextet.len() > 4 || !hextet.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AddressValueError);
    }
    u16::from_str_radix(hextet, 16).map_err(|_| AddressValueError)
}

/// `_BaseV6._string_from_ip_int` with `_compress_hextets`: the first longest run of at least
/// two zero hextets becomes `::`.
fn ipv6_string(ip: u128) -> String {
    let mut hextets: Vec<String> = (0..8)
        .rev()
        .map(|i| format!("{:x}", (ip >> (16 * i)) as u16))
        .collect();
    let (mut best_start, mut best_len, mut start, mut len) = (0usize, 0usize, None, 0usize);
    for (index, hextet) in hextets.iter().enumerate() {
        if hextet == "0" {
            len += 1;
            let first = *start.get_or_insert(index);
            if len > best_len {
                best_len = len;
                best_start = first;
            }
        } else {
            len = 0;
            start = None;
        }
    }
    if best_len > 1 {
        let end = best_start + best_len;
        if end == hextets.len() {
            hextets.push(String::new());
        }
        hextets.splice(best_start..end, [String::new()]);
        if best_start == 0 {
            hextets.insert(0, String::new());
        }
    }
    hextets.join(":")
}

impl fmt::Display for Ipv6 {
    /// `str(address)` (= `.compressed`): an IPv4-mapped address ends in dotted decimal.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ipv4_mapped() {
            Some(v4) => write!(f, "{}:{v4}", ipv6_string(self.ip >> 32))?,
            None => f.write_str(&ipv6_string(self.ip))?,
        }
        match &self.scope_id {
            Some(scope) => write!(f, "%{scope}"),
            None => Ok(()),
        }
    }
}

impl IpAddress {
    /// `version`: 4 or 6.
    pub fn version(&self) -> u8 {
        match self {
            Self::V4(_) => 4,
            Self::V6(_) => 6,
        }
    }

    /// `is_global`.
    pub fn is_global(&self) -> bool {
        match self {
            Self::V4(v4) => v4.is_global(),
            Self::V6(v6) => v6.is_global(),
        }
    }

    /// `is_multicast`.
    pub fn is_multicast(&self) -> bool {
        match self {
            Self::V4(v4) => v4.is_multicast(),
            Self::V6(v6) => v6.is_multicast(),
        }
    }

    /// `is_unspecified`.
    pub fn is_unspecified(&self) -> bool {
        match self {
            Self::V4(v4) => v4.is_unspecified(),
            Self::V6(v6) => v6.is_unspecified(),
        }
    }
}

impl fmt::Display for IpAddress {
    /// `str(address)`, which is also `.compressed`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V4(v4) => v4.fmt(f),
            Self::V6(v6) => v6.fmt(f),
        }
    }
}
