//! app/service_auth.py: the bodies of `POST /api/admin/integrations` and
//! `PATCH /api/admin/integrations/{id}`.

use crate::{after, safe_text, small, strip};
use py_value::PyValue;
use pydantic_compat::{Dump, Errors, FieldsSet, Given, IntBounds, Model, Text};

/// `SCOPES`: the permissions an integration can hold.
pub const SCOPES: [&str; 9] = [
    "catalog:read",
    "states:read",
    "watches:write",
    "changes:read",
    "users:telegram-status",
    "users:subscriptions-import",
    "users:subscriptions-bootstrap",
    "users:read",
    "users:write",
];
/// `MAX_WATCHES`.
pub const MAX_WATCHES: i64 = 5000;

const NAME_ERROR: &str = "Назва інтеграції має містити від 1 до 100 символів без керівних знаків";
const SCOPES_ERROR: &str = "Оберіть унікальні дозволи зі списку дозволів інтеграцій";
const SOURCES_ERROR: &str = "Потрібен явний список унікальних джерел інтеграції";

/// `_name`: 1..100 characters once stripped, no control characters; the stripped name.
fn name(value: &str) -> Result<String, &'static str> {
    let stripped = strip(value);
    if !(1..=100).contains(&stripped.chars().count()) || !safe_text(value) {
        return Err(NAME_ERROR);
    }
    Ok(stripped.to_string())
}

/// Whether the strings are all different (`len(set(values)) == len(values)`).
fn unique(values: &[String]) -> bool {
    let mut sorted: Vec<&String> = values.iter().collect();
    sorted.sort();
    sorted.windows(2).all(|w| w[0] != w[1])
}

/// `_scopes`: 1..9 distinct known scopes, sorted.
fn scopes(values: &[String]) -> Result<Vec<String>, &'static str> {
    if !(1..=SCOPES.len()).contains(&values.len())
        || values.iter().any(|v| !SCOPES.contains(&v.as_str()))
        || !unique(values)
    {
        return Err(SCOPES_ERROR);
    }
    let mut sorted = values.to_vec();
    sorted.sort();
    Ok(sorted)
}

/// `SOURCE_PATTERN.fullmatch`: `[a-z0-9][a-z0-9_-]{0,63}\Z`.
fn source_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    let first = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    bytes.first().is_some_and(first)
        && bytes.len() <= 64
        && bytes[1..]
            .iter()
            .all(|b| first(b) || *b == b'_' || *b == b'-')
}

/// `_sources`: 1..64 distinct source ids of `SOURCE_PATTERN`, sorted.
fn sources(values: &[String]) -> Result<Vec<String>, &'static str> {
    if !(1..=64).contains(&values.len()) || values.iter().any(|v| !source_id(v)) || !unique(values)
    {
        return Err(SOURCES_ERROR);
    }
    let mut sorted = values.to_vec();
    sorted.sort();
    Ok(sorted)
}

/// A `list[StrictStr]` with `Field(min_length=1, max_length=max)`.
fn strings(e: &mut Errors<'_>, value: &PyValue, max: usize) -> Option<Vec<String>> {
    e.list_of(value, (1, max), |e, v| e.text(v, Text::ANY))
}

/// `IntegrationCreate`: name, scopes, optional sources and `max_watches` (default 100);
/// `validate_values` strips the name and sorts the scopes and sources.
#[derive(Clone, Debug, PartialEq)]
pub struct IntegrationCreate {
    pub name: String,
    pub scopes: Vec<String>,
    pub allowed_sources: Option<Vec<String>>,
    pub max_watches: i64,
    pub fields_set: FieldsSet,
}

