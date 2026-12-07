//! app/yasno_api.py: the bodies of the YASNO routes and the `OutageQuery` query model.

use crate::kd_api::notifications;
use crate::small;
use py_value::{PyInt, PyValue};
use pydantic_compat::{Dump, Errors, FieldsSet, IntBounds, Model, Text};

/// `db.MAX_SQL_INT` (2**63 - 1).
pub const MAX_SQL_INT: i64 = i64::MAX;

/// `AddressCreate`: five ids (`StrictInt`, 0..MAX_SQL_INT) and `label` (at most 120).
#[derive(Clone, Debug, PartialEq)]
pub struct AddressCreate {
    pub region_id: i64,
    pub dso_id: i64,
    pub city_id: i64,
    pub street_id: i64,
    pub house_id: i64,
    pub label: String,
    pub fields_set: FieldsSet,
}

const IDS: [&str; 5] = ["region_id", "dso_id", "city_id", "street_id", "house_id"];

impl Model for AddressCreate {
    const TITLE: &'static str = "AddressCreate";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let bounds = IntBounds::range(0, i128::from(MAX_SQL_INT));
        let ids = IDS.map(|name| e.required(map, name, |e, v| e.strict_int(v, bounds)));
        let label = e.given(map, "label", false, |e, v| e.text(v, Text::len(0, 120)));
        e.extras(map, &[IDS[0], IDS[1], IDS[2], IDS[3], IDS[4], "label"]);
        if e.count() > before {
            return None;
        }
        let [region, dso, city, street, house] = ids;
        let mut set = FieldsSet::default();
        Some(AddressCreate {
            region_id: small(set.req("region_id", region?)),
            dso_id: small(set.req("dso_id", dso?)),
            city_id: small(set.req("city_id", city?)),
            street_id: small(set.req("street_id", street?)),
            house_id: small(set.req("house_id", house?)),
            label: set.or("label", label?, String::new()),
            fields_set: set,
        })
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "region_id", &self.region_id)
            .of(s, "dso_id", &self.dso_id)
            .of(s, "city_id", &self.city_id)
            .of(s, "street_id", &self.street_id)
            .of(s, "house_id", &self.house_id)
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

/// `OutageQuery`: `region_id` and `dso_id` (lax `int | None`, unbounded: a query text such as
/// `"25"` is read as pydantic reads it), `group` and `subgroup` (at most 64), all nullable.
#[derive(Clone, Debug, PartialEq)]
pub struct OutageQuery {
    pub region_id: Option<PyInt>,
    pub dso_id: Option<PyInt>,
    pub group: Option<String>,
    pub subgroup: Option<String>,
    pub fields_set: FieldsSet,
}

impl Model for OutageQuery {
    const TITLE: &'static str = "OutageQuery";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let int = |e: &mut Errors<'_>, v: &PyValue| e.lax_int(v, IntBounds::NONE);
        let region = e.given(map, "region_id", true, int);
        let dso = e.given(map, "dso_id", true, int);
        let text = |e: &mut Errors<'_>, v: &PyValue| e.text(v, Text::len(0, 64));
        let group = e.given(map, "group", true, text);
        let subgroup = e.given(map, "subgroup", true, text);
        e.extras(map, &["region_id", "dso_id", "group", "subgroup"]);
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        Some(OutageQuery {
            region_id: set.opt("region_id", region?),
            dso_id: set.opt("dso_id", dso?),
            group: set.opt("group", group?),
            subgroup: set.opt("subgroup", subgroup?),
            fields_set: set,
        })
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "region_id", &self.region_id)
            .of(s, "dso_id", &self.dso_id)
            .of(s, "group", &self.group)
            .of(s, "subgroup", &self.subgroup)
    }
}
