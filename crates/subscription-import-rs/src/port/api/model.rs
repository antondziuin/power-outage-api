//! The pydantic models of `app/subscription_import.py` (`ImportAddress`, `SubscriptionImport`)
//! with pydantic's validation and errors (support crate pydantic-compat: field order, strict
//! types, limits in code points, `extra="forbid"`, the `mode="after"` validators). The source
//! id pattern is matched as pydantic-core's Rust regex engine does (`$` only at the end).

use indexmap::IndexMap;
use py_value::PyValue;
use pydantic_compat::Text;

pub use pydantic_compat::{ErrorDetail, Errors, Loc, ValidationError};

/// `ImportAddress`: one legacy destination of the bot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportAddress {
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
    pub label: String,
    pub enabled: bool,
    pub external_ids: Vec<String>,
}

/// `SubscriptionImport`: the request body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionImport {
    pub dry_run: bool,
    pub addresses: Vec<ImportAddress>,
}

const FIELDS: &str = "source_id settlement street building label enabled external_ids";
const SOURCE_ID: Text = Text::matching(1, 64, ("^[a-z0-9][a-z0-9_-]*$", source_pattern));

fn source_pattern(text: &str) -> bool {
    let mut chars = text.chars();
    let head = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    chars.next().is_some_and(head) && chars.all(|c| head(c) || c == '_' || c == '-')
}

impl ImportAddress {
    /// `model_dump()`.
    pub fn model_dump(&self) -> PyValue {
        PyValue::Dict(self.fields())
    }

    fn texts(&self) -> [&String; 5] {
        [
            &self.source_id,
            &self.settlement,
            &self.street,
            &self.building,
            &self.label,
        ]
    }

    /// The fields of `model_dump()`.
    pub fn fields(&self) -> IndexMap<String, PyValue> {
        let text = self.texts().map(|v| PyValue::Str(v.clone()));
        let ids = PyValue::List(
            self.external_ids
                .iter()
                .cloned()
                .map(PyValue::Str)
                .collect(),
        );
        let values = text.into_iter().chain([PyValue::Bool(self.enabled), ids]);
        FIELDS.split(' ').map(str::to_string).zip(values).collect()
    }

    /// `validate_address` (`mode="after"`): the original's `ValueError` message.
    fn after(&self) -> Result<(), &'static str> {
        let control = |s: &String| s.chars().any(|c| (c as u32) < 32 || c as u32 == 127);
        if self
            .texts()
            .into_iter()
            .chain(&self.external_ids)
            .any(control)
        {
            return Err("Керівні символи не допускаються");
        }
        let blank = |s: &str| py_text::strip(s).is_empty();
        if blank(&self.building) || (blank(&self.street) && blank(&self.settlement)) {
            return Err("Потрібна точна адреса постачальника");
        }
        if self
            .external_ids
            .iter()
            .any(|v| blank(v) || v.chars().count() > 128)
        {
            return Err("Некоректний зовнішній ідентифікатор підписки");
        }
        Ok(())
    }
}

impl SubscriptionImport {
    /// `model_dump()`.
    pub fn model_dump(&self) -> PyValue {
        let addresses = self
            .addresses
            .iter()
            .map(ImportAddress::model_dump)
            .collect();
        let items = [
            ("dry_run", PyValue::Bool(self.dry_run)),
            ("addresses", PyValue::List(addresses)),
        ];
        PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }
}

/// Validate one `ImportAddress` with `e` at its location (inside another model:
/// `["addresses", i]`); `None` when it adds errors.
pub fn address_into(e: &mut Errors<'_>, value: &PyValue) -> Option<ImportAddress> {
    let map = e.model(value, "ImportAddress")?;
    let before = e.count();
    let source_id = e.strict_str(map, "source_id", None, SOURCE_ID);
    let settlement = e.strict_str(map, "settlement", Some(""), Text::len(0, 256));
    let street = e.strict_str(map, "street", Some(""), Text::len(0, 256));
    let building = e.strict_str(map, "building", None, Text::len(1, 128));
    let label = e.strict_str(map, "label", Some(""), Text::len(0, 100));
    let enabled = e.strict_bool(map, "enabled", Some(true));
    let external_ids = e.list(map, "external_ids", (1, 1000), |e, v| {
        e.text(v, Text::len(0, usize::MAX))
    });
    e.extras(map, &FIELDS.split(' ').collect::<Vec<_>>());
    if e.count() > before {
        return None;
    }
    let address = ImportAddress {
        source_id: source_id?,
        settlement: settlement?,
        street: street?,
        building: building?,
        label: label?,
        enabled: enabled?,
        external_ids: external_ids?,
    };
    if let Err(message) = address.after() {
        e.value_error(message);
        return None;
    }
    Some(address)
}

/// `ImportAddress.model_validate(value)`.
pub fn validate_address(value: &PyValue) -> Result<ImportAddress, ValidationError> {
    let mut errors = Vec::new();
    let address = address_into(&mut Errors::new(&[], &mut errors), value);
    address.ok_or(ValidationError {
        title: "ImportAddress",
        errors,
    })
}

/// `SubscriptionImport.model_validate(value)`.
pub fn validate_import(value: &PyValue) -> Result<SubscriptionImport, ValidationError> {
    let title = "SubscriptionImport";
    let mut errors = Vec::new();
    let mut e = Errors::new(&[], &mut errors);
    let body = e.model(value, title).and_then(|map| {
        let dry_run = e.strict_bool(map, "dry_run", Some(true));
        let addresses = e.list(map, "addresses", (0, super::MAX_ADDRESSES), address_into);
        e.extras(map, &["dry_run", "addresses"]);
        let body = SubscriptionImport {
            dry_run: dry_run?,
            addresses: addresses?,
        };
        (e.count() == 0).then_some(body)
    });
    let total = body
        .iter()
        .flat_map(|b| &b.addresses)
        .map(|a| a.external_ids.len())
        .sum::<usize>();
    if total > super::MAX_EXTERNAL_IDS {
        e.value_error("Забагато зовнішніх ідентифікаторів");
        return Err(ValidationError { title, errors });
    }
    body.ok_or(ValidationError { title, errors })
}
