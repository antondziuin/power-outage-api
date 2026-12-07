//! The pydantic models of `app/subscription_bootstrap.py` (`BootstrapOwner`, `BootstrapRequest`)
//! with pydantic's validation and errors (support crate pydantic-compat, and subscription-import-rs
//! for the nested `ImportAddress`): the `mode="before"` validator `aggregate_bounds`, strict ints
//! with `gt=0, lt=2**52`, field order, `extra="forbid"`, and the `mode="after"` validators
//! `owner_bounds` and `identities` (which rewrites `bootstrap_id` through `uuid.UUID`).

use super::{MAX_OWNERS, MAX_TOTAL_ADDRESSES, MAX_TOTAL_EXTERNAL_IDS};
use py_value::{PyInt, PyValue};
use pydantic_compat::{Errors, Loc, Map, Text};
use std::collections::HashSet;
use subscription_import_rs::port::api::model::{ImportAddress, address_into};

pub use pydantic_compat::{ErrorDetail, ValidationError};

/// `BootstrapOwner`: one Telegram owner and the bot's addresses of that owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootstrapOwner {
    pub telegram_id: i64,
    pub addresses: Vec<ImportAddress>,
}

/// `BootstrapRequest`: the request body; `bootstrap_id` is the canonical UUID text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootstrapRequest {
    pub bootstrap_id: String,
    pub bot_id: i64,
    pub owners: Vec<BootstrapOwner>,
}

/// `lt=2 ** 52` of the ids.
const ID_LIMIT: i64 = 1 << 52;
/// `BootstrapOwner.addresses`: `Field(max_length=1000)`.
const OWNER_ADDRESSES: usize = 1000;
/// `owner_bounds`: legacy bindings of one owner.
const OWNER_BINDINGS: usize = 5000;

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn bindings(addresses: &[ImportAddress]) -> usize {
    addresses.iter().map(|a| a.external_ids.len()).sum()
}

impl BootstrapOwner {
    /// `model_dump()`.
    pub fn model_dump(&self) -> PyValue {
        let addresses = self.addresses.iter().map(ImportAddress::model_dump);
        dict([
            ("telegram_id", PyValue::Int(PyInt::Small(self.telegram_id))),
            ("addresses", PyValue::List(addresses.collect())),
        ])
    }
}

impl BootstrapRequest {
    /// `model_dump()`.
    pub fn model_dump(&self) -> PyValue {
        let owners = self.owners.iter().map(BootstrapOwner::model_dump);
        dict([
            ("bootstrap_id", PyValue::Str(self.bootstrap_id.clone())),
            ("bot_id", PyValue::Int(PyInt::Small(self.bot_id))),
            ("owners", PyValue::List(owners.collect())),
        ])
    }

    /// `identities` (`mode="after"`): the original's `ValueError` message.
    fn identities(&mut self) -> Result<(), String> {
        self.bootstrap_id = uuid_text(&self.bootstrap_id)?;
        let mut seen = HashSet::new();
        if !self.owners.iter().all(|o| seen.insert(o.telegram_id)) {
            return Err("Each owner must occur exactly once".into());
        }
        let owners = &self.owners;
        if owners.iter().map(|o| o.addresses.len()).sum::<usize>() > MAX_TOTAL_ADDRESSES {
            return Err("Too many addresses".into());
        }
        if owners.iter().map(|o| bindings(&o.addresses)).sum::<usize>() > MAX_TOTAL_EXTERNAL_IDS {
            return Err("Too many legacy bindings".into());
        }
        Ok(())
    }
}

/// `str(UUID(text))`: the `urn:`/`uuid:` prefixes, braces and hyphens dropped, then
/// `int(text, 16)` of exactly 32 characters; the original's `ValueError` text otherwise.
pub fn uuid_text(text: &str) -> Result<String, String> {
    let hex = text.replace("urn:", "").replace("uuid:", "");
    let hex = hex.trim_matches(['{', '}']).replace('-', "");
    if hex.chars().count() != 32 {
        return Err("badly formed hexadecimal UUID string".into());
    }
    let shown: String = py_text::repr(&hex).chars().take(200).collect();
    let (negative, value) =
        hex_int(&hex).ok_or(format!("invalid literal for int() with base 16: {shown}"))?;
    if negative && value != 0 {
        // Unreachable from text (its hyphens are gone), kept as UUID.__init__ checks it.
        return Err("int is out of range (need a 128-bit value)".into());
    }
    let h = format!("{value:032x}");
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}

