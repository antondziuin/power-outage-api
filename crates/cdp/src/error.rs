//! Errors with the class names and texts Python Playwright raises.

use std::fmt;

/// An error as Python Playwright raises it: the class name (`Error`, `TimeoutError`,
/// `TargetClosedError`) and `str(exc)`. Errors of one API call carry its prefix
/// (`Page.goto: `) and its call log, as the Python client adds them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub class: String,
    pub message: String,
}

/// The text of `TargetClosedError`.
pub const TARGET_CLOSED: &str = "Target page, context or browser has been closed";

impl Error {
    pub fn new(class: impl Into<String>, message: impl Into<String>) -> Self {
        Error {
            class: class.into(),
            message: message.into(),
        }
    }

    /// `playwright._impl._errors.Error`.
    pub fn plain(message: impl Into<String>) -> Self {
        Self::new("Error", message)
    }

    /// `playwright._impl._errors.TimeoutError`: `Timeout {ms}ms exceeded.`
    pub fn timeout(ms: f64) -> Self {
        Self::new(
            "TimeoutError",
            format!("Timeout {}ms exceeded.", js_number(ms)),
        )
    }

    /// `TargetClosedError`.
    pub fn closed() -> Self {
        Self::new("TargetClosedError", TARGET_CLOSED)
    }

    /// A failed protocol call: `Protocol error ({method}): {message}`.
    pub fn protocol(method: &str, message: &str) -> Self {
        Self::plain(format!("Protocol error ({method}): {message}"))
    }

    /// The error as the Python client raises it from `api` (`Page.goto`): `"{api}: {message}"`,
    /// then `"\nCall log:\n" + lines + "\n"` when the call log has lines.
    pub fn in_call(mut self, api: &str, log: &[String]) -> Self {
        self.message = format!("{api}: {}", self.message);
        if log.iter().any(|l| !l.trim().is_empty()) {
            let lines: Vec<String> = log.iter().map(|l| format!("  - {l}")).collect();
            self.message = format!("{}\nCall log:\n{}\n", self.message, lines.join("\n"));
        }
        self
    }

    /// Whether this is the error of a closed page, context, browser or connection.
    pub fn is_closed(&self) -> bool {
        self.class == "TargetClosedError"
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// A JS number as `String(n)` writes it, for the numbers the API takes (milliseconds).
pub fn js_number(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.is_infinite() {
        if n > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else if n == 0.0 {
        "0".into()
    } else if n == n.trunc() && n.abs() < 1e21 {
        format!("{n:.0}")
    } else {
        let text = format!("{n}");
        text.replace("e", "e+").replace("e+-", "e-")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts() {
        assert_eq!(js_number(3000.0), "3000");
        assert_eq!(js_number(2500.5), "2500.5");
        assert_eq!(js_number(-0.0), "0");
        let e = Error::timeout(3000.0).in_call("Page.goto", &["navigating to \"x\"".into()]);
        assert_eq!(e.class, "TimeoutError");
        assert_eq!(
            e.message,
            "Page.goto: Timeout 3000ms exceeded.\nCall log:\n  - navigating to \"x\"\n"
        );
        let e = Error::timeout(3000.0).in_call("Page.wait_for_function", &[]);
        assert_eq!(
            e.message,
            "Page.wait_for_function: Timeout 3000ms exceeded."
        );
    }
}
