//! app/bot_api.py: the bodies of the Telegram bot's user and subscription routes.

use crate::{after, safe_text, strip};
use py_value::PyValue;
use pydantic_compat::{Dump, Errors, FieldsSet, Given, Model, Text};

/// `BotProfile`: four `StrictStr` fields with `""` defaults; `text_fields` refuses control
/// characters in any of them.
#[derive(Clone, Debug, PartialEq)]
pub struct BotProfile {
    pub first_name: String,
    pub last_name: String,
    pub username: String,
    pub language_code: String,
    pub fields_set: FieldsSet,
}

impl Model for BotProfile {
    const TITLE: &'static str = "BotProfile";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let mut text =
            |name: &str, max: usize| e.given(map, name, false, |e, v| e.text(v, Text::len(0, max)));
        let first_name = text("first_name", 256);
        let last_name = text("last_name", 256);
        let username = text("username", 64);
        let language_code = text("language_code", 32);
        e.extras(
            map,
            &["first_name", "last_name", "username", "language_code"],
        );
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        let model = BotProfile {
            first_name: set.or("first_name", first_name?, String::new()),
            last_name: set.or("last_name", last_name?, String::new()),
            username: set.or("username", username?, String::new()),
            language_code: set.or("language_code", language_code?, String::new()),
            fields_set: set,
        };
        let texts = [
            &model.first_name,
            &model.last_name,
            &model.username,
            &model.language_code,
        ];
        let checked = if texts.iter().all(|t| safe_text(t)) {
            Ok(model)
        } else {
            Err("Керівні символи не допускаються")
        };
        after(e, checked)
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "first_name", &self.first_name)
            .of(s, "last_name", &self.last_name)
            .of(s, "username", &self.username)
            .of(s, "language_code", &self.language_code)
    }
}

/// `BotSubscriptionCreate`: the provider's exact address keys; `text_fields` refuses control
/// characters, a blank building, and a blank settlement together with a blank street.
#[derive(Clone, Debug, PartialEq)]
pub struct BotSubscriptionCreate {
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
    pub label: String,
    pub enabled: bool,
    pub fields_set: FieldsSet,
}

impl BotSubscriptionCreate {
    fn text_fields(self) -> Result<Self, &'static str> {
        let texts = [
            &self.source_id,
            &self.settlement,
            &self.street,
            &self.building,
            &self.label,
        ];
        if !texts.iter().all(|t| safe_text(t))
            || strip(&self.building).is_empty()
            || (strip(&self.settlement).is_empty() && strip(&self.street).is_empty())
        {
            return Err("Потрібні точні ключі адреси постачальника");
        }
        Ok(self)
    }
}

impl Model for BotSubscriptionCreate {
    const TITLE: &'static str = "BotSubscriptionCreate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let source_id = e.required(map, "source_id", |e, v| e.text(v, Text::len(1, 64)));
        let mut text =
            |name: &str, max: usize| e.given(map, name, false, |e, v| e.text(v, Text::len(0, max)));
        let settlement = text("settlement", 256);
        let street = text("street", 256);
        let building = e.required(map, "building", |e, v| e.text(v, Text::len(1, 128)));
        let label = e.given(map, "label", false, |e, v| e.text(v, Text::len(0, 100)));
        let enabled = e.given(map, "enabled", false, |e, v| e.bool(v));
        let fields = [
            "source_id",
            "settlement",
            "street",
            "building",
            "label",
            "enabled",
        ];
        e.extras(map, &fields);
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        let model = BotSubscriptionCreate {
            source_id: set.req("source_id", source_id?),
            settlement: set.or("settlement", settlement?, String::new()),
            street: set.or("street", street?, String::new()),
            building: set.req("building", building?),
            label: set.or("label", label?, String::new()),
            enabled: set.or("enabled", enabled?, true),
            fields_set: set,
        };
        after(e, model.text_fields())
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "source_id", &self.source_id)
            .of(s, "settlement", &self.settlement)
            .of(s, "street", &self.street)
            .of(s, "building", &self.building)
            .of(s, "label", &self.label)
            .of(s, "enabled", &self.enabled)
    }
}

/// `BotSubscriptionUpdate`: `label` (at most 100) and `enabled`, both nullable; `fields_present`
/// needs a field, no explicit `None` and a label without control characters.
#[derive(Clone, Debug, PartialEq)]
pub struct BotSubscriptionUpdate {
    pub label: Option<String>,
    pub enabled: Option<bool>,
    pub fields_set: FieldsSet,
}

impl Model for BotSubscriptionUpdate {
    const TITLE: &'static str = "BotSubscriptionUpdate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let label = e.given(map, "label", true, |e, v| e.text(v, Text::len(0, 100)));
        let enabled = e.given(map, "enabled", true, |e, v| e.bool(v));
        e.extras(map, &["label", "enabled"]);
        if e.count() > before {
            return None;
        }
        let (label, enabled) = (label?, enabled?);
        let null = matches!(label, Given::Null) || matches!(enabled, Given::Null);
        let mut set = FieldsSet::default();
        let model = BotSubscriptionUpdate {
            label: set.opt("label", label),
            enabled: set.opt("enabled", enabled),
            fields_set: set,
        };
        let unsafe_label = model.label.as_deref().is_some_and(|l| !safe_text(l));
        let checked = if model.fields_set.is_empty() || null || unsafe_label {
            Err("Вкажіть назву або стан підписки")
        } else {
            Ok(model)
        };
        after(e, checked)
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "label", &self.label)
            .of(s, "enabled", &self.enabled)
    }
}
