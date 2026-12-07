//! The harness export `script` (`src/port.rs`): the Rust twin of `record-env/db_lock_twin.py`,
//! which documents the steps. The clock moves only on "tick" steps and each worker thread
//! reports its step number as its native id, as in the twin.

use super::api::{self, ConnectionLock, Probes};
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

thread_local! {
    static THREAD: Cell<u64> = const { Cell::new(0) };
}

/// A step a worker runs; it returns the class of the error it met.
type Job = Box<dyn FnOnce() -> Option<&'static str> + Send>;
type Reply = (u64, Option<&'static str>);

fn index_error() -> String {
    "IndexError: list index out of range".to_string()
}

struct Run {
    clock: Arc<Mutex<f64>>,
    locks: Vec<Option<Arc<ConnectionLock>>>,
    workers: BTreeMap<u64, (Sender<Option<Job>>, JoinHandle<()>)>,
    to_driver: Sender<Reply>,
    replies: Receiver<Reply>,
    arrived: Vec<Reply>,
    /// Thread -> the lock it waits for.
    pending: BTreeMap<u64, usize>,
    saved: Option<PathBuf>,
}

impl Run {
    fn new() -> Self {
        let (to_driver, replies) = channel();
        Self {
            clock: Arc::default(),
            locks: Vec::new(),
            workers: BTreeMap::new(),
            to_driver,
            replies,
            arrived: Vec::new(),
            pending: BTreeMap::new(),
            saved: api::observed_database(),
        }
    }

    fn send(&mut self, thread: u64, job: Job) {
        let to_driver = self.to_driver.clone();
        let (jobs, _) = self.workers.entry(thread).or_insert_with(|| {
            let (jobs, inbox) = channel::<Option<Job>>();
            let runner = std::thread::spawn(move || {
                THREAD.with(|t| t.set(thread));
                while let Ok(Some(job)) = inbox.recv() {
                    let _ = to_driver.send((thread, job()));
                }
            });
            (jobs, runner)
        });
        let _ = jobs.send(Some(job));
    }

    /// The next reply of one of `threads`.
    fn reply(&mut self, threads: &[u64]) -> Reply {
        loop {
            if let Some(at) = self.arrived.iter().position(|r| threads.contains(&r.0)) {
                return self.arrived.remove(at);
            }
            match self.replies.recv() {
                Ok(reply) => self.arrived.push(reply),
                Err(_) => return (threads[0], None),
            }
        }
    }

    fn waiters(&self, index: usize) -> Vec<u64> {
        let waiting = self.pending.iter().filter(|(_, at)| **at == index);
        waiting.map(|(thread, _)| *thread).collect()
    }

    fn lock_at(&self, index: Option<&Value>) -> Result<(usize, Arc<ConnectionLock>), String> {
        let index = index
            .and_then(Value::as_u64)
            .and_then(|i| usize::try_from(i).ok());
        let index = index
            .filter(|i| *i < self.locks.len())
            .ok_or_else(index_error)?;
        let lock = self.locks[index].clone();
        let lock = lock.ok_or_else(|| "ValueError: the lock was dropped".to_string())?;
        Ok((index, lock))
    }

    fn step(&mut self, step: &Value) -> Result<Value, String> {
        let Some((Value::String(op), args)) = step.as_array().and_then(|s| s.split_first()) else {
            return Err("TypeError: a step is a list that starts with its name".to_string());
        };
        let path = |at: usize| match args.get(at) {
            Some(Value::String(path)) => Ok(Some(PathBuf::from(path))),
            Some(Value::Null) if op == "observe" => Ok(None),
            Some(_) => Err("TypeError: not a path".to_string()),
            None => Err(index_error()),
        };
        match op.as_str() {
            "observe" => {
                api::observe_database(path(0)?);
                return Ok(Value::Null);
            }
            "lock" => {
                let probes = Probes {
                    monotonic: {
                        let clock = self.clock.clone();
                        Arc::new(move || *clock.lock().unwrap_or_else(PoisonError::into_inner))
                    },
                    native_id: Arc::new(|| THREAD.with(Cell::get)),
                };
                let path = path(0)?.unwrap_or_default();
                let lock = api::connection_lock_with(&path, probes);
                let name = match lock {
                    ConnectionLock::Plain(_) => "lock",
                    ConnectionLock::Observed(_) => "ObservedLock",
                };
                self.locks.push(Some(Arc::new(lock)));
                return Ok(json!(name));
            }
            "tick" => {
                let seconds = match args.first() {
                    Some(Value::Bool(b)) => f64::from(u8::from(*b)),
                    Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
                    Some(_) => return Err("TypeError: not a number".to_string()),
                    None => return Err(index_error()),
                };
                *self.clock.lock().unwrap_or_else(PoisonError::into_inner) += seconds;
                return Ok(Value::Null);
            }
            "samples" => return serde_json::to_value(api::samples()).map_err(|e| e.to_string()),
            _ => {}
        }
        let (index, lock) = self.lock_at(args.first())?;
        match (op.as_str(), lock.as_ref()) {
            ("drop", _) if self.pending.values().any(|at| *at == index) => {
                return Err("ValueError: a thread waits for this lock".to_string());
            }
            ("drop", _) => {
                self.locks[index] = None;
                return Ok(Value::Null);
            }
            ("sample", ConnectionLock::Observed(observed)) => {
                return serde_json::to_value(observed.sample()).map_err(|e| e.to_string());
            }
            ("sample", ConnectionLock::Plain(_)) => return Ok(json!({"error": "AttributeError"})),
            _ => {}
        }
        let Some(thread) = args.get(1).and_then(Value::as_u64).filter(|t| *t >= 1) else {
            return Err("TypeError: a thread is a number from 1".to_string());
        };
        if self.pending.contains_key(&thread) {
            return Err("ValueError: this thread waits for a lock".to_string());
        }
        match op.as_str() {
            "enter" => {
                if let ConnectionLock::Plain(plain) = lock.as_ref()
                    && plain.locked()
                {
                    return Err("ValueError: the step would block".to_string());
                }
                let held = lock.clone();
                self.send(
                    thread,
                    Box::new(move || {
                        held.enter();
                        None
                    }),
                );
                loop {
                    self.arrived.extend(self.replies.try_iter());
                    if self.arrived.iter().any(|r| r.0 == thread) {
                        self.reply(&[thread]);
                        return Ok(json!("entered"));
                    }
                    if let ConnectionLock::Observed(observed) = lock.as_ref()
                        && observed.is_waiting(thread)
                    {
                        self.pending.insert(thread, index);
                        return Ok(json!("waiting"));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            "exit" => {
                let held = lock.clone();
                self.send(
                    thread,
                    Box::new(move || held.exit().err().map(|_| "RuntimeError")),
                );
                if let (_, Some(class)) = self.reply(&[thread]) {
                    return Ok(json!({ "error": class }));
                }
                let waiters = self.waiters(index);
                if !waiters.is_empty() {
                    let (acquired, _) = self.reply(&waiters);
                    self.pending.remove(&acquired);
                }
                Ok(Value::Null)
            }
            _ => Err(format!("ValueError: unknown step '{op}'")),
        }
    }

    fn close(&mut self) {
        let locks = std::mem::take(&mut self.locks);
        for (index, lock) in locks.iter().enumerate() {
            let Some(lock) = lock else { continue };
            loop {
                let waiters = self.waiters(index);
                if waiters.is_empty() {
                    break;
                }
                let _ = lock.exit();
                let (acquired, _) = self.reply(&waiters);
                self.pending.remove(&acquired);
            }
            let _ = lock.exit();
        }
        drop(locks);
        for (_, (jobs, runner)) in std::mem::take(&mut self.workers) {
            let _ = jobs.send(None);
            let _ = runner.join();
        }
        api::observe_database(self.saved.take());
    }
}

/// Run `steps`; a malformed step fails the whole script, as in the twin.
pub fn run(steps: Value) -> Result<Value, String> {
    let Value::Array(steps) = steps else {
        return Err("TypeError: steps must be a list".to_string());
    };
    let mut run = Run::new();
    let results: Result<Vec<Value>, String> = steps.iter().map(|step| run.step(step)).collect();
    run.close();
    results.map(Value::Array)
}
