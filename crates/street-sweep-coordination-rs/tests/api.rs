//! The Rust API on what the recorded scripts do not reach: the default clock and tokens
//! (`utcnow`, `uuid4().hex`), the `release` alias, and `timedelta(seconds=...)` against values
//! CPython 3.13 gives (`python -c "from datetime import timedelta; ..."`, written down here).

use std::sync::Arc;

use db_rs::port::api::Database;
use street_sweep_coordination_rs::port::api::{
    self, Assignment, Claim, StreetSweepCoordination, timedelta_us,
};

#[test]
fn uuid4_hex_has_the_shape_of_a_version_4_uuid() {
    for _ in 0..50 {
        let token = api::uuid4_hex();
        assert_eq!(token.len(), 32);
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert_eq!(&token[12..13], "4");
        assert!("89ab".contains(&token[16..17]));
    }
    assert_ne!(api::uuid4_hex(), api::uuid4_hex());
}

#[test]
fn the_default_clock_and_tokens_claim_and_release() {
    let db = Arc::new(Database::open(":memory:", "dtek-kyiv").expect("open"));
    let coordination = StreetSweepCoordination::new(Arc::clone(&db), None).expect("tables");
    let now = db_rs::port::api::iso(jiff::Timestamp::now());
    let pass = Assignment {
        provider: "proxy",
        mode: "missing",
        generation: 1,
        pass_started_at: &now,
        lease_seconds: api::LEASE_SECONDS,
        valid_after: None,
    };
    let Claim::Claimed(token) = coordination
        .claim("dtek-kyiv", "", "вул. Б", &pass)
        .expect("claim")
    else {
        panic!("not claimed");
    };
    assert_eq!(token.len(), 32);
    let other = coordination
        .claim("dtek-kyiv", "", "вул. Б", &pass)
        .expect("busy");
    assert_eq!(other, Claim::Busy);
    assert!(coordination.renew(&token, 60.0).expect("renew"));
    assert!(coordination.release(&token).expect("release"));
    assert!(!coordination.release(&token).expect("released"));
    let again = coordination
        .claim("dtek-kyiv", "", "вул. Б", &pass)
        .expect("claim");
    assert!(matches!(again, Claim::Claimed(_)));
    let receipts = db.read(|conn| {
        let sql = "SELECT count(*) FROM address_sweep_completed_tasks";
        conn.query_row(sql, [], |row| row.get::<_, i64>(0))
            .map_err(db_rs::port::api::sqlite_error)
    });
    assert_eq!(receipts.expect("count"), 0);
}

#[test]
fn timedelta_rounds_and_refuses_as_cpython() {
    // (seconds, microseconds) from CPython 3.13: timedelta(seconds=x) // timedelta(microseconds=1)
    let exact = [
        (0.5, 500_000),
        (0.0000015, 2),
        (0.0000025, 2),
        (1.0000005, 1_000_001),
        (0.0000005, 0),
        (0.0000035, 4),
        (-0.0000015, -2),
        (-0.0000005, 0),
        (2.5e-7, 0),
        (-86400.5, -86_400_500_000),
        (86399999999999.9, 86_399_999_999_999_906_250),
    ];
    for (seconds, us) in exact {
        let got = timedelta_us(seconds);
        assert_eq!(got.ok(), Some(us), "{seconds}");
    }
    let refused = [
        (f64::NAN, "ValueError: cannot convert float NaN to integer"),
        (
            f64::INFINITY,
            "OverflowError: cannot convert float infinity to integer",
        ),
        (
            8.64e13,
            "OverflowError: days=1000000000; must have magnitude <= 999999999",
        ),
        (
            1e15,
            "OverflowError: Python int too large to convert to C int",
        ),
    ];
    for (seconds, text) in refused {
        let got = timedelta_us(seconds).map_err(|e| e.to_string());
        assert_eq!(got.err().as_deref(), Some(text), "{seconds}");
    }
}

#[test]
fn a_lease_past_the_last_date_is_overflow_error() {
    let now: jiff::Timestamp = "2026-11-11T00:00:00Z".parse().expect("time");
    for seconds in [86399999999999.9, 3e11, -3e11] {
        let got = api::lease_until(now, seconds).map_err(|e| e.to_string());
        assert_eq!(
            got.err().as_deref(),
            Some("OverflowError: date value out of range"),
            "{seconds}"
        );
    }
    // timedelta rounds 0.9999999 s to a whole second, and 0.9999994 s to 999999 us.
    let edge = [0.9999999, 0.9999994].map(|s| api::lease_until(now, s).ok());
    let expected = ["2026-11-11T00:00:01+00:00", "2026-11-11T00:00:00+00:00"];
    assert_eq!(edge, expected.map(|t| Some(t.to_string())));
}
