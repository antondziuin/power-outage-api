//! The Rust port of `app/regional_address.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: `clean`, `gpv_code`, `split_houses`, the HTML, xlsx and CSV
//! readers, [`api::CatalogBuilder`], [`api::HouseCollector`] and [`api::RegionalAddressClient`]
//! for every provider of `CLIENTS` ([`api::Provider`]) over proxy-rs's httpx client. Eight
//! functions of the original are bridged as they are; the classes and the static methods stay
//! in Python, and the harness exports below drive them on plain data (their Python twin is
//! `record-env/regional_address_twin.py`, their Rust driver `harness/`).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;

/// Port of `clean` (`regional_address.py:63`).
pub fn clean(value: serde_json::Value) -> Result<String, String> {
    Ok(harness::clean(&value))
}

/// Port of `gpv_code` (`regional_address.py:72`).
pub fn gpv_code(
    queue: serde_json::Value,
    subqueue: Option<serde_json::Value>,
) -> Result<Option<String>, String> {
    Ok(harness::gpv_code(&queue, subqueue.as_ref()))
}

/// Port of `split_houses` (`regional_address.py:191`).
pub fn split_houses(value: serde_json::Value, separators: String) -> Result<Vec<String>, String> {
    harness::split_houses(&value, &separators)
}

/// Port of `hydra_members` (`regional_address.py:198`).
pub fn hydra_members(value: serde_json::Value) -> Result<Vec<serde_json::Value>, String> {
    harness::hydra_members(&value)
}

/// Port of `html_rows` (`regional_address.py:244`).
pub fn html_rows(text: String) -> Result<Vec<Vec<String>>, String> {
    api::html_rows(&text).map_err(|e| e.to_text())
}

/// Port of `select_options` (`regional_address.py:251`): `(value, label)` tuples.
pub fn select_options(text: String, name: String) -> Result<Vec<serde_json::Value>, String> {
    harness::select_options(&text, &name)
}

/// Port of `xlsx_rows` (`regional_address.py:262`).
pub fn xlsx_rows(content: serde_json::Value) -> Result<Vec<Vec<String>>, String> {
    harness::xlsx_rows(&content)
}

/// Port of `unsupported_reason` (`regional_address.py:1054`) on any value: its `region`
/// attribute (an object's), else `""`.
pub fn unsupported_reason(source: serde_json::Value) -> Result<String, String> {
    harness::unsupported_reason(&source)
}

/// Harness export: a `CatalogBuilder` driven by `ops`.
pub fn catalog_script(ops: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::catalog_script(&ops)
}

/// Harness export: a `HouseCollector` driven by `ops`.
pub fn collect_script(ops: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::collect_script(&ops)
}

/// Harness export: `client_class` and `unsupported_reason` of `SimpleNamespace(**attrs)`.
pub fn source_info(attrs: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::source_info(&attrs)
}

/// Harness export: `_iri_id(value)`.
pub fn iri_id(value: serde_json::Value) -> Result<Option<String>, String> {
    harness::iri_id(&value)
}

/// Harness export: `HydraAddressClient._build_catalog(cities, streets)`.
pub fn hydra_catalog(
    cities: serde_json::Value,
    streets: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::hydra_catalog(&cities, &streets)
}

/// Harness export: `HydraAddressClient._rows(<collector>, rows)`; the collector's data.
pub fn hydra_rows(rows: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::hydra_rows(&rows)
}

/// Harness export: `ZaporizhzhiaAddressClient._csv_rows(content)`.
pub fn csv_rows(content: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::csv_rows(&content)
}

/// Harness export: `KhmelnytskyiAddressClient._parse_sheet(content, link)`.
pub fn parse_sheet(
    content: serde_json::Value,
    link: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::parse_sheet(&content, &link)
}

/// Harness export: `ZaporizhzhiaAddressClient._parse_sheets(sheets)`.
pub fn parse_sheets(sheets: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::parse_sheets(&sheets)
}

/// Harness export: `TableAddressClient._build_table(rows)`.
pub fn build_table(rows: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::build_table(&rows)
}

/// Harness export: one provider client over scripted responses (the twin's `client_script`).
pub fn client_script(spec: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::client_script(&spec)
}
