//! Route unit of `app/admin_address_api.py`, slice S1 of rust/notes/p5-routes-plan.md:
//! `GET /api/admin/address-data/summary` and `GET /api/admin/address-data/streets`, answered
//! from read-only address stores over the door's own SQLite connection. The front door's glue
//! (`rust/app/src/units/admin_address_data.rs`) runs [`port::api::AdminAddressData`] on a
//! blocking thread, only for a request the door's admin gate admitted
//! (`rust/app/src/edge/gate.rs`, `require_admin`).

pub mod port;
