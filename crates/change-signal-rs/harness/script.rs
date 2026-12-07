//! The harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/change_signal_twin.py`, which documents the steps. The steps run inside a
//! current-thread tokio runtime, as the twin's run inside one asyncio loop.

use super::api::{ChangeSignal, Event, Listener};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::Duration;

fn index(events: &[Event], value: Option<&Value>) -> Result<usize, String> {
    let at = value
        .and_then(Value::as_u64)
        .and_then(|i| usize::try_from(i).ok());
    at.filter(|at| *at < events.len())
        .ok_or_else(|| "IndexError: list index out of range".to_string())
}

async fn steps(signal: &ChangeSignal, steps: &[Value]) -> Result<Vec<Value>, String> {
    let mut listeners: Vec<Option<Listener<'_>>> = Vec::new();
    let mut events: Vec<Event> = Vec::new();
    let mut foreign: Vec<Listener<'_>> = Vec::new();
    let mut out = Vec::new();
    for step in steps {
        let Some((Value::String(op), args)) = step.as_array().and_then(|s| s.split_first()) else {
            return Err("TypeError: a step is a list that starts with its name".to_string());
        };
        out.push(match op.as_str() {
            "listen" => {
                let listener = signal.listen().map_err(|e| e.to_string())?;
                events.push(listener.event());
                listeners.push(Some(listener));
                json!(events.len() - 1)
            }
            "leave" => {
                let at = index(&events, args.first())?;
                listeners[at]
                    .take()
                    .ok_or_else(|| "ValueError: the listener has left".to_string())?;
                Value::Null
            }
            "commit" | "commit_thread" => {
                if op == "commit" {
                    signal.committed();
                } else {
                    std::thread::scope(|s| {
                        s.spawn(|| signal.committed());
                    });
                }
                tokio::task::yield_now().await;
                Value::Null
            }
            "is_set" => json!(events[index(&events, args.first())?].is_set()),
            "wait" => {
                let at = index(&events, args.first())?;
                let seconds = args
                    .get(1)
                    .filter(|s| s.is_number())
                    .and_then(Value::as_f64);
                let Some(seconds) = seconds.filter(|s| (0.0..=5.0).contains(s)) else {
                    return Err("TypeError: a wait takes 0 to 5 seconds".to_string());
                };
                // asyncio.wait_for with a timeout <= 0 times out without running the awaitable,
                // even when the event is already set.
                let wait = events[at].wait();
                match tokio::time::timeout(Duration::from_secs_f64(seconds), wait).await {
                    Ok(()) if seconds > 0.0 => json!("woken"),
                    _ => json!("timeout"),
                }
            }
            "count" => json!(signal.listener_count()),
            "pending" => json!(signal.pending.load(Ordering::Relaxed)),
            "set_pending" => {
                let Some(Value::Bool(value)) = args.first() else {
                    return Err("TypeError: pending is a bool".to_string());
                };
                signal.pending.store(*value, Ordering::Relaxed);
                Value::Null
            }
            "foreign_closed" => {
                // Registered from another runtime, which then shuts down; never left.
                let listener = std::thread::scope(|s| {
                    s.spawn(|| {
                        let runtime = tokio::runtime::Builder::new_current_thread().build();
                        runtime
                            .ok()
                            .and_then(|r| r.block_on(async { signal.listen().ok() }))
                    })
                    .join()
                });
                foreign.extend(listener.ok().flatten());
                Value::Null
            }
            "listen_no_loop" => {
                let failed = std::thread::scope(|s| s.spawn(|| signal.listen().is_err()).join());
                if failed.unwrap_or(true) {
                    json!({"error": "RuntimeError"})
                } else {
                    Value::Null
                }
            }
            _ => return Err(format!("ValueError: unknown step '{op}'")),
        });
    }
    Ok(out)
}

/// Run `steps`; a malformed step fails the whole script, as in the twin.
pub fn run(script: Value) -> Result<Value, String> {
    let Value::Array(script) = script else {
        return Err("TypeError: steps must be a list".to_string());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let signal = ChangeSignal::new();
    runtime.block_on(steps(&signal, &script)).map(Value::Array)
}
