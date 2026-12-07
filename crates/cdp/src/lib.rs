//! A minimal Chrome DevTools Protocol client for chromium-headless-shell (ADR-010): the
//! Playwright calls app/fetchers.py makes (launch, contexts with a proxy and saved cookies,
//! pages, `goto`, `wait_for_function`, `content`, `evaluate`, cookies and storage state, proxy
//! authentication), with Playwright 1.64's semantics and Python Playwright's error classes and
//! texts, and rebrowser-patches' leak profile: `Runtime.enable` is never sent, page JS runs in
//! the main world through `Runtime.evaluate` without an execution-context id, `content()` runs
//! in an isolated world named like rebrowser's utility world, and no `sourceURL` is added.
//!
//! The browser is started with the pinned driver's command line; the DevTools connection is a
//! WebSocket on a loopback port (`--remote-debugging-port=0`) where Playwright uses a pipe.

// One `unsafe` block, Linux only: process-group isolation and parent-death signal
// (`launch::die_with_parent`).
#![deny(unsafe_code)]

mod browser;
mod conn;
mod emulation;
mod error;
mod launch;

pub use browser::{Browser, Context, ContextOptions, JsValue, LaunchOptions, Page, WaitUntil};
pub use conn::{Connection, Direction, Event, MAX_WS_MESSAGE_BYTES, MessageLog};
pub use emulation::{Platform, emulated_media, user_agent_metadata};
pub use error::{Error, TARGET_CLOSED, js_number};
pub use launch::{
    HEADLESS_SHELL_REVISION, LaunchArgs, PROFILE_PREFIX, ProxySettings, browsers_path,
    default_args, headless_shell, process_alive, resolve_headless_shell, should_proxy_loopback,
    sweep_stale_profiles,
};
