//! Lines for the operator, on stderr.

/// Writes one line to stderr, with the name of the program in front.
macro_rules! log {
    ($($argument:tt)*) => {
        $crate::log::line(&format!("dtek-data-api: {}\n", format_args!($($argument)*)))
    };
}

pub(crate) use log;

/// Writes a finished line in one piece, so it does not get mixed with the lines the original
/// writes to the same stderr.
///
/// Unlike `eprintln!` it never panics: when nobody reads stderr any more (a closed pipe), a
/// request must still be answered and the shutdown must still finish.
#[cfg(not(test))]
pub(crate) fn line(line: &str) {
    use std::io::Write as _;

    let _ = std::io::stderr().lock().write_all(line.as_bytes());
}

/// In tests the line goes through `eprint!`, the only output the test harness captures.
#[cfg(test)]
pub(crate) fn line(line: &str) {
    eprint!("{line}");
}
