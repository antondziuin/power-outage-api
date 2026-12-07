//! app/proxy.py: the bodies of the proxy admin routes.

use crate::small;
use py_value::PyValue;
use pydantic_compat::{Dump, Errors, FieldsSet, FloatBounds, IntBounds, Model, Text};

/// `port: int = Field(ge=1, le=65535)` (lax: a bool, an integral float or a numeric text).
const PORT: IntBounds = IntBounds::range(1, 65535);

/// A timeout: `float | None = Field(None, gt=0, le=<max>)` (lax; `inf` and `nan` reach the
/// bounds).
const fn timeout(max: f64) -> FloatBounds {
    FloatBounds {
        gt: Some(0.0),
        le: Some(max),
        ..FloatBounds::NONE
    }
}

/// `ProxyUpdateRequest`: every field optional and nullable; `model_dump(exclude_unset=True)`
/// is what the routes pass on.
#[derive(Clone, Debug, PartialEq)]
pub struct ProxyUpdateRequest {
    pub enabled: Option<bool>,
    pub host: Option<String>,
    pub port: Option<i64>,
    pub proxy_type: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub connect_timeout: Option<f64>,
    pub read_timeout: Option<f64>,
    pub write_timeout: Option<f64>,
    pub fields_set: FieldsSet,
}

const UPDATE_FIELDS: [&str; 9] = [
    "enabled",
    "host",
    "port",
    "proxy_type",
    "username",
    "password",
    "connect_timeout",
    "read_timeout",
    "write_timeout",
];

impl Model for ProxyUpdateRequest {
    const TITLE: &'static str = "ProxyUpdateRequest";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let enabled = e.given(map, "enabled", true, |e, v| e.bool(v));
        let host = e.given(map, "host", true, |e, v| e.text(v, Text::len(1, 255)));
        let port = e.given(map, "port", true, |e, v| e.lax_int(v, PORT));
        let proxy_type = e.given(map, "proxy_type", true, |e, v| e.text(v, Text::ANY));
        let username = e.given(map, "username", true, |e, v| e.text(v, Text::len(0, 255)));
        let password = e.given(map, "password", true, |e, v| e.text(v, Text::len(0, 255)));
        let mut seconds =
            |name: &str, max: f64| e.given(map, name, true, |e, v| e.lax_float(v, timeout(max)));
        let connect = seconds("connect_timeout", 300.0);
        let read = seconds("read_timeout", 600.0);
        let write = seconds("write_timeout", 600.0);
        e.extras(map, &UPDATE_FIELDS);
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        Some(ProxyUpdateRequest {
            enabled: set.opt("enabled", enabled?),
            host: set.opt("host", host?),
            port: set.opt("port", port?).map(small),
            proxy_type: set.opt("proxy_type", proxy_type?),
            username: set.opt("username", username?),
            password: set.opt("password", password?),
            connect_timeout: set.opt("connect_timeout", connect?),
            read_timeout: set.opt("read_timeout", read?),
            write_timeout: set.opt("write_timeout", write?),
            fields_set: set,
        })
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "enabled", &self.enabled)
            .of(s, "host", &self.host)
            .of(s, "port", &self.port)
            .of(s, "proxy_type", &self.proxy_type)
            .of(s, "username", &self.username)
            .of(s, "password", &self.password)
            .of(s, "connect_timeout", &self.connect_timeout)
            .of(s, "read_timeout", &self.read_timeout)
            .of(s, "write_timeout", &self.write_timeout)
    }
}

/// `ProxyPoolCandidateRequest`: `host` (1..255), `port` (lax int, 1..65535), `protocol`
/// (default `"auto"`), `username` and `password` (nullable, at most 255).
#[derive(Clone, Debug, PartialEq)]
pub struct ProxyPoolCandidateRequest {
    pub host: String,
    pub port: i64,
    pub protocol: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub fields_set: FieldsSet,
}

impl Model for ProxyPoolCandidateRequest {
    const TITLE: &'static str = "ProxyPoolCandidateRequest";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let host = e.required(map, "host", |e, v| e.text(v, Text::len(1, 255)));
        let port = e.required(map, "port", |e, v| e.lax_int(v, PORT));
        let protocol = e.given(map, "protocol", false, |e, v| e.text(v, Text::ANY));
        let username = e.given(map, "username", true, |e, v| e.text(v, Text::len(0, 255)));
        let password = e.given(map, "password", true, |e, v| e.text(v, Text::len(0, 255)));
        e.extras(map, &["host", "port", "protocol", "username", "password"]);
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        Some(ProxyPoolCandidateRequest {
            host: set.req("host", host?),
            port: small(set.req("port", port?)),
            protocol: set.or("protocol", protocol?, "auto".to_string()),
            username: set.opt("username", username?),
            password: set.opt("password", password?),
            fields_set: set,
        })
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "host", &self.host)
            .of(s, "port", &self.port)
            .of(s, "protocol", &self.protocol)
            .of(s, "username", &self.username)
            .of(s, "password", &self.password)
    }
}

/// `ProxyPoolImportRequest`: `text` (1..262144) and `protocol` (default `"http"`).
#[derive(Clone, Debug, PartialEq)]
pub struct ProxyPoolImportRequest {
    pub text: String,
    pub protocol: String,
    pub fields_set: FieldsSet,
}

impl Model for ProxyPoolImportRequest {
    const TITLE: &'static str = "ProxyPoolImportRequest";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let text = e.required(map, "text", |e, v| e.text(v, Text::len(1, 262144)));
        let protocol = e.given(map, "protocol", false, |e, v| e.text(v, Text::ANY));
        e.extras(map, &["text", "protocol"]);
        if e.count() > before {
            return None;
        }
        let mut set = FieldsSet::default();
        Some(ProxyPoolImportRequest {
            text: set.req("text", text?),
            protocol: set.or("protocol", protocol?, "http".to_string()),
            fields_set: set,
        })
    }

    fn dump(&self) -> Dump {
        let s = &self.fields_set;
        Dump::default()
            .of(s, "text", &self.text)
            .of(s, "protocol", &self.protocol)
    }
}

/// `ProxyPoolUseRequest`: `address` (1..300).
#[derive(Clone, Debug, PartialEq)]
pub struct ProxyPoolUseRequest {
    pub address: String,
}

impl Model for ProxyPoolUseRequest {
    const TITLE: &'static str = "ProxyPoolUseRequest";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let address = e.required(map, "address", |e, v| e.text(v, Text::len(1, 300)));
        e.extras(map, &["address"]);
        if e.count() > before {
            return None;
        }
        Some(ProxyPoolUseRequest { address: address? })
    }

    fn dump(&self) -> Dump {
        Dump::default().field("address", &self.address, true)
    }
}
