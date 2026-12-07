//! The JSON text FastAPI 0.135 writes for a route that returns a `dict[str, Any]` (its return
//! annotation): `TypeAdapter(dict[str, Any]).dump_json(value)`, pydantic-core 2.41's serializer
//! (`serialize_response` with `dump_json=True`, `fastapi/routing.py`).
//!
//! The writer moved to fastapi-compat (routes plan F3), next to the `response_model` serializer
//! it is part of: [`fastapi_compat::serialize::dump`] returns `None` where pydantic raises
//! "Circular reference detected (depth exceeded)" (a value deeper than [`MAX_LEVEL`], the
//! top-level dict being level 1), a 500 of the original. It is re-exported here under its old
//! path for the route crates that use it.

pub use fastapi_compat::serialize::{MAX_LEVEL, dump};