impl Model for IntegrationCreate {
    const TITLE: &'static str = "IntegrationCreate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let name_given = e.required(map, "name", |e, v| e.text(v, Text::len(1, 100)));
        let scopes_given = e.required(map, "scopes", |e, v| strings(e, v, SCOPES.len()));
        let sources_given = e.given(map, "allowed_sources", true, |e, v| strings(e, v, 64));
        let watches = e.given(map, "max_watches", false, |e, v| {
            e.strict_int(v, IntBounds::range(0, i128::from(MAX_WATCHES)))
        });
        let fields = ["name", "scopes", "allowed_sources", "max_watches"];
        e.extras(map, &fields);
        if e.count() > before {
            return None;
        }
        let name = after(e, name(&name_given?))?;
        let scopes = after(e, scopes(&scopes_given?))?;
        let mut set = FieldsSet::default();
        let allowed_sources = match set.opt("allowed_sources", sources_given?) {
            Some(values) => Some(after(e, sources(&values))?),
            None => None,
        };
        Some(IntegrationCreate {
            name: set.req("name", name),
            scopes: set.req("scopes", scopes),
            allowed_sources,
            max_watches: small(set.or("max_watches", watches?, py_value::PyInt::Small(100))),
            fields_set: set,
        })
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "name", &self.name)
            .of(s, "scopes", &self.scopes)
            .of(s, "allowed_sources", &self.allowed_sources)
            .of(s, "max_watches", &self.max_watches)
    }
}

/// `IntegrationUpdate`: every field nullable; `validate_values` needs a field and no explicit
/// `None`, then strips the name and sorts the scopes and sources.
#[derive(Clone, Debug, PartialEq)]
pub struct IntegrationUpdate {
    pub name: Option<String>,
    pub enabled: Option<bool>,
    pub scopes: Option<Vec<String>>,
    pub allowed_sources: Option<Vec<String>>,
    pub max_watches: Option<i64>,
    pub fields_set: FieldsSet,
}

impl Model for IntegrationUpdate {
    const TITLE: &'static str = "IntegrationUpdate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let name_given = e.given(map, "name", true, |e, v| e.text(v, Text::len(1, 100)));
        let enabled = e.given(map, "enabled", true, |e, v| e.bool(v));
        let scopes_given = e.given(map, "scopes", true, |e, v| strings(e, v, SCOPES.len()));
        let sources_given = e.given(map, "allowed_sources", true, |e, v| strings(e, v, 64));
        let watches = e.given(map, "max_watches", true, |e, v| {
            e.strict_int(v, IntBounds::range(0, i128::from(MAX_WATCHES)))
        });
        let fields = [
            "name",
            "enabled",
            "scopes",
            "allowed_sources",
            "max_watches",
        ];
        e.extras(map, &fields);
        if e.count() > before {
            return None;
        }
        let (name_given, enabled, scopes_given, sources_given, watches) = (
            name_given?,
            enabled?,
            scopes_given?,
            sources_given?,
            watches?,
        );
        let null = [
            matches!(name_given, Given::Null),
            matches!(enabled, Given::Null),
            matches!(scopes_given, Given::Null),
            matches!(sources_given, Given::Null),
            matches!(watches, Given::Null),
        ];
        let mut set = FieldsSet::default();
        let mut model = IntegrationUpdate {
            name: set.opt("name", name_given),
            enabled: set.opt("enabled", enabled),
            scopes: set.opt("scopes", scopes_given),
            allowed_sources: set.opt("allowed_sources", sources_given),
            max_watches: set.opt("max_watches", watches).map(small),
            fields_set: set,
        };
        if model.fields_set.is_empty() || null.contains(&true) {
            e.value_error("Вкажіть принаймні одне непорожнє поле інтеграції");
            return None;
        }
        if let Some(given) = &model.name {
            model.name = Some(after(e, name(given))?);
        }
        if let Some(given) = &model.scopes {
            model.scopes = Some(after(e, scopes(given))?);
        }
        if let Some(given) = &model.allowed_sources {
            model.allowed_sources = Some(after(e, sources(given))?);
        }
        Some(model)
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "name", &self.name)
            .of(s, "enabled", &self.enabled)
            .of(s, "scopes", &self.scopes)
            .of(s, "allowed_sources", &self.allowed_sources)
            .of(s, "max_watches", &self.max_watches)
    }
}
