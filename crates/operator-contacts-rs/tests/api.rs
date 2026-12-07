//! The typed API of operator_contacts.py (`operator_contacts_rs::port::api`) on cases checked
//! against the original with a stand-in object for the source (`types.SimpleNamespace(id=..,
//! url=..)`), including the ValueError of urlsplit that a validated Source cannot reach.

use operator_contacts_rs::port::api::{CONTACTS, VERIFIED_AT, operator_contacts};

#[test]
fn reviewed_operator_on_its_own_host() {
    let answer = operator_contacts("dtek-kyiv", "https://www.dtek-kem.com.ua/ua/shutdowns")
        .expect("valid URL");
    assert_eq!(answer.status, "available");
    assert_eq!(answer.phones, ["0800501588", "+380442021588"]);
    assert_eq!(answer.verified_at, Some(VERIFIED_AT));
    assert!(answer.note.starts_with("Контакти оператора"));
    let page_only = operator_contacts("mykolaiv", "https://WWW.Energy.MK.ua/").expect("valid URL");
    assert_eq!((page_only.status, page_only.phones.len()), ("available", 0));
    assert!(page_only.note.starts_with("Перевірене офіційне"));
    assert_eq!(
        operator_contacts("dtek-donetsk", "https://dtek-dem.com.ua")
            .expect("valid")
            .status,
        "available"
    );
}

#[test]
fn no_inherited_contacts() {
    for (id, url) in [
        ("dtek-kyiv", "https://\u{212a}.x/"),
        ("dtek-kyiv", "https://user@"),
        ("dtek-kyiv", "https://www.dtek-krem.com.ua/"),
        ("nope", "https://www.dtek-kem.com.ua/"),
    ] {
        let answer = operator_contacts(id, url).expect("valid URL");
        assert_eq!((answer.status, answer.source_id), ("not_available", id));
        assert_eq!(
            (
                answer.operator_name,
                answer.contact_page_url,
                answer.verified_at
            ),
            (None, None, None)
        );
        assert!(answer.phones.is_empty());
    }
}

#[test]
fn invalid_url_raises_for_any_source() {
    assert!(operator_contacts("dtek-kyiv", "https://[::1").is_err());
    assert!(operator_contacts("nope", "https://[::1").is_err());
}

#[test]
fn answer_keeps_the_original_key_order() {
    let answer = operator_contacts("dtek-odesa", "https://dtek-oem.com.ua").expect("valid URL");
    let json = serde_json::to_value(answer).expect("serializable");
    let keys: Vec<&str> = json
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "status",
            "source_id",
            "operator_name",
            "contact_page_url",
            "phones",
            "verified_at",
            "note"
        ]
    );
    assert_eq!(CONTACTS.len(), 6);
}
