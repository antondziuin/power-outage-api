//! CPython's own rules for host names and addresses, as the original uses them for proxies and
//! download URLs (app/proxy_import.py; later app/proxy.py, app/proxy_pool.py, app/admin.py):
//!
//! * [`ipaddress`]: `ipaddress.ip_address` on text, `str()`/`.compressed`, and the `is_global`,
//!   `is_private`, `is_multicast`, `is_unspecified`, `ipv4_mapped`, `sixtofour`, `teredo`
//!   properties of CPython 3.13 (its IANA special-purpose tables).
//! * [`idna`]: `str.encode("idna")` (RFC 3490 ToASCII with RFC 3491 nameprep, IDNA 2003), not
//!   UTS 46: `ß` becomes `ss`, and CPython's mix of Unicode 3.2 and 15.1 data is kept.
//! * [`urlsplit`]: `urllib.parse.urlsplit` with its `username`, `password`, `hostname` and `port`
//!   properties, and `urlunsplit`.
//! * [`text`]: `str.isspace`, `str.isdecimal`, `str.strip()`: rust/py-text's functions under
//!   older names; new code uses `py_text`.
//!
//! A support crate shared by the unit crates, not a unit of the original. The Unicode tables in
//! `src/tables.rs` are generated from CPython 3.13 by `gen_tables.py`; `tests/` compares the crate
//! with CPython on fixtures that `make_fixtures.py` writes.

#![forbid(unsafe_code)]

pub mod idna;
pub mod ipaddress;
#[rustfmt::skip]
mod tables;
pub mod text;
pub mod urlsplit;

/// Whether `c` lies in one of the sorted, disjoint inclusive `ranges`.
fn in_ranges(ranges: &[(u32, u32)], c: char) -> bool {
    let c = u32::from(c);
    ranges
        .binary_search_by(|&(lo, hi)| {
            if hi < c {
                std::cmp::Ordering::Less
            } else if lo > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}
