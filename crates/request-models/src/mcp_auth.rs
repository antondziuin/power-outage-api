//! app/mcp_auth.py: the bodies of the MCP admin routes.

use crate::{after, safe_text, strip};
use py_value::PyValue;
use pydantic_compat::{Dump, Errors, FieldsSet, Given, Model, Text};

/// `McpAccessMode = Literal["full", "assistant"]`.
pub const ACCESS_MODES: [&str; 2] = ["full", "assistant"];

/// mcp_auth's `_name`: 1..100 characters once stripped, no control characters; the stripped
/// name.
fn name(value: &str) -> Result<String, &'static str> {
    let stripped = strip(value);
    if !(1..=100).contains(&stripped.chars().count()) || !safe_text(value) {
        return Err(
            "Назва облікового запису MCP має містити від 1 до 100 символів без керівних знаків",
        );
    }
    Ok(stripped.to_string())
}

/// `McpSettingsUpdate`: `enabled: StrictBool`.
#[derive(Clone, Debug, PartialEq)]
pub struct McpSettingsUpdate {
    pub enabled: bool,
}

impl Model for McpSettingsUpdate {
    const TITLE: &'static str = "McpSettingsUpdate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let enabled = e.required(map, "enabled", |e, v| e.bool(v));
        e.extras(map, &["enabled"]);
        if e.count() > before {
            return None;
        }
        Some(McpSettingsUpdate { enabled: enabled? })
    }

    fn dump(&self) -> Dump {
        Dump::default().field("enabled", &self.enabled, true)
    }
}

/// `McpAccountCreate`: `name` (1..100, stripped by `validate_name`) and `access_mode`
/// (default `"full"`).
#[derive(Clone, Debug, PartialEq)]
pub struct McpAccountCreate {
    pub name: String,
    pub access_mode: &'static str,
    pub fields_set: FieldsSet,
}

impl Model for McpAccountCreate {
    const TITLE: &'static str = "McpAccountCreate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let name_given = e.required(map, "name", |e, v| e.text(v, Text::len(1, 100)));
        let mode = e.given(map, "access_mode", false, |e, v| {
            e.literal(v, &ACCESS_MODES)
        });
        e.extras(map, &["name", "access_mode"]);
        if e.count() > before {
            return None;
        }
        let name = after(e, name(&name_given?))?;
        let mut set = FieldsSet::default();
        Some(McpAccountCreate {
            name: set.req("name", name),
            access_mode: set.or("access_mode", mode?, "full"),
            fields_set: set,
        })
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "name", &self.name)
            .of(s, "access_mode", &self.access_mode)
    }
}

/// `McpAccountUpdate`: `name`, `enabled` and `access_mode`, all nullable; `validate_values`
/// needs a field, no explicit `None`, and strips the name.
#[derive(Clone, Debug, PartialEq)]
pub struct McpAccountUpdate {
    pub name: Option<String>,
    pub enabled: Option<bool>,
    pub access_mode: Option<&'static str>,
    pub fields_set: FieldsSet,
}

impl Model for McpAccountUpdate {
    const TITLE: &'static str = "McpAccountUpdate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let name_given = e.given(map, "name", true, |e, v| e.text(v, Text::len(1, 100)));
        let enabled = e.given(map, "enabled", true, |e, v| e.bool(v));
        let mode = e.given(map, "access_mode", true, |e, v| e.literal(v, &ACCESS_MODES));
        e.extras(map, &["name", "enabled", "access_mode"]);
        if e.count() > before {
            return None;
        }
        let (name_given, enabled, mode) = (name_given?, enabled?, mode?);
        let null = [
            matches!(name_given, Given::Null),
            matches!(enabled, Given::Null),
            matches!(mode, Given::Null),
        ];
        let mut set = FieldsSet::default();
        let mut model = McpAccountUpdate {
            name: set.opt("name", name_given),
            enabled: set.opt("enabled", enabled),
            access_mode: set.opt("access_mode", mode),
            fields_set: set,
        };
        if model.fields_set.is_empty() || null.contains(&true) {
            e.value_error("Вкажіть принаймні одне непорожнє поле облікового запису MCP");
            return None;
        }
        if let Some(given) = &model.name {
            model.name = Some(after(e, name(given))?);
        }
        Some(model)
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "name", &self.name)
            .of(s, "enabled", &self.enabled)
            .of(s, "access_mode", &self.access_mode)
    }
}
