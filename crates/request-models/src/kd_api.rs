//! app/kd_api.py: the bodies of the Kyiv Digital routes.

use crate::{after, strip};
use py_value::PyValue;
use pydantic_compat::{Dump, Errors, FieldsSet, Model, Text};

/// `recaptcha_token: StrictStr = Field("", max_length=16384)`.
const RECAPTCHA: Text = Text::len(0, 16384);

/// `LoginRequest`: `phone` (any `StrictStr`) and `recaptcha_token`.
#[derive(Clone, Debug, PartialEq)]
pub struct LoginRequest {
    pub phone: String,
    pub recaptcha_token: String,
    pub fields_set: FieldsSet,
}

impl Model for LoginRequest {
    const TITLE: &'static str = "LoginRequest";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let phone = e.required(map, "phone", |e, v| e.text(v, Text::ANY));
        let token = e.given(map, "recaptcha_token", false, |e, v| e.text(v, RECAPTCHA));
        e.extras(map, &["phone", "recaptcha_token"]);
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        Some(LoginRequest {
            phone: set.req("phone", phone?),
            recaptcha_token: set.or("recaptcha_token", token?, String::new()),
            fields_set: set,
        })
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "phone", &self.phone)
            .of(s, "recaptcha_token", &self.recaptcha_token)
    }
}

/// `VerifyRequest`: `phone`, `code` (4..8) and `recaptcha_token`.
#[derive(Clone, Debug, PartialEq)]
pub struct VerifyRequest {
    pub phone: String,
    pub code: String,
    pub recaptcha_token: String,
    pub fields_set: FieldsSet,
}

impl Model for VerifyRequest {
    const TITLE: &'static str = "VerifyRequest";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let phone = e.required(map, "phone", |e, v| e.text(v, Text::ANY));
        let code = e.required(map, "code", |e, v| e.text(v, Text::len(4, 8)));
        let token = e.given(map, "recaptcha_token", false, |e, v| e.text(v, RECAPTCHA));
        e.extras(map, &["phone", "code", "recaptcha_token"]);
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        Some(VerifyRequest {
            phone: set.req("phone", phone?),
            code: set.req("code", code?),
            recaptcha_token: set.or("recaptcha_token", token?, String::new()),
            fields_set: set,
        })
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "phone", &self.phone)
            .of(s, "code", &self.code)
            .of(s, "recaptcha_token", &self.recaptcha_token)
    }
}

/// `SubscriptionCreate`: `ao` and `premise` (at most 40) and `label` (at most 120);
/// `model_post_init` needs `ao` or `premise` not blank.
#[derive(Clone, Debug, PartialEq)]
pub struct SubscriptionCreate {
    pub ao: String,
    pub premise: String,
    pub label: String,
    pub fields_set: FieldsSet,
}

impl Model for SubscriptionCreate {
    const TITLE: &'static str = "SubscriptionCreate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let ao = e.given(map, "ao", false, |e, v| e.text(v, Text::len(0, 40)));
        let premise = e.given(map, "premise", false, |e, v| e.text(v, Text::len(0, 40)));
        let label = e.given(map, "label", false, |e, v| e.text(v, Text::len(0, 120)));
        e.extras(map, &["ao", "premise", "label"]);
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        let model = SubscriptionCreate {
            ao: set.or("ao", ao?, String::new()),
            premise: set.or("premise", premise?, String::new()),
            label: set.or("label", label?, String::new()),
            fields_set: set,
        };
        let checked = if strip(&model.ao).is_empty() && strip(&model.premise).is_empty() {
            Err("Вкажіть ao або premise")
        } else {
            Ok(model)
        };
        after(e, checked)
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "ao", &self.ao)
            .of(s, "premise", &self.premise)
            .of(s, "label", &self.label)
    }
}

/// `NotificationsUpdate`: `enabled` and `at_night`, both required `StrictBool`.
#[derive(Clone, Debug, PartialEq)]
pub struct NotificationsUpdate {
    pub enabled: bool,
    pub at_night: bool,
}

impl Model for NotificationsUpdate {
    const TITLE: &'static str = "NotificationsUpdate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        notifications(e, value, Self::TITLE)
            .map(|(enabled, at_night)| NotificationsUpdate { enabled, at_night })
    }

    fn dump(&self) -> Dump {
        Dump::default().field("enabled", &self.enabled, true).field(
            "at_night",
            &self.at_night,
            true,
        )
    }
}

/// The two required `StrictBool` fields `enabled` and `at_night` (also yasno_api's
/// `NotificationsUpdate`).
pub(crate) fn notifications(
    e: &mut Errors<'_>,
    value: &PyValue,
    title: &str,
) -> Option<(bool, bool)> {
    let map = e.model(value, title)?;
    let before = e.count();
    let enabled = e.required(map, "enabled", |e, v| e.bool(v));
    let at_night = e.required(map, "at_night", |e, v| e.bool(v));
    e.extras(map, &["enabled", "at_night"]);
    if e.count() > before {
        return None;
    }
    Some((enabled?, at_night?))
}
