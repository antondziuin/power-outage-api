//! The response models of the street sweep routes (app/admin_sweep_api.py:45-238), as
//! fastapi-compat's serializer writes them: `response_model=SweepOverview` for `GET ""` and
//! `response_model=SweepSource` for every other route. Fields in `model_fields` order, with the
//! original's annotations and defaults (`tests/models.rs` checks them against the original's
//! `model_fields`, fastapi-compat tests/fixtures/models.json).

use fastapi_compat::serialize::{Default, Field, Model, Type};

/// `response_model=SweepOverview`.
pub static OVERVIEW: Type = Type::Model(&SWEEP_OVERVIEW);
/// `response_model=SweepSource`.
pub static SOURCE: Type = Type::Model(&SWEEP_SOURCE);

const INT: Type = Type::Int { ge: None };
const FLOAT: Type = Type::Float { ge: None };
const OPT_STR: Type = Type::Optional(&Type::Str);
const MODE: Type = Type::Literal(&["all", "missing"]);

macro_rules! field {
    ($name:literal, $kind:expr) => {
        Field {
            name: $name,
            kind: &$kind,
            default: Default::Required,
        }
    };
    ($name:literal, $kind:expr, $default:expr) => {
        Field {
            name: $name,
            kind: &$kind,
            default: $default,
        }
    };
}

