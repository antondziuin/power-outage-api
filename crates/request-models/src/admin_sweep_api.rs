//! app/admin_sweep_api.py: the bodies of the street sweep routes (start, resume, PATCH) and of
//! the group sweep settings.

use crate::small;
use py_value::PyValue;
use pydantic_compat::{Dump, Errors, FieldsSet, FloatBounds, IntBounds, Model};

/// `street_sweep.MAX_DELAY`.
pub const MAX_DELAY: f64 = 600.0;
/// `street_sweep.MAX_PERIOD` (30 days).
pub const MAX_PERIOD: i64 = 30 * 86400;

/// A `float | None` field with a `mode="before"` `_number_only` validator: a bool or a str is
/// its `ValueError` (`message`), anything else goes to the float validation.
fn number_only(
    e: &mut Errors<'_>,
    value: &PyValue,
    message: &str,
    bounds: FloatBounds,
) -> Option<f64> {
    if matches!(value, PyValue::Bool(_) | PyValue::Str(_)) {
        e.value_error(message);
        return None;
    }
    e.lax_float(value, bounds)
}

const SWEEP_DELAY: FloatBounds = FloatBounds {
    ge: Some(0.5),
    le: Some(MAX_DELAY),
    allow_inf_nan: false,
    ..FloatBounds::NONE
};

/// `SweepSettingsUpdate`: every field optional and nullable.
#[derive(Clone, Debug, PartialEq)]
pub struct SweepSettingsUpdate {
    pub delay_seconds: Option<f64>,
    pub period_seconds: Option<i64>,
    pub use_proxy: Option<bool>,
    pub fields_set: FieldsSet,
}

const SETTINGS: [&str; 3] = ["delay_seconds", "period_seconds", "use_proxy"];

/// The three fields of `SweepSettingsUpdate`, in order, into `set`.
fn settings(e: &mut Errors<'_>, map: &pydantic_compat::Map) -> Option<SweepSettingsUpdate> {
    let delay = e.given(map, "delay_seconds", true, |e, v| {
        number_only(e, v, "Пауза має бути числом", SWEEP_DELAY)
    });
    let period = e.given(map, "period_seconds", true, |e, v| {
        e.strict_int(v, IntBounds::range(0, i128::from(MAX_PERIOD)))
    });
    let use_proxy = e.given(map, "use_proxy", true, |e, v| e.bool(v));
    let mut set = FieldsSet::default();
    Some(SweepSettingsUpdate {
        delay_seconds: set.opt("delay_seconds", delay?),
        period_seconds: set.opt("period_seconds", period?).map(small),
        use_proxy: set.opt("use_proxy", use_proxy?),
        fields_set: set,
    })
}

impl Model for SweepSettingsUpdate {
    const TITLE: &'static str = "SweepSettingsUpdate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let model = settings(e, map);
        e.extras(map, &SETTINGS);
        (e.count() == before).then_some(model).flatten()
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "delay_seconds", &self.delay_seconds)
            .of(s, "period_seconds", &self.period_seconds)
            .of(s, "use_proxy", &self.use_proxy)
    }
}

/// `SweepStartRequest(SweepSettingsUpdate)`: the settings, then `restart: StrictBool = False`.
#[derive(Clone, Debug, PartialEq)]
pub struct SweepStartRequest {
    pub settings: SweepSettingsUpdate,
    pub restart: bool,
    /// Whether `restart` is in `model_fields_set` (the others are in `settings.fields_set`).
    pub restart_set: bool,
}

impl Model for SweepStartRequest {
    const TITLE: &'static str = "SweepStartRequest";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let settings = settings(e, map);
        let restart = e.given(map, "restart", false, |e, v| e.bool(v));
        e.extras(map, &[SETTINGS[0], SETTINGS[1], SETTINGS[2], "restart"]);
        if e.count() > before {
            return None;
        }
        let restart = restart?;
        Some(SweepStartRequest {
            settings: settings?,
            restart_set: restart.is_set(),
            restart: restart.into_option().unwrap_or(false),
        })
    }

    fn dump(&self) -> Dump {
        let mut dump = self.settings.dump();
        dump = dump.field("restart", &self.restart, self.restart_set);
        dump
    }
}

/// `GroupSweepSettingsUpdate`: `enabled: StrictBool | None`, and `delay_seconds: float | None`
/// (1..600, finite, a number only).
#[derive(Clone, Debug, PartialEq)]
pub struct GroupSweepSettingsUpdate {
    pub enabled: Option<bool>,
    pub delay_seconds: Option<f64>,
    pub fields_set: FieldsSet,
}

impl Model for GroupSweepSettingsUpdate {
    const TITLE: &'static str = "GroupSweepSettingsUpdate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let enabled = e.given(map, "enabled", true, |e, v| e.bool(v));
        let bounds = FloatBounds {
            ge: Some(1.0),
            le: Some(600.0),
            allow_inf_nan: false,
            ..FloatBounds::NONE
        };
        let delay = e.given(map, "delay_seconds", true, |e, v| {
            number_only(e, v, "Затримка має бути числом", bounds)
        });
        e.extras(map, &["enabled", "delay_seconds"]);
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        Some(GroupSweepSettingsUpdate {
            enabled: set.opt("enabled", enabled?),
            delay_seconds: set.opt("delay_seconds", delay?),
            fields_set: set,
        })
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "enabled", &self.enabled)
            .of(s, "delay_seconds", &self.delay_seconds)
    }
}
