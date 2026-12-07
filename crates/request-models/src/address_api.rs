//! app/address_api.py: the bodies of `POST /api/v1/subscriptions` and
//! `PATCH /api/v1/subscriptions/{id}`.

use crate::{after, strip};
use py_value::PyValue;
use pydantic_compat::{Dump, Errors, FieldsSet, Given, Model, Text};

/// `SubscriptionCreate`: settlement, street and label default to `""`; building is required;
/// `validate_address` needs a building and a street or settlement that are not blank.
#[derive(Clone, Debug, PartialEq)]
pub struct SubscriptionCreate {
    pub settlement: String,
    pub street: String,
    pub building: String,
    pub label: String,
    pub fields_set: FieldsSet,
}

impl SubscriptionCreate {
    /// `validate_address` (`mode="after"`).
    fn validate_address(self) -> Result<Self, &'static str> {
        if strip(&self.building).is_empty() {
            return Err("Оберіть будинок");
        }
        if strip(&self.street).is_empty() && strip(&self.settlement).is_empty() {
            return Err("Оберіть вулицю або населений пункт без назв вулиць");
        }
        Ok(self)
    }
}

impl Model for SubscriptionCreate {
    const TITLE: &'static str = "SubscriptionCreate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let any = |e: &mut Errors<'_>, v: &PyValue| e.text(v, Text::ANY);
        let settlement = e.given(map, "settlement", false, any);
        let street = e.given(map, "street", false, any);
        let building = e.required(map, "building", any);
        let label = e.given(map, "label", false, any);
        e.extras(map, &["settlement", "street", "building", "label"]);
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        let model = SubscriptionCreate {
            settlement: set.or("settlement", settlement?, String::new()),
            street: set.or("street", street?, String::new()),
            building: set.req("building", building?),
            label: set.or("label", label?, String::new()),
            fields_set: set,
        };
        after(e, model.validate_address())
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "settlement", &self.settlement)
            .of(s, "street", &self.street)
            .of(s, "building", &self.building)
            .of(s, "label", &self.label)
    }
}

/// `SubscriptionUpdate`: `label: StrictStr | None`, `enabled: StrictBool | None`;
/// `validate_changes` needs at least one field, no explicit `None` and a label that is not
/// blank.
#[derive(Clone, Debug, PartialEq)]
pub struct SubscriptionUpdate {
    pub label: Option<String>,
    pub enabled: Option<bool>,
    pub fields_set: FieldsSet,
}

impl Model for SubscriptionUpdate {
    const TITLE: &'static str = "SubscriptionUpdate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let label = e.given(map, "label", true, |e, v| e.text(v, Text::ANY));
        let enabled = e.given(map, "enabled", true, |e, v| e.bool(v));
        e.extras(map, &["label", "enabled"]);
        if e.count() > before {
            return None;
        }
        let (label, enabled) = (label?, enabled?);
        let null = matches!(label, Given::Null) || matches!(enabled, Given::Null);
        let mut set = FieldsSet::default();
        let model = SubscriptionUpdate {
            label: set.opt("label", label),
            enabled: set.opt("enabled", enabled),
            fields_set: set,
        };
        let checked = if model.fields_set.is_empty() {
            Err("Вкажіть назву або стан відстеження підписки")
        } else if null {
            Err("Поля підписки не можуть мати значення null")
        } else if model
            .label
            .as_deref()
            .is_some_and(|l| !l.is_empty() && strip(l).is_empty())
        {
            Err("Назва адреси не може складатися лише з пробілів")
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
