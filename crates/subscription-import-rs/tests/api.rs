//! The typed Rust API on what the recorded scripts reach only through the harness: the system
//! clock, a manager and authenticator of the caller's own, the rollback of a conflict, and the
//! validation errors as `ErrorDetail` values. Expected values were computed with CPython 3.13 and
//! pydantic 2.12.5.

use db_rs::port::api::Database;
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use sources_rs::port::api::{Source, builtin_sources};
use std::sync::Arc;
use subscription_import_rs::port::api::{
    Authorize, ImportError, Issue, Manager, SubscriptionImporter, group,
    model::{ErrorDetail, Loc, validate_address, validate_import},
};

struct Sources(Vec<Source>);

impl Manager for Sources {
    fn source(&self, source_id: &str) -> Option<Source> {
        self.0.iter().find(|s| s.id == source_id).cloned()
    }

    fn supported(&self, source_id: &str) -> bool {
        source_id.starts_with("dtek-")
    }
}

/// Lowers every quota inside the transaction, as a concurrent admin change would.
struct Auth;

impl Authorize for Auth {
    fn authorize_mutation(
        &self,
        conn: &Connection,
        _client_id: &str,
        token: &str,
        _scope: &str,
    ) -> Result<(), PyError> {
        if token == "lower" {
            let changed = conn.execute("UPDATE client_users SET address_limit=0", []);
            changed.map_err(|e| PyError::new("OperationalError", e.to_string()))?;
        }
        Ok(())
    }
}

fn parse(text: &str) -> PyValue {
    py_value::loads(text).unwrap_or_else(|e| unreachable!("{e:?}"))
}

fn importer() -> SubscriptionImporter<Sources, Auth> {
    let db = Database::open(":memory:", "dtek-kyiv").ok().map(Arc::new);
    let db = db.unwrap_or_else(|| unreachable!("an in-memory database opens"));
    let made = db.transaction(|conn| {
        let schema =
            "CREATE TABLE integration_clients (id TEXT PRIMARY KEY, allowed_sources TEXT NOT NULL)";
        let run = |sql: &str| conn.execute(sql, []).map(drop);
        let projection = "CREATE TABLE integration_addresses (address_id TEXT PRIMARY KEY,
            source_id TEXT, settlement TEXT, street TEXT, building TEXT)";
        run(schema)
            .and_then(|()| run(projection))
            .and_then(|()| run("INSERT INTO integration_clients VALUES ('c1', '[\"dtek-kyiv\"]')"))
            .map_err(|e| PyError::new("OperationalError", e.to_string()))
    });
    made.unwrap_or_else(|e| unreachable!("{e}"));
    let made = SubscriptionImporter::new(Sources(builtin_sources()), Auth, db);
    made.unwrap_or_else(|e| unreachable!("{e}"))
}

fn body(
    dry_run: bool,
    buildings: &[&str],
) -> subscription_import_rs::port::api::SubscriptionImport {
    let items: Vec<String> = buildings
        .iter()
        .map(|b| {
            format!(
                r#"{{"source_id": "dtek-kyiv", "street": "вул. Тестова", "building": "{b}", "external_ids": ["x-{b}"]}}"#
            )
        })
        .collect();
    let text = format!(
        r#"{{"dry_run": {dry_run}, "addresses": [{}]}}"#,
        items.join(",")
    );
    validate_import(&parse(&text)).unwrap_or_else(|e| unreachable!("{e:?}"))
}

