//! app/client_api.py: the bodies of the Telegram Web App client routes and of
//! `PATCH /api/admin/users/{id}`.

use crate::{after, small, strip};
use py_value::PyValue;
use pydantic_compat::{Dump, Errors, FieldsSet, Given, IntBounds, Model, Text};

/// `TelegramLogin`: `init_data: StrictStr = Field(min_length=1, max_length=8192)`.
#[derive(Clone, Debug, PartialEq)]
pub struct TelegramLogin {
    pub init_data: String,
}

impl Model for TelegramLogin {
    const TITLE: &'static str = "TelegramLogin";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let init_data = e.required(map, "init_data", |e, v| e.text(v, Text::len(1, 8192)));
        e.extras(map, &["init_data"]);
        if e.count() > before {
            return None;
        }
        Some(TelegramLogin {
            init_data: init_data?,
        })
    }

    fn dump(&self) -> Dump {
        Dump::default().field("init_data", &self.init_data, true)
    }
}

/// `ClientSubscriptionCreate`: a source (at most 64), the address keys and a label;
/// `validate_address` needs a building and a street or settlement that are not blank.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientSubscriptionCreate {
    pub source: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
    pub label: String,
    pub fields_set: FieldsSet,
}

impl Model for ClientSubscriptionCreate {
    const TITLE: &'static str = "ClientSubscriptionCreate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let source = e.required(map, "source", |e, v| e.text(v, Text::len(0, 64)));
        let mut text =
            |name: &str, max: usize| e.given(map, name, false, |e, v| e.text(v, Text::len(0, max)));
        let settlement = text("settlement", 256);
        let street = text("street", 256);
        let building = e.required(map, "building", |e, v| e.text(v, Text::len(1, 128)));
        let label = e.given(map, "label", false, |e, v| e.text(v, Text::len(0, 100)));
        e.extras(
            map,
            &["source", "settlement", "street", "building", "label"],
        );
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        let model = ClientSubscriptionCreate {
            source: set.req("source", source?),
            settlement: set.or("settlement", settlement?, String::new()),
            street: set.or("street", street?, String::new()),
            building: set.req("building", building?),
            label: set.or("label", label?, String::new()),
            fields_set: set,
        };
        let blank = strip(&model.building).is_empty()
            || (strip(&model.street).is_empty() && strip(&model.settlement).is_empty());
        let checked = if blank {
            Err("Оберіть адресу постачальника")
        } else {
            Ok(model)
        };
        after(e, checked)
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "source", &self.source)
            .of(s, "settlement", &self.settlement)
            .of(s, "street", &self.street)
            .of(s, "building", &self.building)
            .of(s, "label", &self.label)
    }
}

/// `not self.model_fields_set or any(getattr(self, name) is None for name in ...)`.
fn empty_or_null(set: &FieldsSet, null: bool) -> bool {
    set.is_empty() || null
}

/// `ClientSubscriptionUpdate`: `label` (at most 100) and `enabled`, both nullable;
/// `validate_update` needs a field and no explicit `None`.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientSubscriptionUpdate {
    pub label: Option<String>,
    pub enabled: Option<bool>,
    pub fields_set: FieldsSet,
}

impl Model for ClientSubscriptionUpdate {
    const TITLE: &'static str = "ClientSubscriptionUpdate";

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
        let model = ClientSubscriptionUpdate {
            label: set.opt("label", label),
            enabled: set.opt("enabled", enabled),
            fields_set: set,
        };
        let checked = if empty_or_null(&model.fields_set, null) {
            Err("Вкажіть назву або стан відстеження")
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

/// `ClientUserUpdate`: `address_limit: StrictInt | None` (0..1000) and `enabled`, both
/// nullable; `validate_update` needs a field and no explicit `None`.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientUserUpdate {
    pub address_limit: Option<i64>,
    pub enabled: Option<bool>,
    pub fields_set: FieldsSet,
}

impl Model for ClientUserUpdate {
    const TITLE: &'static str = "ClientUserUpdate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let limit = e.given(map, "address_limit", true, |e, v| {
            e.strict_int(v, IntBounds::range(0, 1000))
        });
        let enabled = e.given(map, "enabled", true, |e, v| e.bool(v));
        e.extras(map, &["address_limit", "enabled"]);
        if e.count() > before {
            return None;
        }
        let (limit, enabled) = (limit?, enabled?);
        let null = matches!(limit, Given::Null) || matches!(enabled, Given::Null);
        let mut set = FieldsSet::default();
        let model = ClientUserUpdate {
            address_limit: set.opt("address_limit", limit).map(small),
            enabled: set.opt("enabled", enabled),
            fields_set: set,
        };
        let checked = if empty_or_null(&model.fields_set, null) {
            Err("Вкажіть ліміт або стан користувача")
        } else {
            Ok(model)
        };
        after(e, checked)
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "address_limit", &self.address_limit)
            .of(s, "enabled", &self.enabled)
    }
}
