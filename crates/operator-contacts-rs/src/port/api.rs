//! The Rust API of `operator_contacts.py`: reviewed public contacts of the distribution operator
//! of a source (GLOSSARY: `Source`, `SourceId`), with no network call at read time. A source gets
//! the contacts only while its schedule URL still points at the operator's own host, so a
//! reconfigured source never inherits a phone number.

use py_net::urlsplit::{UrlError, urlsplit};
use serde::Serialize;

/// One reviewed operator: the schedule hosts expected for the source, the operator's name, its
/// official contact page and the verified phones (operator_contacts.py:12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Operator {
    pub hosts: &'static [&'static str],
    pub name: &'static str,
    pub contact_page_url: &'static str,
    pub phones: &'static [&'static str],
}

/// `_CONTACTS` (operator_contacts.py:12), by source id. Donetsk and Mykolaiv have an official
/// page but no phone that could be verified.
pub const CONTACTS: [(&str, Operator); 6] = [
    (
        "dtek-kyiv",
        Operator {
            hosts: &["dtek-kem.com.ua"],
            name: "ДТЕК Київські електромережі",
            contact_page_url: "https://www.dtek-kem.com.ua/ua/contacts",
            phones: &["0800501588", "+380442021588"],
        },
    ),
    (
        "dtek-kyiv-oblast",
        Operator {
            hosts: &["dtek-krem.com.ua"],
            name: "ДТЕК Київські регіональні електромережі",
            contact_page_url: "https://www.dtek-krem.com.ua/ua/contacts",
            phones: &["0800400740", "+380444590740"],
        },
    ),
    (
        "dtek-dnipro",
        Operator {
            hosts: &["dtek-dnem.com.ua"],
            name: "ДТЕК Дніпровські електромережі",
            contact_page_url: "https://www.dtek-dnem.com.ua/ua/contacts",
            phones: &["0800301497", "+380567909900"],
        },
    ),
    (
        "dtek-odesa",
        Operator {
            hosts: &["dtek-oem.com.ua"],
            name: "ДТЕК Одеські електромережі",
            contact_page_url: "https://www.dtek-oem.com.ua/ua/contacts",
            phones: &["0800409090", "+380487059090"],
        },
    ),
    (
        "dtek-donetsk",
        Operator {
            hosts: &["dtek-dem.com.ua"],
            name: "ДТЕК Донецькі електромережі",
            contact_page_url: "https://www.dtek-dem.com.ua/ua/contacts",
            phones: &[],
        },
    ),
    (
        "mykolaiv",
        Operator {
            hosts: &["off.energy.mk.ua", "energy.mk.ua"],
            name: "Миколаївобленерго",
            contact_page_url: "https://www.energy.mk.ua/",
            phones: &[],
        },
    ),
];

/// The date the contacts were checked on the official pages.
pub const VERIFIED_AT: &str = "2026-11-11";
const NOTE_NOT_AVAILABLE: &str =
    "Для цього джерела немає перевірених контактів оператора. Не вигадуйте номер телефону.";
const NOTE_PHONES: &str = "Контакти оператора розподілу для звернень про відсутність електроенергії. Номери перевірені на офіційній сторінці; дата перевірки не є перевіркою стану вашої адреси.";
const NOTE_PAGE_ONLY: &str =
    "Перевірене офіційне посилання. Номер телефону не підтверджено; відкрийте сайт оператора.";

/// The answer of `operator_contacts(source)`, with the original's keys in its order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorContacts<'a> {
    /// `"available"` or `"not_available"`.
    pub status: &'static str,
    pub source_id: &'a str,
    pub operator_name: Option<&'static str>,
    pub contact_page_url: Option<&'static str>,
    pub phones: Vec<&'static str>,
    pub verified_at: Option<&'static str>,
    pub note: &'static str,
}

/// `operator_contacts(source)` (operator_contacts.py:28) for a source's id and schedule URL.
/// `Err` where `urlsplit(url)` raises `ValueError`.
pub fn operator_contacts<'a>(
    source_id: &'a str,
    url: &str,
) -> Result<OperatorContacts<'a>, UrlError> {
    let operator = CONTACTS
        .iter()
        .find(|(id, _)| *id == source_id)
        .map(|(_, operator)| operator);
    let host = urlsplit(url)?.hostname().unwrap_or_default().to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    Ok(match operator {
        Some(operator) if operator.hosts.contains(&host) => OperatorContacts {
            status: "available",
            source_id,
            operator_name: Some(operator.name),
            contact_page_url: Some(operator.contact_page_url),
            phones: operator.phones.to_vec(),
            verified_at: Some(VERIFIED_AT),
            note: if operator.phones.is_empty() {
                NOTE_PAGE_ONLY
            } else {
                NOTE_PHONES
            },
        },
        _ => OperatorContacts {
            status: "not_available",
            source_id,
            operator_name: None,
            contact_page_url: None,
            phones: Vec::new(),
            verified_at: None,
            note: NOTE_NOT_AVAILABLE,
        },
    })
}