#[test]
fn errors_come_in_pydantic_order_with_their_locations() {
    let value = parse(
        r#"{"addresses": [1, {"source_id": "Ab", "building": "", "external_ids": [2], "z": 0}, {}], "x": 1}"#,
    );
    let Err(error) = validate_import(&value) else {
        unreachable!("the body is invalid")
    };
    let at = |path: &[&str], index: Option<usize>| -> Vec<Loc> {
        let mut loc: Vec<Loc> = vec![Loc::Key("addresses".into())];
        loc.extend(index.map(Loc::Index));
        loc.extend(path.iter().map(|p| Loc::Key((*p).into())));
        loc
    };
    let detail = |kind, loc, msg: &str| ErrorDetail {
        kind,
        loc,
        msg: msg.to_string(),
    };
    let mut ids = at(&["external_ids"], Some(1));
    ids.push(Loc::Index(0));
    let expected = vec![
        detail(
            "model_type",
            at(&[], Some(0)),
            "Input should be a valid dictionary or instance of ImportAddress",
        ),
        detail(
            "string_pattern_mismatch",
            at(&["source_id"], Some(1)),
            "String should match pattern '^[a-z0-9][a-z0-9_-]*$'",
        ),
        detail(
            "string_too_short",
            at(&["building"], Some(1)),
            "String should have at least 1 character",
        ),
        detail("string_type", ids, "Input should be a valid string"),
        detail(
            "extra_forbidden",
            at(&["z"], Some(1)),
            "Extra inputs are not permitted",
        ),
        detail("missing", at(&["source_id"], Some(2)), "Field required"),
        detail("missing", at(&["building"], Some(2)), "Field required"),
        detail("missing", at(&["external_ids"], Some(2)), "Field required"),
        detail(
            "extra_forbidden",
            vec![Loc::Key("x".into())],
            "Extra inputs are not permitted",
        ),
    ];
    assert_eq!(error.title, "SubscriptionImport");
    assert_eq!(error.errors, expected);
    let one = validate_address(&parse(
        r#"{"source_id": "a", "building": "1", "external_ids": [" "], "street": "s"}"#,
    ));
    let message = one.map_err(|e| e.to_error().to_string());
    assert_eq!(
        message,
        Err(r#"ValidationError: ImportAddress: [{"loc":[],"msg":"Value error, Некоректний зовнішній ідентифікатор підписки","type":"value_error"}]"#.to_string())
    );
}

#[test]
fn groups_share_exact_keys_and_report_conflicting_external_ids() {
    let value = parse(
        r#"{"addresses": [
        {"source_id": "dtek-kyiv", "street": "s", "building": "1", "external_ids": ["b", "a"], "enabled": false, "label": "first"},
        {"source_id": "dtek-kyiv", "street": "s", "building": "2", "external_ids": ["a"]},
        {"source_id": "dtek-kyiv", "street": "s", "building": "1", "external_ids": ["a", "c"], "label": "second"}]}"#,
    );
    let request = validate_import(&value).unwrap_or_else(|e| unreachable!("{e:?}"));
    let (groups, issues) = group(&request.addresses);
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].external_ids, ["b", "a", "c"]);
    assert!(groups[0].enabled && groups[0].label == "first");
    assert_eq!(issues, [Issue::ExternalIdConflict("a".to_string())]);
}

#[test]
fn apply_writes_on_the_system_clock_and_a_conflict_rolls_back_the_transaction() {
    let importer = importer();
    let id = PyValue::Int(PyInt::Small(123));
    let preview = importer.run(&id, &body(true, &["1"]), "c1", "t");
    let preview = preview.unwrap_or_else(|e| unreachable!("{:?}", e));
    assert!(preview.can_apply && preview.user_id == PyValue::Null);
    let applied = importer.run(&id, &body(false, &["1"]), "c1", "t");
    let applied = applied.unwrap_or_else(|e| unreachable!("{:?}", e));
    assert!(matches!(applied.user_id, PyValue::Int(_)));
    assert!(matches!(
        applied.subscriptions[0].user_subscription_id,
        PyValue::Int(_)
    ));
    // The authenticator lowers the quota to 0 inside the transaction: the import conflicts
    // and the lowered quota is rolled back with it.
    let conflict = importer.run(&id, &body(false, &["1", "2"]), "c1", "lower");
    let Err(ImportError::Conflict(report)) = conflict else {
        unreachable!("the quota is exceeded")
    };
    assert_eq!(report.address_limit, 0);
    let limit = importer
        .db
        .read(|conn| {
            let sql = "SELECT address_limit FROM client_users";
            conn.query_row(sql, [], |row| row.get::<_, i64>(0))
                .map_err(|e| PyError::new("OperationalError", e.to_string()))
        })
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert_eq!(limit, 3);
}
