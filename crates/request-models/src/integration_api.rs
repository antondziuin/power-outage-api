//! app/integration_api.py: the bodies of the service integration routes (watches, states,
//! Telegram user status).

use crate::{after, small, strip};
use py_value::PyValue;
use pydantic_compat::{Dump, Errors, FieldsSet, IntBounds, Model, Text};

/// `StreetWatch`: a source and a settlement or street; `validate_address` refuses both blank,
/// then any character below U+0020 in the three texts.
#[derive(Clone, Debug, PartialEq)]
pub struct StreetWatch {
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub fields_set: FieldsSet,
}

impl StreetWatch {
    fn validate_address(self) -> Result<Self, &'static str> {
        if strip(&self.settlement).is_empty() && strip(&self.street).is_empty() {
            return Err("Оберіть населений пункт або вулицю");
        }
        let texts = [&self.source_id, &self.settlement, &self.street];
        if texts.iter().any(|t| t.chars().any(|c| c < ' ')) {
            return Err("Адреса не може містити керівні символи");
        }
        Ok(self)
    }
}

impl Model for StreetWatch {
    const TITLE: &'static str = "StreetWatch";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let source_id = e.required(map, "source_id", |e, v| e.text(v, Text::len(1, 64)));
        let text = |e: &mut Errors<'_>, v: &PyValue| e.text(v, Text::len(0, 256));
        let settlement = e.given(map, "settlement", false, text);
        let street = e.given(map, "street", false, text);
        e.extras(map, &["source_id", "settlement", "street"]);
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        let model = StreetWatch {
            source_id: set.req("source_id", source_id?),
            settlement: set.or("settlement", settlement?, String::new()),
            street: set.or("street", street?, String::new()),
            fields_set: set,
        };
        after(e, model.validate_address())
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "source_id", &self.source_id)
            .of(s, "settlement", &self.settlement)
            .of(s, "street", &self.street)
    }
}

/// `WatchBatch`: at most 100 watches, `replace` (default `False`) and `ttl_seconds`
/// (`StrictInt | None`, 60..3600); `validate_operation` needs watches or a replace.
#[derive(Clone, Debug, PartialEq)]
pub struct WatchBatch {
    pub watches: Vec<StreetWatch>,
    pub replace: bool,
    pub ttl_seconds: Option<i64>,
    pub fields_set: FieldsSet,
}

impl Model for WatchBatch {
    const TITLE: &'static str = "WatchBatch";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let watches = e.required(map, "watches", |e, v| {
            e.list_of(v, (0, 100), StreetWatch::validate_in)
        });
        let replace = e.given(map, "replace", false, |e, v| e.bool(v));
        let ttl = e.given(map, "ttl_seconds", true, |e, v| {
            e.strict_int(v, IntBounds::range(60, 3600))
        });
        e.extras(map, &["watches", "replace", "ttl_seconds"]);
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        let model = WatchBatch {
            watches: set.req("watches", watches?),
            replace: set.or("replace", replace?, false),
            ttl_seconds: set.opt("ttl_seconds", ttl?).map(small),
            fields_set: set,
        };
        let checked = if model.watches.is_empty() && !model.replace {
            Err("Вкажіть вулиці або заміну списку")
        } else {
            Ok(model)
        };
        after(e, checked)
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        let watches: Vec<Dump> = self.watches.iter().map(Model::dump).collect();
        Dump::default()
            .of(s, "watches", &watches)
            .of(s, "replace", &self.replace)
            .of(s, "ttl_seconds", &self.ttl_seconds)
    }
}

/// `StateBatch`: 1..100 address ids; `validate_ids` refuses an empty id, one over 128
/// characters, or one holding a character up to U+0020.
#[derive(Clone, Debug, PartialEq)]
pub struct StateBatch {
    pub address_ids: Vec<String>,
}

impl Model for StateBatch {
    const TITLE: &'static str = "StateBatch";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let ids = e.required(map, "address_ids", |e, v| {
            e.list_of(v, (1, 100), |e, v| e.text(v, Text::ANY))
        });
        e.extras(map, &["address_ids"]);
        if e.count() > before {
            return None;
        }
        let model = StateBatch { address_ids: ids? };
        let bad =
            |id: &String| id.is_empty() || id.chars().count() > 128 || id.chars().any(|c| c <= ' ');
        let checked = if model.address_ids.iter().any(bad) {
            Err("Некоректний ідентифікатор адреси")
        } else {
            Ok(model)
        };
        after(e, checked)
    }

    fn dump(&self) -> Dump {
        Dump::default().field("address_ids", &self.address_ids, true)
    }
}

/// `TelegramUserStatus`: `blocked: StrictBool`.
#[derive(Clone, Debug, PartialEq)]
pub struct TelegramUserStatus {
    pub blocked: bool,
}

impl Model for TelegramUserStatus {
    const TITLE: &'static str = "TelegramUserStatus";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let blocked = e.required(map, "blocked", |e, v| e.bool(v));
        e.extras(map, &["blocked"]);
        if e.count() > before {
            return None;
        }
        Some(TelegramUserStatus { blocked: blocked? })
    }

    fn dump(&self) -> Dump {
        Dump::default().field("blocked", &self.blocked, true)
    }
}