pub static SWEEP_MODE_SECONDS: Model = Model {
    name: "SweepModeSeconds",
    fields: &[field!("all", INT), field!("missing", INT)],
};
pub static SWEEP_LIMITS: Model = Model {
    name: "SweepLimits",
    fields: &[
        field!("min_delay_seconds", FLOAT),
        field!("max_delay_seconds", FLOAT),
        field!("default_delay_seconds", FLOAT),
        field!("min_period_seconds", Type::Model(&SWEEP_MODE_SECONDS)),
        field!("max_period_seconds", INT),
        field!("default_period_seconds", Type::Model(&SWEEP_MODE_SECONDS)),
    ],
};
pub static SWEEP_CATALOG: Model = Model {
    name: "SweepCatalog",
    fields: &[
        field!("revision", Type::Optional(&INT), Default::Null),
        field!("streets_total", INT),
        field!("streets_with_data", INT),
        field!("streets_without_data", INT),
        field!("never_attempted", INT),
        field!("failed_without_data", INT),
        field!("covered_streets", INT),
        field!("houses_known", INT),
        field!("counted_at", Type::Str),
    ],
};
pub static SWEEP_CATALOG_COLLECTION: Model = Model {
    name: "SweepCatalogCollection",
    fields: &[
        field!("automatic", Type::Bool),
        field!("interval_seconds", FLOAT),
        field!("running", Type::Bool),
        field!("last_attempt_at", OPT_STR, Default::Null),
        field!("last_success_at", OPT_STR, Default::Null),
        field!("last_error", OPT_STR, Default::Null),
    ],
};
pub static SWEEP_PROVIDER_STATE: Model = Model {
    name: "SweepProviderState",
    fields: &[
        field!("paused", Type::Bool),
        field!("paused_for_seconds", FLOAT),
        field!("resume_at", OPT_STR, Default::Null),
        field!("last_error", OPT_STR, Default::Null),
        field!("slowdown", FLOAT),
        field!("consecutive_failures", INT),
        field!("backoff_until", OPT_STR, Default::Null),
        field!("using_proxy", Type::Bool),
    ],
};
pub static SWEEP_SETTINGS: Model = Model {
    name: "SweepSettings",
    fields: &[
        field!("delay_seconds", FLOAT),
        field!("period_seconds", INT),
        field!("use_proxy", Type::Bool),
    ],
};
pub static SWEEP_PROGRESS: Model = Model {
    name: "SweepProgress",
    fields: &[
        field!("started_at", Type::Str),
        field!("finished_at", OPT_STR, Default::Null),
        field!("total", INT),
        field!("done", INT),
        field!("ok", INT),
        field!("errors", INT),
        field!("skipped", INT),
        field!("provider_failures", INT),
        field!("houses_found", INT),
        field!("houses_with_groups", INT),
        field!("new_houses", INT),
        field!("new_streets_with_data", INT),
    ],
};
pub static SWEEP_CURRENT: Model = Model {
    name: "SweepCurrent",
    fields: &[
        field!("settlement", Type::Str),
        field!("street", Type::Str),
        field!("started_at", Type::Str),
    ],
};
pub static SWEEP_ERROR: Model = Model {
    name: "SweepError",
    fields: &[
        field!("settlement", Type::Str),
        field!("street", Type::Str),
        field!("at", Type::Str),
        field!("kind", Type::Str),
        field!("message", Type::Str),
    ],
};
pub static SWEEP_TOTALS: Model = Model {
    name: "SweepTotals",
    fields: &[
        field!("requests", INT),
        field!("ok", INT),
        field!("errors", INT),
        field!("houses", INT),
        field!("new_houses", INT),
    ],
};
pub static SWEEP_JOB: Model = Model {
    name: "SweepJob",
    fields: &[
        field!("mode", MODE),
        field!(
            "state",
            Type::Literal(&["idle", "running", "waiting", "paused"])
        ),
        field!(
            "paused_reason",
            Type::Optional(&Type::Literal(&[
                "operator",
                "provider_failures",
                "source_disabled"
            ])),
            Default::Null
        ),
        field!(
            "phase",
            Type::Optional(&Type::Literal(&[
                "starting",
                "requesting",
                "pacing",
                "provider_paused",
                "backoff",
                "proxy_session",
                "waiting_catalog"
            ])),
            Default::Null
        ),
        field!("settings", Type::Model(&SWEEP_SETTINGS)),
        field!("effective_delay_seconds", FLOAT),
        field!(
            "progress",
            Type::Optional(&Type::Model(&SWEEP_PROGRESS)),
            Default::Null
        ),
        field!(
            "last_pass",
            Type::Optional(&Type::Model(&SWEEP_PROGRESS)),
            Default::Null
        ),
        field!(
            "current",
            Type::Optional(&Type::Model(&SWEEP_CURRENT)),
            Default::Null
        ),
        field!("eta_seconds", Type::Optional(&FLOAT), Default::Null),
        field!("estimated_finish_at", OPT_STR, Default::Null),
        field!("next_request_at", OPT_STR, Default::Null),
        field!("next_pass_at", OPT_STR, Default::Null),
        field!(
            "last_error",
            Type::Optional(&Type::Model(&SWEEP_ERROR)),
            Default::Null
        ),
        field!(
            "recent_errors",
            Type::List(&Type::Model(&SWEEP_ERROR)),
            Default::EmptyList
        ),
        field!("totals", Type::Model(&SWEEP_TOTALS)),
        field!("updated_at", OPT_STR, Default::Null),
    ],
};
pub static SWEEP_JOBS: Model = Model {
    name: "SweepJobs",
    fields: &[
        field!("all", Type::Model(&SWEEP_JOB)),
        field!("missing", Type::Model(&SWEEP_JOB)),
    ],
};
pub static GROUP_SWEEP_SETTINGS: Model = Model {
    name: "GroupSweepSettings",
    fields: &[
        field!("enabled", Type::Bool),
        field!("delay_seconds", FLOAT),
    ],
};
pub static GROUP_SWEEP_COVERAGE: Model = Model {
    name: "GroupSweepCoverage",
    fields: &[
        field!("dtek_houses", INT),
        field!("yasno_houses", INT),
        field!("yasno_only_houses", INT),
        field!("shared_houses", INT),
        field!("total_houses", INT),
        field!("contribution_percent", FLOAT),
        field!("counted_at", Type::Str),
        field!("dtek_streets", INT),
        field!("yasno_streets", INT),
        field!("total_streets", INT),
        field!("task_contribution_percent", FLOAT),
    ],
};
pub static GROUP_SWEEP_CURRENT: Model = Model {
    name: "GroupSweepCurrent",
    fields: &[
        field!("street", Type::Str),
        field!("building", OPT_STR, Default::Null),
    ],
};
pub static GROUP_SWEEP_STATUS: Model = Model {
    name: "GroupSweepStatus",
    fields: &[
        field!("enabled", Type::Bool),
        field!("settings", Type::Model(&GROUP_SWEEP_SETTINGS)),
        field!("coverage", Type::Model(&GROUP_SWEEP_COVERAGE)),
        field!("modes", Type::List(&MODE), Default::EmptyList),
        field!(
            "state",
            Type::Literal(&["idle", "running", "waiting", "paused", "disabled"])
        ),
        field!(
            "phase",
            Type::Optional(&Type::Literal(&[
                "waiting_catalog",
                "requesting",
                "backoff",
                "starting"
            ])),
            Default::Null
        ),
        field!("cursor_street", OPT_STR, Default::Null),
        field!("cursor_building", OPT_STR, Default::Null),
        field!(
            "current",
            Type::Optional(&Type::Model(&GROUP_SWEEP_CURRENT)),
            Default::Null
        ),
        field!("pass_started_at", OPT_STR, Default::Null),
        field!("pass_finished_at", OPT_STR, Default::Null),
        field!("next_pass_at", OPT_STR, Default::Null),
        field!("streets_done", INT),
        field!("houses_checked", INT),
        field!("groups_found", INT),
        field!("errors", INT),
        field!("last_error", OPT_STR, Default::Null),
        field!("updated_at", OPT_STR, Default::Null),
    ],
};
pub static SWEEP_SOURCE: Model = Model {
    name: "SweepSource",
    fields: &[
        field!("source_id", Type::Str),
        field!("name", Type::Str),
        field!("region", Type::Str),
        field!("enabled", Type::Bool),
        field!("supported", Type::Bool),
        field!("available", Type::Bool),
        field!("unavailable_reason", OPT_STR, Default::Null),
        field!(
            "catalog",
            Type::Optional(&Type::Model(&SWEEP_CATALOG)),
            Default::Null
        ),
        field!(
            "catalog_collection",
            Type::Optional(&Type::Model(&SWEEP_CATALOG_COLLECTION)),
            Default::Null
        ),
        field!("provider_state", Type::Model(&SWEEP_PROVIDER_STATE)),
        field!("requests_per_hour", FLOAT),
        field!("jobs", Type::Model(&SWEEP_JOBS)),
        field!(
            "group_sweep",
            Type::Optional(&Type::Model(&GROUP_SWEEP_STATUS)),
            Default::Null
        ),
    ],
};
pub static SWEEP_OVERVIEW: Model = Model {
    name: "SweepOverview",
    fields: &[
        field!("server_time", Type::Str),
        field!("enabled", Type::Bool),
        field!("limits", Type::Model(&SWEEP_LIMITS)),
        field!("sources", Type::List(&Type::Model(&SWEEP_SOURCE))),
    ],
};
