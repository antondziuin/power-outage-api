//! app/admin.py: the body of `POST /api/admin/login`.

use py_value::PyValue;
use pydantic_compat::{Dump, Errors, Model, Text};

/// `LoginRequest`: `password: StrictStr = Field(..., min_length=1, max_length=1024)`.
#[derive(Clone, Debug, PartialEq)]
pub struct LoginRequest {
    pub password: String,
}

impl Model for LoginRequest {
    const TITLE: &'static str = "LoginRequest";

    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self> {
        let map = e.model(value, Self::TITLE)?;
        let before = e.count();
        let password = e.required(map, "password", |e, v| e.text(v, Text::len(1, 1024)));
        e.extras(map, &["password"]);
        if e.count() > before {
            return None;
        }
        Some(LoginRequest {
            password: password?,
        })
    }

    fn dump(&self) -> Dump {
        Dump::default().field("password", &self.password, true)
    }
}
