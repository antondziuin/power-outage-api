//! Route unit `app/main.py`, slices 1 and 2 of rust/notes/p3-plan.md (ADR-028): the public
//! static files of `web/`, the icons and the Telegram Mini App page. The front door's glue
//! (`rust/app/src/units/static_pages.rs`) does the I/O and calls [`port::api`].

pub mod port;