/// `int(text, 16)` of at most 32 digits: Unicode whitespace and decimal digits as CPython maps
/// them to ASCII, surrounding whitespace, a sign, a `0x` prefix (one `_` may follow it) and
/// single underscores between digits. `None` is the `ValueError`.
fn hex_int(text: &str) -> Option<(bool, u128)> {
    let mut ascii = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii() {
            ascii.push(c);
        } else if py_text::is_space(c) {
            ascii.push(' ');
        } else {
            let digit = u8::try_from(py_text::decimal(c)?).ok()?;
            ascii.push(char::from(b'0' + digit));
        }
    }
    let trimmed = ascii.trim_matches(|c: char| matches!(c, ' ' | '\t'..='\r'));
    let (negative, unsigned) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let digits = match unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        Some(rest) => rest.strip_prefix('_').unwrap_or(rest),
        None => unsigned,
    };
    let (mut value, mut count, mut underscore) = (0u128, 0usize, false);
    for c in digits.chars() {
        if c == '_' {
            if underscore || count == 0 {
                return None;
            }
            underscore = true;
            continue;
        }
        value = value
            .checked_mul(16)?
            .checked_add(u128::from(c.to_digit(16)?))?;
        (count, underscore) = (count + 1, false);
    }
    (count > 0 && !underscore).then_some((negative, value))
}

/// A required `StrictInt` field with `Field(gt=0, lt=2 ** 52)`.
fn strict_id(e: &mut Errors<'_>, map: &Map, field: &str) -> Option<i64> {
    let at = Some(Loc::Key(field.to_string()));
    let Some(value) = map.get(field) else {
        e.push(at, "missing", "Field required");
        return None;
    };
    let PyValue::Int(int) = value else {
        e.push(at, "int_type", "Input should be a valid integer");
        return None;
    };
    match int.saturating_i64() {
        n if n <= 0 => e.push(at, "greater_than", "Input should be greater than 0"),
        n if n >= ID_LIMIT => {
            let message = format!("Input should be less than {ID_LIMIT}");
            e.push(at, "less_than", message);
        }
        n => return Some(n),
    }
    None
}

/// Validate one `BootstrapOwner` with `e` at its location (`["owners", i]`); `None` when it
/// adds errors.
pub fn owner_into(e: &mut Errors<'_>, value: &PyValue) -> Option<BootstrapOwner> {
    let map = e.model(value, "BootstrapOwner")?;
    let before = e.count();
    let telegram_id = strict_id(e, map, "telegram_id");
    let addresses = e.list(map, "addresses", (0, OWNER_ADDRESSES), address_into);
    e.extras(map, &["telegram_id", "addresses"]);
    if e.count() > before {
        return None;
    }
    let owner = BootstrapOwner {
        telegram_id: telegram_id?,
        addresses: addresses?,
    };
    if bindings(&owner.addresses) > OWNER_BINDINGS {
        e.value_error("Too many legacy bindings for one owner");
        return None;
    }
    Some(owner)
}

/// `aggregate_bounds` (`mode="before"`): counts on the raw input, before any field is read.
fn aggregate_bounds(value: &PyValue) -> Result<(), &'static str> {
    // `value.get` is `None` for anything but a dict, as the original's isinstance checks.
    let Some(PyValue::List(owners)) = value.get("owners") else {
        return Ok(());
    };
    if owners.len() > MAX_OWNERS {
        return Err("Too many owners");
    }
    let (mut addresses, mut bindings) = (0, 0);
    for owner in owners {
        let Some(PyValue::List(rows)) = owner.get("addresses") else {
            continue;
        };
        addresses += rows.len();
        for row in rows {
            if let Some(PyValue::List(ids)) = row.get("external_ids") {
                bindings += ids.len();
            }
        }
        if addresses > MAX_TOTAL_ADDRESSES || bindings > MAX_TOTAL_EXTERNAL_IDS {
            return Err("Bootstrap batch is too large");
        }
    }
    Ok(())
}

/// `BootstrapRequest.model_validate(value)`.
pub fn validate_request(value: &PyValue) -> Result<BootstrapRequest, ValidationError> {
    let title = "BootstrapRequest";
    let mut errors = Vec::new();
    let mut e = Errors::new(&[], &mut errors);
    let body = match aggregate_bounds(value) {
        Err(message) => {
            e.value_error(message);
            None
        }
        Ok(()) => e.model(value, title).and_then(|map| {
            let bootstrap_id = e.strict_str(map, "bootstrap_id", None, Text::len(1, 36));
            let bot_id = strict_id(&mut e, map, "bot_id");
            let owners = e.list(map, "owners", (0, MAX_OWNERS), owner_into);
            e.extras(map, &["bootstrap_id", "bot_id", "owners"]);
            let body = BootstrapRequest {
                bootstrap_id: bootstrap_id?,
                bot_id: bot_id?,
                owners: owners?,
            };
            (e.count() == 0).then_some(body)
        }),
    };
    let body = body.map(|mut body| match body.identities() {
        Ok(()) => Some(body),
        Err(message) => {
            e.value_error(&message);
            None
        }
    });
    match body.flatten() {
        Some(body) => Ok(body),
        None => Err(ValidationError { title, errors }),
    }
}
