//! The typed Rust API (`port::api`) on the scenarios of tests/test_sources.py. The wrappers, which
//! call it, are proved against the original by the recorded cases; these check what the wrappers
//! do not show: the typed `Settings` of `settings_for` and the interval kept as Python had it.

use config_rs::port::api::Settings;
use py_value::{PyInt, PyValue};
use sources_rs::port::api::{self, Interval, Source};
use std::collections::HashMap;
use std::path::Path;

fn settings(vars: &[(&str, &str)]) -> Settings {
    let vars: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Settings::from_vars(&vars, Path::new("/project")).expect("settings")
}

#[test]
fn builtin_sources_and_legacy_url_override() {
    let settings = settings(&[("DTEK_SOURCE_URL", "https://example.com/shutdowns")]);
    let sources = api::load_sources(&settings).expect("catalog");
    assert_eq!(sources.len(), 24);
    assert_eq!(sources["dtek-kyiv"].url, settings.source_url);
    assert_eq!(
        sources["dtek-odesa"].url,
        "https://www.dtek-oem.com.ua/ua/shutdowns"
    );
    let adapters: std::collections::BTreeSet<&str> =
        sources.values().map(|s| s.adapter.as_str()).collect();
    assert_eq!(
        adapters.into_iter().collect::<Vec<_>>(),
        ["dtek", "mykolaiv", "oe_outage"]
    );
    assert_eq!(
        sources["mykolaiv"]
            .settings_for(&settings, Path::new("/project"))
            .expect("ok")
            .fetcher,
        "http"
    );
    let oe: Vec<&Source> = sources
        .values()
        .filter(|s| s.adapter == "oe_outage")
        .collect();
    assert_eq!(oe.len(), 18);
    assert_eq!(sources["mykolaiv"].region, "mykolaiv");
    assert_eq!(sources["eos-mykolaiv"].region, "mykolaiv_eos");
    assert!(
        sources["oe-zhytomyr"]
            .url
            .ends_with("/Zhytomyroblenergo.json")
    );
    // An int interval stays an int (JSON `300`, not `300.0`), where Settings holds a float.
    assert_eq!(
        oe[0].poll_interval_for(&settings),
        Interval::Int(PyInt::Small(300))
    );
    assert_eq!(
        sources["dtek-kyiv"].poll_interval_for(&settings),
        Interval::Float(60.0)
    );
    assert_eq!(
        oe[0]
            .settings_for(&settings, Path::new("/project"))
            .expect("ok")
            .poll_interval,
        300.0
    );
}

#[test]
fn source_specific_settings() {
    let settings = settings(&[]);
    let mut fields = api::builtin_sources()[1].public();
    fields.insert("poll_interval".into(), PyValue::Int(PyInt::Small(120)));
    fields.insert("fetcher".into(), PyValue::Str("http".into()));
    let source = Source::new(fields).expect("valid");
    assert_eq!(source.fetcher.as_deref(), Some("http"));
    let effective = source
        .settings_for(&settings, Path::new("/project"))
        .expect("ok");
    assert_eq!(effective.source_url, source.url);
    assert_eq!(effective.poll_interval, 120.0);
    assert_eq!(effective.fetcher, "http");
    assert_ne!(settings.source_url, source.url);
}

#[test]
fn missing_default_source_and_invalid_fields() {
    let error = api::load_catalog("", "https://x.test", "missing").expect_err("refused");
    assert_eq!(
        error.to_string(),
        "ValueError: Джерело за замовчуванням 'missing' відсутнє в каталозі"
    );
    let kyiv = api::builtin_sources()[0].public();
    for (field, value) in [
        ("enabled", PyValue::Str("false".into())),
        ("url", PyValue::Str("file:///tmp/test".into())),
        ("poll_interval", PyValue::Int(PyInt::Small(0))),
        ("poll_interval", PyValue::Float(f64::NAN)),
        ("id", PyValue::Str("invalid/id".into())),
        ("fetcher", PyValue::Str("unknown".into())),
    ] {
        let mut fields = kyiv.clone();
        fields.insert(field.into(), value);
        assert_eq!(Source::new(fields).expect_err(field).class, "ValueError");
    }
    let mut big = kyiv.clone();
    big.insert(
        "poll_interval".into(),
        PyValue::Int(PyInt::Big(format!("1{}", "0".repeat(400)))),
    );
    assert_eq!(
        Source::new(big).expect_err("overflow").to_string(),
        "OverflowError: int too large to convert to float"
    );
}
