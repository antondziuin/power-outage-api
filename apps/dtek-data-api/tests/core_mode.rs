//! Core mode (`POWER_RUST_CORE=1`, ADR-033; rust/notes/p5-routes-plan.md section 2.2, slices
//! C0 and C1) as a process: every refusal of the safety envelope exits non-zero with one line on
//! stderr before the data folder's listing or any mtime in it changes, a second core process on
//! the same data folder is refused, a core that starts makes its application state in the data
//! folder (the database, the admin password and sessions files) and, without a web root,
//! answers every request with the not-ported 503; with one it answers `GET /health` and the
//! wired units itself. Everything stays on loopback; the data folders are temporary, and the
//! repository's `data/` and seed are stood in for by `DTEK_CORE_TEST_REPOSITORY`.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

/// No step of a test may take longer than this.
const STEP: Duration = Duration::from_secs(15);
/// `hermetic.TEST_NOW`, and the `date` it gives.
const TEST_NOW: &str = "2026-11-20T10:00:00+02:00";
const DATE: &str = "Fri, 20 Nov 2026 08:00:00 GMT";
/// The not-ported body (ADR-033 D13).
const BODY: &str = r#"{"detail":"not ported"}"#;

/// The variables core mode requires, as `hermetic.environment()` plus `core_environment()` set
/// them, the paths given relative to the data folder (`None`: the empty value).
const PATHS: [(&str, Option<&str>); 9] = [
    ("DTEK_DB_PATH", Some("dtek.db")),
    ("KD_DB_PATH", Some("kd.db")),
    ("YASNO_DB_PATH", Some("yasno.db")),
    ("POWER_ADMIN_PASSWORD_FILE", Some("admin_password")),
    ("POWER_BACKUP_DIR", Some("backups")),
    ("POWER_BROWSER_STATE_DIR", Some("browser")),
    ("POWER_LOG_FILE", None),
    ("POWER_SHARED_PROBLEMS_FILE", None),
    ("POWER_SOURCES_FILE", Some("sources.json")),
];
const SWITCHES: [(&str, &str); 15] = [
    ("DTEK_POLL_ON_STARTUP", "0"),
    ("DTEK_POLL_INTERVAL", "31536000"),
    ("POWER_ADDRESS_POLL_INTERVAL", "31536000"),
    ("POWER_STREET_SWEEP_ENABLED", "0"),
    ("POWER_ADDRESS_SUBSCRIPTIONS_ONLY", "0"),
    ("POWER_REGIONAL_CATALOG_INTERVAL", "0"),
    ("POWER_GROUP_LOOKUP_ENABLED", "0"),
    ("POWER_BACKUP_INTERVAL_HOURS", "0"),
    ("KD_ENABLED", "0"),
    ("YASNO_ENABLED", "0"),
    ("PROXY_ENABLED", "0"),
    ("POWER_MQTT_HOST", ""),
    ("TELEGRAM_BOT_TOKEN", ""),
    ("DTEK_FETCHER", "http"),
    ("POWER_OUTBOUND", "loopback"),
];

fn binary() -> PathBuf {
    std::env::var_os("DTEK_DATA_API_BIN").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_dtek-data-api")),
        PathBuf::from,
    )
}

fn free_port() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a free port");
    listener.local_addr().expect("an address").port()
}

/// A fresh folder under the system's temporary folder.
fn temp_dir(name: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("dtek-core-{name}-{}-{unique}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temporary folder");
    dir
}

/// Removes a test folder; a process that just exited may hold a handle for a moment longer.
fn remove(folder: &Path) {
    for _ in 0..50 {
        if std::fs::remove_dir_all(folder).is_ok() || !folder.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A data folder with a few files in it, as a seed copy has.
fn data_folder(at: &Path) -> PathBuf {
    std::fs::create_dir_all(at.join("backups")).expect("a data folder");
    for (file, content) in [
        ("dtek.db", "not a database"),
        ("kd.db", "kd"),
        ("sources.json", "[]"),
        ("backups/old.zip", "zip"),
    ] {
        std::fs::write(at.join(file), content).expect("a file");
    }
    at.to_path_buf()
}

/// A data folder a core can start on (slice C1): `dtek.db` empty (an empty file is an empty
/// SQLite database) and the harness seed's source catalogue, besides the files of
/// [`data_folder`].
fn startable_folder(at: &Path) -> PathBuf {
    let data = data_folder(at);
    std::fs::write(data.join("dtek.db"), b"").expect("an empty database");
    let seed = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("core")
        .join("fixtures")
        .join("test_sources.json");
    std::fs::copy(seed, data.join("sources.json")).expect("the seed's catalogue");
    data
}

/// What a core adds to a [`startable_folder`] when it starts on it (slice C1): the writer lock,
/// SQLite's WAL files of `dtek.db`, the feed's high-water mark next to it (written by the
/// integration store, as the original's import writes it), and the admin password it generates
/// (the tests set no `POWER_ADMIN_PASSWORD`) with the sessions file next to it.
const STARTED: [&str; 6] = [
    "admin_password",
    "admin_sessions.json",
    "dtek.db-shm",
    "dtek.db-wal",
    "dtek.db.feed-hw",
    "dtek.db.writer-lock",
];

/// The names of the entries directly in `folder`, sorted.
fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .expect("a listing")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// Every entry under `folder` (and the folder itself): its path, kind, size and mtime.
fn snapshot(folder: &Path) -> Vec<(PathBuf, bool, u64, SystemTime)> {
    let mut entries = Vec::new();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = std::fs::symlink_metadata(&path).expect("metadata");
        let modified = meta.modified().expect("an mtime");
        entries.push((path.clone(), meta.is_dir(), meta.len(), modified));
        if meta.is_dir() {
            for entry in std::fs::read_dir(&path).expect("a listing") {
                pending.push(entry.expect("an entry").path());
            }
        }
    }
    entries.sort();
    entries
}

/// The core binary with a complete environment of core mode on `data`, its working folder
/// `cwd`, and nothing of the developer's shell that the door or the original would read.
fn core_command(data: &Path, cwd: &Path, port: u16) -> Command {
    let mut command = Command::new(binary());
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy().to_uppercase();
        if [
            "POWER_",
            "DTEK_",
            "KD_",
            "YASNO_",
            "PROXY_",
            "TELEGRAM_",
            "RUST_ANYTHING_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
            || name == "PORT"
            || name == "HTTP_PLATFORM_PORT"
        {
            command.env_remove(name);
        }
    }
    for (name, file) in PATHS {
        let value = file.map_or_else(String::new, |file| {
            data.join(file).to_string_lossy().into_owned()
        });
        command.env(name, value);
    }
    command
        .envs(SWITCHES)
        .env("POWER_RUST_CORE", "1")
        .env("POWER_TEST_NOW", TEST_NOW)
        .env("PORT", port.to_string())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Runs a command that must refuse to start: its exit code and its stderr.
fn refused(mut command: Command) -> (i32, String) {
    let mut child = command.spawn().expect("the binary starts");
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().expect("a status") {
            let mut stderr = String::new();
            let _ = child
                .stderr
                .take()
                .expect("stderr")
                .read_to_string(&mut stderr);
            return (status.code().unwrap_or(-1), stderr);
        }
        if started.elapsed() > STEP {
            let _ = child.kill();
            panic!("the binary did not refuse within {STEP:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Runs `command`, which must refuse with `code` and one line naming `naming`, and checks that
/// none of `folders` changed.
fn assert_refused(command: Command, code: i32, naming: &str, folders: &[&Path]) {
    let before: Vec<_> = folders.iter().map(|folder| snapshot(folder)).collect();
    let (exit, stderr) = refused(command);
    let after: Vec<_> = folders.iter().map(|folder| snapshot(folder)).collect();
    assert_eq!(exit, code, "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "one line: {stderr}");
    assert!(
        stderr.starts_with("dtek-data-api: core mode refuses to start: "),
        "{stderr}"
    );
    assert!(stderr.contains(naming), "{naming}: {stderr}");
    assert_eq!(before, after, "a folder changed: {stderr}");
}

/// A running core. It is killed when the test ends.
struct Core {
    child: Child,
    port: u16,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
}

impl Core {
    /// Starts the core and waits for its `startup work settled` line.
    fn start(command: impl FnOnce(u16) -> Command) -> Core {
        let port = free_port();
        let mut child = command(port).spawn().expect("the core starts");
        let (sender, lines) = mpsc::channel();
        let stderr = child.stderr.take().expect("stderr");
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut core = Core {
            child,
            port,
            lines,
            seen: Vec::new(),
        };
        core.wait_for_line(|line| line.ends_with(" INFO dtek.api: startup work settled"));
        core
    }

    fn wait_for_line(&mut self, done: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + STEP;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    self.seen.push(line.clone());
                    if done(&line) {
                        return line;
                    }
                }
                Err(_) => panic!("no such line; the core wrote {:?}", self.seen),
            }
        }
    }

    /// Sends `request` and reads the whole answer (the request asks to close).
    fn send(&self, request: &[u8]) -> (String, Vec<u8>) {
        let mut stream = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)))
            .expect("connect");
        stream.set_read_timeout(Some(STEP)).expect("a timeout");
        stream.write_all(request).expect("the request");
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).expect("the answer");
        let split = answer
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("a head");
        let head = String::from_utf8(answer[..split].to_vec()).expect("an ASCII head");
        (head, answer[split + 4..].to_vec())
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The head the not-ported answer goes out with for `route_path`: the edge's finish, then
/// hyper's own `connection: close` for a request that asked to close (rust/app/README.md,
/// "`Connection: close` in the answer").
fn not_ported_head(route_path: &str) -> String {
    let fields = vec![
        (b"x-rust-core".to_vec(), b"not-ported".to_vec()),
        (b"content-length".to_vec(), b"23".to_vec()),
        (b"content-type".to_vec(), b"application/json".to_vec()),
    ];
    let mut head = format!("HTTP/1.1 503 Service Unavailable\r\ndate: {DATE}");
    for (name, value) in security_headers_rs::port::api::finished(&fields, route_path) {
        head.push_str(&format!(
            "\r\n{}: {}",
            String::from_utf8(name).expect("a name"),
            String::from_utf8(value).expect("a value")
        ));
    }
    head.push_str("\r\nconnection: close");
    head
}

#[test]
fn each_missing_variable_is_refused_before_the_data_folder_changes() {
    let root = temp_dir("missing");
    let data = data_folder(&root.join("data-copy"));
    let cwd = temp_dir("missing-cwd");
    let names = PATHS
        .iter()
        .map(|(name, _)| *name)
        .chain(SWITCHES.iter().map(|(name, _)| *name));
    for name in names {
        let mut command = core_command(&data, &cwd, free_port());
        command.env_remove(name);
        assert_refused(command, 2, name, &[&data, &cwd]);
    }
    remove(&root);
    remove(&cwd);
}

#[test]
fn a_relative_path_is_refused_before_the_working_folder_changes() {
    let root = temp_dir("relative");
    let data = data_folder(&root.join("data-copy"));
    let cwd = temp_dir("relative-cwd");
    for (name, value) in [
        ("DTEK_DB_PATH", "data/dtek.db"),
        ("POWER_BROWSER_STATE_DIR", "data/browser"),
        ("POWER_LOG_FILE", "data/logs/service.log"),
        ("POWER_ADMIN_PASSWORD_FILE", ""),
    ] {
        let mut command = core_command(&data, &cwd, free_port());
        command.env(name, value);
        assert_refused(command, 2, name, &[&data, &cwd]);
    }
    remove(&root);
    remove(&cwd);
}

#[test]
fn the_outbound_switch_takes_loopback_or_any() {
    let root = temp_dir("outbound");
    let data = data_folder(&root.join("data-copy"));
    let cwd = temp_dir("outbound-cwd");
    for value in ["", "none", "LOOPBACK"] {
        let mut command = core_command(&data, &cwd, free_port());
        command.env("POWER_OUTBOUND", value);
        assert_refused(command, 2, "POWER_OUTBOUND", &[&data, &cwd]);
    }
    remove(&root);
    remove(&cwd);
}

#[test]
fn an_original_command_is_refused_in_core_mode() {
    let root = temp_dir("original");
    let data = data_folder(&root.join("data-copy"));
    let cwd = temp_dir("original-cwd");
    for value in [r#"["python","run_original.py","{port}"]"#, ""] {
        let mut command = core_command(&data, &cwd, free_port());
        command.env("POWER_ORIGINAL_COMMAND", value);
        assert_refused(command, 2, "POWER_ORIGINAL_COMMAND", &[&data, &cwd]);
    }
    remove(&root);
    remove(&cwd);
}

#[test]
fn a_mode_other_than_0_or_1_is_refused() {
    let root = temp_dir("mode");
    let data = data_folder(&root.join("data-copy"));
    let cwd = temp_dir("mode-cwd");
    let mut command = core_command(&data, &cwd, free_port());
    command.env("POWER_RUST_CORE", "yes");
    let before = snapshot(&data);
    let (code, stderr) = refused(command);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("POWER_RUST_CORE: `yes`"), "{stderr}");
    assert_eq!(snapshot(&data), before);
    remove(&root);
    remove(&cwd);
}

#[test]
fn the_seed_and_the_repository_data_are_refused() {
    // A stand-in repository: the real one's `data/` and seed are never used by a test.
    let repository = temp_dir("repository");
    let seed = data_folder(&repository.join("rust").join("harness").join("seed-data"));
    let data = data_folder(&repository.join("data"));
    let cwd = temp_dir("repository-cwd");
    for (folder, what) in [
        (&seed, "the pristine seed"),
        (&data, "the repository's data folder"),
    ] {
        let mut command = core_command(folder, &cwd, free_port());
        command.env("DTEK_CORE_TEST_REPOSITORY", &repository);
        assert_refused(command, 2, what, &[&repository, &cwd]);
        // The same folder through POWER_ORIGINAL_ROOT, the original's root.
        let mut command = core_command(folder, &cwd, free_port());
        command.env("POWER_ORIGINAL_ROOT", &repository);
        assert_refused(command, 2, what, &[&repository, &cwd]);
        // A folder inside it, and one reached through `..`.
        let inner = folder.join("backups");
        let mut command = core_command(&inner, &cwd, free_port());
        command.env("DTEK_CORE_TEST_REPOSITORY", &repository);
        assert_refused(command, 2, what, &[&repository, &cwd]);
        let around = repository.join("elsewhere").join("..").join(
            folder
                .strip_prefix(&repository)
                .expect("inside the repository"),
        );
        let mut command = core_command(&around, &cwd, free_port());
        command.env("DTEK_CORE_TEST_REPOSITORY", &repository);
        assert_refused(command, 2, what, &[&repository, &cwd]);
    }
    remove(&repository);
    remove(&cwd);
}

/// A link (a junction on Windows) at `link` to the folder `target`.
fn link_folder(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(Stdio::null())
            .status()
            .expect("mklink");
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("a symlink");
}

#[test]
fn a_link_into_the_repository_data_is_refused() {
    let repository = temp_dir("linked");
    let data = data_folder(&repository.join("data"));
    let outside = temp_dir("linked-outside");
    let link = outside.join("copy");
    link_folder(&data, &link);
    let cwd = temp_dir("linked-cwd");
    let mut command = core_command(&link, &cwd, free_port());
    command.env("DTEK_CORE_TEST_REPOSITORY", &repository);
    assert_refused(
        command,
        2,
        "resolves into the repository's data folder",
        &[&repository, &cwd],
    );
    // Remove the link itself, never what it points to.
    #[cfg(windows)]
    std::fs::remove_dir(&link).expect("the junction goes");
    #[cfg(unix)]
    std::fs::remove_file(&link).expect("the link goes");
    remove(&repository);
    remove(&outside);
    remove(&cwd);
}

/// A data folder that does not exist yet is made, with its missing parents, as the original's
/// `Database` makes it (app/db.py:284): after every refusal of the envelope, before the lock
/// (slice C1, first-start parity case (a)). With the built-in catalogue (`POWER_SOURCES_FILE`
/// empty) the core then starts on it as on an empty folder.
#[test]
fn a_missing_data_folder_is_made_as_the_original_makes_it() {
    let root = temp_dir("absent");
    let cwd = temp_dir("absent-cwd");
    let data = root.join("absent").join("nested");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("POWER_SOURCES_FILE", "");
        command
    });
    let mut made = STARTED.to_vec();
    made.insert(2, "dtek.db");
    assert_eq!(names(&data), made);
    drop(core);
    // A path in a refused folder is still refused before anything is made.
    let repository = temp_dir("absent-repository");
    std::fs::create_dir_all(repository.join("rust").join("harness")).expect("a harness folder");
    let mut command = core_command(&repository.join("data").join("new"), &cwd, free_port());
    command.env("DTEK_CORE_TEST_REPOSITORY", &repository);
    assert_refused(
        command,
        2,
        "the repository's data folder",
        &[&repository, &cwd],
    );
    assert!(!repository.join("data").exists());
    remove(&repository);
    remove(&root);
    remove(&cwd);
}

#[test]
fn a_held_writer_lock_is_refused() {
    let root = temp_dir("held");
    let data = data_folder(&root.join("data-copy"));
    let cwd = temp_dir("held-cwd");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data.join("dtek.db.writer-lock"))
        .expect("the lock file");
    lock.try_lock().expect("the test holds the lock");
    let command = core_command(&data, &cwd, free_port());
    assert_refused(command, 1, "held by another process", &[&data, &cwd]);
    drop(lock);
    remove(&root);
    remove(&cwd);
}

#[test]
fn a_second_core_on_the_same_folder_is_refused() {
    let root = temp_dir("second");
    let data = startable_folder(&root.join("data-copy"));
    let cwd = temp_dir("second-cwd");
    let mut first = Core::start(|port| core_command(&data, &cwd, port));
    let command = core_command(&data, &cwd, free_port());
    assert_refused(command, 1, "held by another process", &[&data, &cwd]);
    // The first still answers.
    let (head, _) = first.send(b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 503 "), "{head}");
    // Once it is gone (killed: the OS drops the lock), the folder takes a core again.
    let _ = first.child.kill();
    let _ = first.child.wait();
    first.seen.clear();
    let third = Core::start(|port| core_command(&data, &cwd, port));
    drop(third);
    drop(first);
    remove(&root);
    remove(&cwd);
}

/// Every name of one database file maps to one writer lock. Win32 drops trailing dots and
/// spaces from a file name, so `dtek.db.`, `dtek.db ` and `dtek.db. ` open `dtek.db`; the lock
/// is taken on the file's own name, not on `<the text given>.writer-lock`, so a second core on
/// such an alias is refused like one on the same text, whether `dtek.db` exists yet or not.
#[test]
fn a_second_core_on_an_alias_of_the_database_is_refused() {
    let root = temp_dir("alias");
    let data = startable_folder(&root.join("data-copy"));
    let cwd = temp_dir("alias-cwd");
    let db = data.join("dtek.db");
    let mut aliases = vec![data.join(".").join("dtek.db")];
    if cfg!(windows) {
        for tail in [".", " ", ". ", " .."] {
            let mut alias = db.clone().into_os_string();
            alias.push(tail);
            aliases.push(PathBuf::from(alias));
        }
        aliases.push(data.join("DTEK.DB"));
    }
    for exists in [true, false] {
        if !exists {
            for file in ["dtek.db", "dtek.db-wal", "dtek.db-shm"] {
                let _ = std::fs::remove_file(data.join(file));
            }
        }
        let first = Core::start(|port| core_command(&data, &cwd, port));
        for alias in &aliases {
            let mut command = core_command(&data, &cwd, free_port());
            command.env("DTEK_DB_PATH", alias);
            assert_refused(command, 1, "held by another process", &[&data, &cwd]);
        }
        drop(first);
        let locks: Vec<String> = std::fs::read_dir(&data)
            .expect("a listing")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| name.contains("writer-lock"))
            .collect();
        assert_eq!(locks, ["dtek.db.writer-lock"], "dtek.db exists: {exists}");
    }
    remove(&root);
    remove(&cwd);
}

/// A hard link is one more name of a file, and resolving a path never shows the other names,
/// so a data path that names a file with more than one link is refused: one of the other names
/// could lie in the repository's `data/` (it does here, in a stand-in repository).
#[test]
fn a_data_file_with_another_hard_link_is_refused() {
    let repository = temp_dir("hard");
    let repository_data = data_folder(&repository.join("data"));
    let copy = data_folder(&temp_dir("hard-copy"));
    let hard = copy.join("hard.db");
    std::fs::hard_link(repository_data.join("dtek.db"), &hard).expect("a hard link");
    let cwd = temp_dir("hard-cwd");
    for name in ["DTEK_DB_PATH", "KD_DB_PATH", "POWER_SOURCES_FILE"] {
        let mut command = core_command(&copy, &cwd, free_port());
        command
            .env("DTEK_CORE_TEST_REPOSITORY", &repository)
            .env(name, &hard);
        assert_refused(
            command,
            2,
            &format!("{name} ({}) has 2 hard links", hard.display()),
            &[&repository, &copy, &cwd],
        );
    }
    remove(&repository);
    remove(&copy);
    remove(&cwd);
}

#[test]
fn core_mode_answers_every_request_not_ported() {
    let root = temp_dir("answers");
    let data = startable_folder(&root.join("data-copy"));
    let cwd = temp_dir("answers-cwd");
    let fallbacks = root.join("fallbacks.log");
    let before = snapshot(&data);
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("RUST_ANYTHING_FALLBACK_LOG", &fallbacks);
        command
    });
    assert!(
        core.seen
            .iter()
            .any(|line| line.contains("in core mode (POWER_RUST_CORE=1, POWER_OUTBOUND=loopback)")),
        "{:?}",
        core.seen
    );
    // `<asctime> INFO dtek.api: startup work settled`, the line run_build.py --core waits for.
    // The asctime is POWER_TEST_NOW in this machine's local time (`time.localtime`).
    let settled = core.seen.last().expect("the settled line").clone();
    let (asctime, rest) = settled.split_at("2026-11-20 10:00:00,000".len());
    assert_eq!(rest, " INFO dtek.api: startup work settled", "{settled}");
    assert!(
        asctime.starts_with("2026-11-") && asctime.ends_with(":00,000"),
        "{settled}"
    );
    let requests: [(&[u8], &str, &str); 7] = [
        // A wired route (static pages), a route of the original, the router's fallback.
        (b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n", "/", "GET /"),
        (
            b"GET /api/v1/today?group=1.1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            "/api/v1/today",
            "GET /api/v1/today?group=1.1",
        ),
        (
            b"GET /no/such/route HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            "/no/such/route",
            "GET /no/such/route",
        ),
        // Another method on a wired route: no `allow` field.
        (
            b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
            "/",
            "POST /",
        ),
        // The Telegram page: the security headers without x-frame-options.
        (
            b"GET /telegram HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            "/telegram",
            "GET /telegram",
        ),
        // A percent-encoded path: the security headers are chosen by the decoded path.
        (
            b"GET /%74elegram HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            "/telegram",
            "GET /%74elegram",
        ),
        // The MCP endpoint and a login body.
        (
            b"POST /api/admin/login HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"password\":1}",
            "/api/admin/login",
            "POST /api/admin/login",
        ),
    ];
    for (request, route_path, _) in requests {
        let (head, body) = core.send(request);
        assert_eq!(head, not_ported_head(route_path));
        assert_eq!(body, BODY.as_bytes());
    }
    // HEAD: the same head, no body.
    let (head, body) =
        core.send(b"HEAD /index.html HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert_eq!(head, not_ported_head("/index.html"));
    assert!(body.is_empty());
    // One fallback line per request, as the door writes them (`METHOD target`).
    let mut expected: Vec<&str> = requests.iter().map(|(_, _, line)| *line).collect();
    expected.push("HEAD /index.html");
    let log = std::fs::read_to_string(&fallbacks).expect("the fallback log");
    assert_eq!(log.lines().collect::<Vec<_>>(), expected);
    // The core added its writer lock and its application state's files (slice C1) and wrote
    // `dtek.db`; nothing else in the folder changed.
    let after = snapshot(&data);
    let lock = data.join("dtek.db.writer-lock");
    let created: Vec<_> = after
        .iter()
        .filter(|entry| !before.iter().any(|seen| seen.0 == entry.0))
        .map(|entry| entry.0.clone())
        .collect();
    let expected: Vec<PathBuf> = STARTED.iter().map(|name| data.join(name)).collect();
    assert_eq!(created, expected);
    let written = [data.clone(), data.join("dtek.db")];
    let unchanged: Vec<_> = after
        .iter()
        .filter(|entry| !created.contains(&entry.0) && !written.contains(&entry.0))
        .cloned()
        .collect();
    let before_files: Vec<_> = before
        .iter()
        .filter(|entry| !written.contains(&entry.0))
        .cloned()
        .collect();
    assert_eq!(unchanged, before_files);
    assert_eq!(std::fs::metadata(&lock).expect("the lock").len(), 0);
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// The lock file of a core that was killed is left behind, empty and unlocked: the next core
/// takes it as it is (no truncation, no new mtime).
#[test]
fn a_lock_file_left_behind_is_taken_again() {
    let root = temp_dir("left");
    let data = startable_folder(&root.join("data-copy"));
    let cwd = temp_dir("left-cwd");
    let lock = data.join("dtek.db.writer-lock");
    File::create(&lock).expect("a stale lock file");
    let entry = |snapshot: Vec<(PathBuf, bool, u64, SystemTime)>| {
        snapshot.into_iter().find(|entry| entry.0 == lock)
    };
    let before = entry(snapshot(&data));
    let core = Core::start(|port| core_command(&data, &cwd, port));
    assert_eq!(entry(snapshot(&data)), before);
    assert_eq!(names(&data).len(), STARTED.len() + 4, "{:?}", names(&data));
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// The outbound guard (net-guard, ADR-033 D18) is installed in core mode with
/// `POWER_OUTBOUND=loopback`: attempts to 1.1.1.1 and to example.com are refused before any
/// socket or lookup, and each is logged with the `net-guard: ` prefix that fails a
/// `run_build.py --core` run. C0's core has no outbound client, so the attempts come from the
/// debug-only `DTEK_CORE_TEST_OUTBOUND`; a release build has no such variable and makes none.
#[test]
fn the_outbound_guard_refuses_and_logs_non_loopback_attempts() {
    let root = temp_dir("guard");
    let data = startable_folder(&root.join("data-copy"));
    let cwd = temp_dir("guard-cwd");
    let mut core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("DTEK_CORE_TEST_OUTBOUND", "1.1.1.1:443,example.com:443");
        command
    });
    let guard: Vec<&String> = core
        .seen
        .iter()
        .filter(|line| line.starts_with("net-guard: ") || line.contains("DTEK_CORE_TEST_OUTBOUND"))
        .collect();
    let (refused_errno, lookup_errno) = if cfg!(windows) {
        (10061, 11001)
    } else {
        (111, -2)
    };
    let expected = if cfg!(debug_assertions) {
        vec![
            "net-guard: refused connect to 1.1.1.1:443 (POWER_OUTBOUND=loopback)".to_string(),
            format!(
                "dtek-data-api: core: DTEK_CORE_TEST_OUTBOUND: `1.1.1.1:443` refused: [Errno {refused_errno}] Connection refused (hermetic harness: ('1.1.1.1', 443))"
            ),
            "net-guard: refused lookup of 'example.com' port 443 (POWER_OUTBOUND=loopback)"
                .to_string(),
            format!(
                "dtek-data-api: core: DTEK_CORE_TEST_OUTBOUND: `example.com:443` refused: [Errno {lookup_errno}] Name lookup disabled by the hermetic harness: 'example.com'"
            ),
        ]
    } else {
        Vec::new()
    };
    assert_eq!(
        guard,
        expected.iter().collect::<Vec<_>>(),
        "{:?}",
        core.seen
    );
    // The core still answers, not ported.
    let (head, _) = core.send(b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 503 "), "{head}");
    core.seen.clear();
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// With `POWER_OUTBOUND=any` the guard lets everything through, so the debug-only trigger makes
/// no attempt at all (it would really connect) and nothing is logged with `net-guard: `.
#[test]
fn the_outbound_trigger_makes_no_attempt_unless_the_guard_is_loopback() {
    let root = temp_dir("guard-any");
    let data = startable_folder(&root.join("data-copy"));
    let cwd = temp_dir("guard-any-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command
            .env("POWER_OUTBOUND", "any")
            .env("DTEK_CORE_TEST_OUTBOUND", "1.1.1.1:443,example.com:443");
        command
    });
    assert!(
        core.seen
            .iter()
            .any(|line| line.contains("in core mode (POWER_RUST_CORE=1, POWER_OUTBOUND=any)")),
        "{:?}",
        core.seen
    );
    assert!(
        !core.seen.iter().any(|line| line.starts_with("net-guard: ")),
        "{:?}",
        core.seen
    );
    let ignored = core
        .seen
        .iter()
        .filter(|line| line.contains("DTEK_CORE_TEST_OUTBOUND"))
        .count();
    assert_eq!(
        ignored,
        usize::from(cfg!(debug_assertions)),
        "{:?}",
        core.seen
    );
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// A web root as `POWER_ORIGINAL_ROOT` names it: `app/` and `web/` with one page.
fn web_root(at: &Path) -> PathBuf {
    std::fs::create_dir_all(at.join("app")).expect("app/");
    std::fs::create_dir_all(at.join("web").join("icons")).expect("web/icons");
    std::fs::write(at.join("web").join("index.html"), "<p>index</p>").expect("index.html");
    at.to_path_buf()
}

/// With a web root, core mode answers from its own state (slice C1): `GET /health` as the
/// original writes it (`{"status":"ok","time":iso(utcnow())}` at `POWER_TEST_NOW`), a wired
/// unit's page, and the gate's refusals; what the door would hand to the original (HEAD) is not
/// ported.
#[test]
fn core_mode_answers_health_and_the_wired_units() {
    let root = temp_dir("health");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("health-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("POWER_ORIGINAL_ROOT", &web);
        command
    });
    let body = r#"{"status":"ok","time":"2026-11-20T08:00:00+00:00"}"#;
    let fields = vec![
        (
            b"content-length".to_vec(),
            body.len().to_string().into_bytes(),
        ),
        (b"content-type".to_vec(), b"application/json".to_vec()),
    ];
    let mut expected = format!("HTTP/1.1 200 OK\r\ndate: {DATE}");
    for (name, value) in security_headers_rs::port::api::finished(&fields, "/health") {
        expected.push_str(&format!(
            "\r\n{}: {}",
            String::from_utf8(name).expect("a name"),
            String::from_utf8(value).expect("a value")
        ));
    }
    expected.push_str("\r\nconnection: close");
    for request in [
        &b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"[..],
        b"GET /health?probe=-1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    ] {
        let (head, answer) = core.send(request);
        assert_eq!(head, expected);
        assert_eq!(answer, body.as_bytes());
    }
    // A static page of the wired units, from web/.
    let (head, answer) =
        core.send(b"GET /index.html HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(answer, b"<p>index</p>");
    // An admin page without a login: the gate's redirect to the login form.
    let (head, _) = core.send(b"GET /admin HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 303 See Other\r\n"), "{head}");
    // HEAD /health is the router's 405 (slice E1; before it, not ported).
    let (head, answer) =
        core.send(b"HEAD /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert_eq!(head, method_not_allowed_head("/health"));
    assert!(answer.is_empty());
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// `status_line`, `date`, `fields` with the security headers of `route_path` set on them, and
/// hyper's `connection: close` for a request that asked for it.
fn finished_head(status_line: &str, fields: &[(&str, &str)], route_path: &str) -> String {
    let fields: Vec<(Vec<u8>, Vec<u8>)> = fields
        .iter()
        .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec()))
        .collect();
    let mut head = format!("{status_line}\r\ndate: {DATE}");
    for (name, value) in security_headers_rs::port::api::finished(&fields, route_path) {
        head.push_str(&format!(
            "\r\n{}: {}",
            String::from_utf8(name).expect("a name"),
            String::from_utf8(value).expect("a value")
        ));
    }
    head.push_str("\r\nconnection: close");
    head
}

/// [`finished_head`] for a request the admin gate admitted: AdminGate's `private_send` first.
fn private_head(status_line: &str, fields: &[(&str, &str)], route_path: &str) -> String {
    let mut raw = starlette_compat::RawHeaders::from_fields(
        fields
            .iter()
            .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec()))
            .collect(),
    );
    admin_auth_rs::port::api::private_headers(&mut raw);
    let texts: Vec<(String, String)> = raw
        .fields()
        .iter()
        .map(|(name, value)| {
            (
                String::from_utf8(name.clone()).expect("a name"),
                String::from_utf8(value.clone()).expect("a value"),
            )
        })
        .collect();
    let fields: Vec<(&str, &str)> = texts
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    finished_head(status_line, &fields, route_path)
}

/// The router's 405 for a GET route (`Allow: GET`).
fn method_not_allowed_head(route_path: &str) -> String {
    finished_head(
        "HTTP/1.1 405 Method Not Allowed",
        &[
            ("allow", "GET"),
            ("content-length", "31"),
            ("content-type", "application/json"),
        ],
        route_path,
    )
}

/// uvicorn's own answer to a request its httptools parser refuses (`send_400_response`).
const UVICORN_400: &str = "HTTP/1.1 400 Bad Request\r\ndate: Fri, 20 Nov 2026 08:00:00 GMT\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: 30\r\nconnection: close\r\n\r\nInvalid HTTP request received.";

/// Slice E1, the edge without an original: what the door's guard left to the original is
/// answered by core mode as the original's server, McpGateway, BodyLimitMiddleware and router
/// answer it (rust/harness/head_parity.py --against-original proves the same bytes against the
/// original itself).
#[test]
fn core_mode_answers_what_the_door_left_to_the_original() {
    let root = temp_dir("edge");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("edge-cwd");
    let fallbacks = root.join("fallbacks.log");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command
            .env("POWER_ORIGINAL_ROOT", &web)
            .env("POWER_MCP_HOST", "mcp.test")
            .env("POWER_ADMIN_PASSWORD", "password-of-the-test")
            .env("RUST_ANYTHING_FALLBACK_LOG", &fallbacks);
        command
    });
    let send_all = |request: &[u8]| {
        let mut stream = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, core.port)))
            .expect("connect");
        stream.set_read_timeout(Some(STEP)).expect("a timeout");
        stream.write_all(request).expect("the request");
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).expect("the answer");
        answer
    };
    let method_not_allowed = br#"{"detail":"Method Not Allowed"}"#;

    // The router (fastapi-compat): another method on a GET route, its body read first; HEAD is
    // one (ADR-016). POST needs a login at the gate, so AdminGate's private headers come first.
    let (head, body) =
        core.send(b"HEAD /index.html HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert_eq!(head, method_not_allowed_head("/index.html"));
    assert!(body.is_empty());
    let (head, body) = core.send(
        b"POST /health HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer password-of-the-test\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
    );
    let fields = [
        ("allow", "GET"),
        ("content-length", "31"),
        ("content-type", "application/json"),
    ];
    assert_eq!(
        head,
        private_head("HTTP/1.1 405 Method Not Allowed", &fields, "/health")
    );
    assert_eq!(body, method_not_allowed);
    // Its 404 and `redirect_slashes`' 307 (public paths, so the gate lets them through).
    let (head, body) = core.send(b"GET /icons/ HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    let fields = [
        ("content-length", "22"),
        ("content-type", "application/json"),
    ];
    assert_eq!(
        head,
        finished_head("HTTP/1.1 404 Not Found", &fields, "/icons/")
    );
    assert_eq!(body, br#"{"detail":"Not Found"}"#);
    let (head, body) =
        core.send(b"GET /icons/x/?a=1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    let fields = [
        ("content-length", "0"),
        ("location", "http://x/icons/x?a=1"),
    ];
    assert_eq!(
        head,
        finished_head("HTTP/1.1 307 Temporary Redirect", &fields, "/icons/x/")
    );
    assert!(body.is_empty());

    // HTTP/1.0: uvicorn's `HTTP/1.1` status line, no `connection` field.
    let answer = send_all(b"GET /index.html HTTP/1.0\r\nHost: x\r\n\r\n");
    let text = String::from_utf8_lossy(&answer);
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
    assert!(
        !text.to_ascii_lowercase().contains("\r\nconnection:"),
        "{text}"
    );
    assert!(answer.ends_with(b"\r\n\r\n<p>index</p>"), "{text}");
    // The absolute form routes its path, as httptools does.
    let (head, body) =
        core.send(b"GET http://x/index.html?q=1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(body, b"<p>index</p>");
    // A head over 16 KiB, which the door left to the original for h11's sake.
    let pad = "a".repeat(20_000);
    let request =
        format!("GET /index.html HTTP/1.1\r\nHost: x\r\nX-Pad: {pad}\r\nConnection: close\r\n\r\n");
    let (head, body) = core.send(request.as_bytes());
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(body, b"<p>index</p>");

    // Several ranges: Starlette's multipart/byteranges with a random boundary.
    let (head, body) = core.send(
        b"GET /index.html HTTP/1.1\r\nHost: x\r\nRange: bytes=0-1,3-4\r\nConnection: close\r\n\r\n",
    );
    assert!(
        head.starts_with("HTTP/1.1 206 Partial Content\r\n"),
        "{head}"
    );
    let boundary = head
        .split("\r\n")
        .find_map(|line| line.strip_prefix("content-type: multipart/byteranges; boundary="))
        .expect("a multipart content-type");
    assert_eq!(boundary.len(), 26);
    assert!(
        boundary
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    );
    let part = |range: &str, bytes: &str| {
        format!(
            "--{boundary}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Range: bytes {range}/12\r\n\r\n{bytes}\r\n"
        )
    };
    let expected = format!("{}{}--{boundary}--", part("0-1", "<p"), part("3-4", "in"));
    assert_eq!(String::from_utf8_lossy(&body), expected);
    assert!(
        head.contains(&format!("\r\ncontent-length: {}\r\n", expected.len())),
        "{head}"
    );

    // What uvicorn's httptools parser refuses: its own 400, before any middleware.
    for request in [
        &b"GET /index.html HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n"[..],
        b"GET /index.html HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        b"GET /index.html HTTP/1.1\r\nHost: x\r\nX-A: b\r\n c\r\n\r\n",
        b"GET /index.html HTTP/1.1\r\nHost: x\r\nX-A : b\r\n\r\n",
        b"FOO /index.html HTTP/1.1\r\nHost: x\r\n\r\n",
        b"GET http://x HTTP/1.1\r\nHost: x\r\n\r\n",
    ] {
        let answer = send_all(request);
        assert_eq!(
            String::from_utf8_lossy(&answer),
            UVICORN_400,
            "{:?}",
            String::from_utf8_lossy(request)
        );
    }

    // McpGateway: a Host it refuses, the MCP host's other paths, /mcp on the regular host, and
    // /mcp on the MCP host itself, which its `_handle` answers since slice R8 (the switch is off).
    let mcp = |status_line: &str, length: &str, route_path: &str| {
        finished_head(
            status_line,
            &[
                ("cache-control", "private, no-store"),
                ("x-content-type-options", "nosniff"),
                ("content-length", length),
                ("content-type", "application/json"),
            ],
            route_path,
        )
    };
    let (head, body) = core.send(b"GET /health HTTP/1.1\r\nHost: a b\r\nConnection: close\r\n\r\n");
    assert_eq!(head, mcp("HTTP/1.1 400 Bad Request", "32", "/health"));
    assert_eq!(body, br#"{"detail":"Invalid Host header"}"#);
    for (request, route_path) in [
        (
            &b"GET / HTTP/1.1\r\nHost: MCP.test.\r\nConnection: close\r\n\r\n"[..],
            "/",
        ),
        (
            b"GET /mcp HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            "/mcp",
        ),
        (
            b"POST /mcp/ HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            "/mcp/",
        ),
    ] {
        let (head, body) = core.send(request);
        assert_eq!(head, mcp("HTTP/1.1 404 Not Found", "22", route_path));
        assert_eq!(body, br#"{"detail":"Not found"}"#);
    }
    let (head, body) = core.send(
        b"POST /mcp HTTP/1.1\r\nHost: mcp.test\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    );
    assert_eq!(head, mcp("HTTP/1.1 503 Service Unavailable", "35", "/mcp"));
    assert_eq!(body, br#"{"detail":"MCP server is disabled"}"#);

    // `100 Continue` goes out exactly when the original's code reads the body: before the
    // router's answer (BodyLimitMiddleware reads it), never before a refusal of the gate.
    let answer = send_all(
        b"POST /health HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer password-of-the-test\r\nContent-Length: 5\r\nExpect: 100-continue\r\nConnection: close\r\n\r\nhello",
    );
    let text = String::from_utf8_lossy(&answer);
    assert!(
        text.starts_with("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 405 Method Not Allowed\r\n"),
        "{text}"
    );
    let answer = send_all(
        b"POST /status HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",
    );
    let text = String::from_utf8_lossy(&answer);
    assert!(text.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{text}");

    // A head beyond hyper's limit is hyper's 431 (or a reset), as in door mode.
    let pad = "a".repeat(450_000);
    let request = format!("GET /index.html HTTP/1.1\r\nHost: x\r\nX-Pad: {pad}\r\n\r\n");
    let mut stream =
        TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, core.port))).expect("connect");
    stream.set_read_timeout(Some(STEP)).expect("a timeout");
    let _ = stream.write_all(request.as_bytes());
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    assert!(
        answer.is_empty() || answer.starts_with(b"HTTP/1.1 431 "),
        "{:?}",
        String::from_utf8_lossy(&answer[..answer.len().min(80)])
    );

    // Nothing was left not ported (since slice R8, /mcp on the MCP host neither).
    let log = std::fs::read_to_string(&fallbacks).expect("the fallback log");
    assert!(log.is_empty(), "{log}");
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// A raw connection to a core, read with a deadline.
struct Wire {
    stream: TcpStream,
    read: Vec<u8>,
    closed: bool,
}

impl Wire {
    fn open(port: u16) -> Wire {
        let stream =
            TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).expect("connect");
        Wire {
            stream,
            read: Vec::new(),
            closed: false,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).expect("the request");
    }

    /// Reads until `enough` holds for what was read, the connection ends, or `within` passes;
    /// whether `enough` held.
    fn read_until(&mut self, within: Duration, enough: impl Fn(&[u8]) -> bool) -> bool {
        let deadline = Instant::now() + within;
        let mut chunk = [0u8; 65536];
        while !enough(&self.read) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || self.closed {
                return false;
            }
            self.stream.set_read_timeout(Some(left)).expect("a timeout");
            match self.stream.read(&mut chunk) {
                Ok(0) => self.closed = true,
                Ok(count) => self.read.extend_from_slice(&chunk[..count]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => self.closed = true,
            }
        }
        true
    }

    /// Reads `count` whole answers (each head with its `content-length` body), within `within`.
    fn answers(&mut self, count: usize, within: Duration) -> bool {
        self.read_until(within, |read| whole_answers(read) >= count)
    }

    /// Takes what was read so far.
    fn take(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.read)).into_owned()
    }
}

/// How many whole answers `bytes` holds: interim `100` heads count as answers of their own.
fn whole_answers(bytes: &[u8]) -> usize {
    let mut count = 0;
    let mut rest = bytes;
    while let Some(end) = rest.windows(4).position(|window| window == b"\r\n\r\n") {
        let head = String::from_utf8_lossy(&rest[..end]).to_ascii_lowercase();
        let length = head
            .split("\r\n")
            .find_map(|line| line.strip_prefix("content-length: "))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let Some(next) = rest.get(end + 4 + length..) else {
            break;
        };
        count += 1;
        rest = next;
    }
    count
}

/// Review of slice E1: the answers core mode makes around request bodies and connections come
/// when and as the original's do. An answer made without reading the body goes out at once and
/// the body is read after it (keeping the connection when it all arrives); a client that goes
/// away mid-body gets nothing, a body uvicorn's parser refuses gets uvicorn's `400`; `100
/// Continue` precedes every answer that `BodyLimitMiddleware`'s read reaches, a bodiless request
/// included; several spaces in a request line are llhttp's; and a refused head behind the first
/// one in the same read leaves only uvicorn's `400`.
#[test]
fn core_mode_answers_around_bodies_and_connections_as_uvicorn_does() {
    let root = temp_dir("wire");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("wire-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command
            .env("POWER_ORIGINAL_ROOT", &web)
            .env("POWER_MCP_HOST", "mcp.test")
            .env("POWER_ADMIN_PASSWORD", "password-of-the-test");
        command
    });
    let at_once = Duration::from_secs(3);
    let bearer = "Authorization: Bearer password-of-the-test";

    // Answered without reading the body (none of which is sent): at once, not after the drain.
    for (request, status_line) in [
        (
            format!(
                "POST /nope HTTP/1.1\r\nHost: x\r\n{bearer}\r\nContent-Length: 1048577\r\n\r\n"
            ),
            "HTTP/1.1 413 ",
        ),
        (
            "POST /nope HTTP/1.1\r\nHost: mcp.test\r\nContent-Length: 100\r\n\r\n".to_string(),
            "HTTP/1.1 404 Not Found\r\n",
        ),
        (
            "POST /nope HTTP/1.1\r\nContent-Length: 100\r\n\r\n".to_string(),
            "HTTP/1.1 400 Bad Request\r\n",
        ),
        (
            "POST /status HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\n".to_string(),
            "HTTP/1.1 401 Unauthorized\r\n",
        ),
    ] {
        let mut wire = Wire::open(core.port);
        wire.send(request.as_bytes());
        let answered = wire.answers(1, at_once);
        let text = wire.take();
        assert!(
            answered && text.starts_with(status_line),
            "{request}: {text:?}"
        );
    }

    // With `Expect: 100-continue` no interim answer goes out before such an answer, and a body
    // the client sends after it keeps the connection, as uvicorn's parser reads it.
    let mut wire = Wire::open(core.port);
    wire.send(
        b"POST /nope HTTP/1.1\r\nHost: mcp.test\r\nContent-Length: 3\r\nExpect: 100-continue\r\n\r\n",
    );
    assert!(wire.answers(1, at_once), "{:?}", wire.take());
    let text = wire.take();
    assert!(text.starts_with("HTTP/1.1 404 Not Found\r\n"), "{text:?}");
    wire.send(b"abcGET /health HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(wire.answers(1, at_once), "{:?}", wire.take());
    let text = wire.take();
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text:?}");

    // `100 Continue` before the router's answer when the request has no body: the original's
    // BodyLimitMiddleware calls receive() all the same.
    for (request, status_line) in [
        (
            "HEAD /health HTTP/1.1\r\nHost: x\r\nExpect: 100-continue\r\n\r\n",
            "HTTP/1.1 405 Method Not Allowed\r\n",
        ),
        (
            "GET /health HTTP/1.1\r\nHost: x\r\nExpect: 100-continue\r\n\r\n",
            "HTTP/1.1 200 OK\r\n",
        ),
    ] {
        let mut wire = Wire::open(core.port);
        wire.send(request.as_bytes());
        // Two heads (a HEAD answer has no body to wait for).
        let answered = wire.read_until(at_once, |read| {
            read.windows(4)
                .filter(|window| window == b"\r\n\r\n")
                .count()
                >= 2
        });
        let text = wire.take();
        assert!(
            answered && text.starts_with(&format!("HTTP/1.1 100 Continue\r\n\r\n{status_line}")),
            "{request}: {text:?}"
        );
    }

    // A client that goes away mid-body gets nothing; a chunk uvicorn's parser refuses gets its
    // 400 (sent after the head, so hyper reads it).
    let mut wire = Wire::open(core.port);
    wire.send(
        format!("POST /nope HTTP/1.1\r\nHost: x\r\n{bearer}\r\nContent-Length: 10\r\n\r\nabc")
            .as_bytes(),
    );
    std::thread::sleep(Duration::from_millis(300));
    wire.stream
        .shutdown(std::net::Shutdown::Write)
        .expect("a half close");
    wire.read_until(at_once, |_| false);
    assert!(wire.closed, "the connection stays open");
    assert_eq!(wire.take(), "");
    let mut wire = Wire::open(core.port);
    wire.send(
        format!("POST /nope HTTP/1.1\r\nHost: x\r\n{bearer}\r\nTransfer-Encoding: chunked\r\n\r\n")
            .as_bytes(),
    );
    std::thread::sleep(Duration::from_millis(300));
    wire.send(b"zz\r\nabc\r\n0\r\n\r\n");
    wire.read_until(at_once, |_| false);
    assert_eq!(wire.take(), UVICORN_400);

    // Several spaces between the parts of a request line: llhttp takes them.
    let (head, body) = core.send(b"GET  /health  HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(body.starts_with(b"{\"status\":\"ok\""), "{body:?}");

    // A refused head read together with the first: uvicorn writes its 400 and nothing else.
    for second in [
        &b"FOO /health HTTP/1.1\r\nHost: x\r\n\r\n"[..],
        b"CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: x\r\n\r\n",
        b"POST /nope HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nContent-Length: 3\r\n\r\nabc",
        b"GET /health HTTP/1.1\nHost: x\n\n",
    ] {
        let mut wire = Wire::open(core.port);
        wire.send(&[&b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n"[..], second].concat());
        wire.read_until(at_once, |_| false);
        assert_eq!(
            wire.take(),
            UVICORN_400,
            "{:?}",
            String::from_utf8_lossy(second)
        );
    }

    // BodyLimitMiddleware's 408 comes when its read times out (15 s), not a drain later.
    let started = Instant::now();
    let mut wire = Wire::open(core.port);
    wire.send(
        format!("POST /nope HTTP/1.1\r\nHost: x\r\n{bearer}\r\nContent-Length: 10\r\n\r\nabc")
            .as_bytes(),
    );
    let answered = wire.answers(1, Duration::from_secs(22));
    let text = wire.take();
    assert!(answered && text.starts_with("HTTP/1.1 408 "), "{text:?}");
    assert!(
        started.elapsed() < Duration::from_secs(19),
        "{:?}",
        started.elapsed()
    );

    drop(core);
    remove(&root);
    remove(&cwd);
}

/// The real clock's traces in `text`: an ISO date within a day of the real now, or a run of
/// digits whose first ten are Unix seconds within three days of it (seconds, milliseconds,
/// microseconds and nanoseconds alike).
fn real_now_traces(text: &str, now: SystemTime) -> Vec<String> {
    let seconds = now
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_secs();
    let days = |offset: i64| {
        let at = seconds as i64 + offset * 86_400;
        let (year, month, day) = civil(at.div_euclid(86_400));
        format!("{year:04}-{month:02}-{day:02}")
    };
    let mut found: Vec<String> = [-1, 0, 1]
        .into_iter()
        .map(days)
        .filter(|date| text.contains(date.as_str()))
        .collect();
    let digits: Vec<&str> = text
        .split(|c: char| !c.is_ascii_digit())
        .filter(|run| run.len() >= 10)
        .collect();
    for run in digits {
        let Ok(value) = run[..10].parse::<u64>() else {
            continue;
        };
        if value.abs_diff(seconds) < 3 * 86_400 {
            found.push(run.to_string());
        }
    }
    found
}

/// Days since 1970-01-01 as a proleptic Gregorian date (Howard Hinnant's `civil_from_days`).
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// The runtime check next to tests/test_rust_wall_clock.py's grep gate (routes plan sections
/// 3.9 and 4.10): a core started under a `POWER_TEST_NOW` far from the real now builds its
/// state, runs the lifespan's start and its start-up work, writes its application log and
/// problems log and answers requests; nothing it writes (the database and its WAL, the admin
/// files, `.feed-hw`, both logs, stderr, the `date` of every answer) carries the real now.
/// The stop chain's writes are covered by the first-start parity matrix
/// (rust/harness/first_start.py), whose runs stop cleanly and whose timestamps must equal the
/// original's under the frozen clock.
#[test]
fn no_wall_clock_read_reaches_the_outputs_under_power_test_now() {
    let root = temp_dir("wall-clock");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("wall-clock-cwd");
    let mut core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command
            .env("POWER_TEST_NOW", "2031-05-06T07:08:09+00:00")
            .env("POWER_ORIGINAL_ROOT", &web)
            .env("POWER_LOG_FILE", data.join("service.log"))
            .env("POWER_SHARED_PROBLEMS_FILE", data.join("problems.log"));
        command
    });
    let mut written = String::new();
    for request in [
        &b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"[..],
        b"GET /index.html HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        b"GET /admin HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        b"GET /api/admin/session HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        b"GET /api/v1/sources HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer wrong\r\nConnection: close\r\n\r\n",
    ] {
        let (head, body) = core.send(request);
        assert!(
            head.contains("\r\ndate: Tue, 06 May 2031 07:08:09 GMT"),
            "{head}"
        );
        written.push_str(&head);
        written.push_str(&String::from_utf8_lossy(&body));
    }
    let _ = core.child.kill();
    let _ = core.child.wait();
    // The rest of stderr, up to the end of the stream.
    while let Ok(line) = core.lines.recv_timeout(Duration::from_secs(2)) {
        core.seen.push(line);
    }
    let records: Vec<&String> = core
        .seen
        .iter()
        .filter(|line| {
            let bytes = line.as_bytes();
            bytes.len() > 24 && bytes[..4].iter().all(u8::is_ascii_digit) && bytes[13] == b':'
        })
        .collect();
    assert!(
        records.len() >= 2,
        "the start-up's log records: {:?}",
        core.seen
    );
    for record in &records {
        assert!(record.starts_with("2031-05-06 "), "{record}");
    }
    for line in &core.seen {
        written.push_str(line);
        written.push('\n');
    }
    for name in [
        "dtek.db",
        "dtek.db-wal",
        "dtek.db.feed-hw",
        "admin_password",
        "admin_sessions.json",
        "service.log",
        "problems.log",
    ] {
        if let Ok(bytes) = std::fs::read(data.join(name)) {
            written.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    // The test's own folder names carry the real now (`temp_dir`).
    for folder in [&root, &cwd] {
        written = written.replace(&folder.display().to_string(), "<folder>");
    }
    assert!(
        written.contains("2031-05-06"),
        "the frozen instant is in the outputs"
    );
    let traces = real_now_traces(&written, SystemTime::now());
    assert!(
        traces.is_empty(),
        "the real clock reached the outputs: {traces:?}"
    );
    // The check itself finds a real-clock trace.
    let planted = format!(
        "{}",
        SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("a clock after 1970")
            .as_millis()
    );
    assert_eq!(real_now_traces(&planted, SystemTime::now()), [planted]);
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// main.py:159-164: a KD or YASNO start that fails is logged with `log.exception`, and the start
/// goes on. The record carries the exception after the message, as the original's traceback ends
/// with it (`sqlite3.DatabaseError: file is not a database`); here the line is `<class>:
/// <message>`, without the frames and the module prefix (rust/app/README.md, Core mode).
#[test]
fn a_failed_kd_or_yasno_start_logs_its_exception() {
    let root = temp_dir("kd-failed");
    let data = startable_folder(&root.join("data-copy"));
    let garbage = b"this is not a database, padded ".repeat(64);
    std::fs::write(data.join("kd.db"), &garbage).expect("kd.db");
    std::fs::write(data.join("yasno.db"), &garbage).expect("yasno.db");
    let cwd = temp_dir("kd-failed-cwd");
    let mut core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("KD_ENABLED", "1").env("YASNO_ENABLED", "1");
        command
    });
    for failed in [
        " ERROR dtek.api: Kyiv Digital: старт не вдався, HTTP працює далі",
        " ERROR dtek.api: YASN\u{43e}: старт не вдався, HTTP працює далі",
    ] {
        let at = core
            .seen
            .iter()
            .position(|line| line.ends_with(failed))
            .unwrap_or_else(|| panic!("no `{failed}` record: {:?}", core.seen));
        assert_eq!(
            core.seen.get(at + 1).map(String::as_str),
            Some("DatabaseError: file is not a database"),
            "{:?}",
            core.seen
        );
    }
    // The start went on: the port is open.
    let (head, _) = core.send(b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 "), "{head}");
    let _ = core.child.kill();
    let _ = core.child.wait();
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// A request with a JSON body that asks to close, from `client` (`X-Forwarded-For`).
fn post(target: &str, client: &str, fields: &[&str], body: &str) -> Vec<u8> {
    let mut head = format!(
        "POST {target} HTTP/1.1\r\nHost: 127.0.0.1:8000\r\nConnection: close\r\nX-Forwarded-For: {client}\r\n"
    );
    for field in fields {
        head.push_str(field);
        head.push_str("\r\n");
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    head.into_bytes()
}

/// A GET that asks to close, with `fields`.
fn get(target: &str, fields: &[&str]) -> Vec<u8> {
    let mut head =
        format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:8000\r\nConnection: close\r\n");
    for field in fields {
        head.push_str(field);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    head.into_bytes()
}

/// The value of the first `name` field of a head.
fn field<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n")
        .filter_map(|line| line.split_once(": "))
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// Slice R1: core mode answers main.py's own routes (`/status`, `/poll`, `/api/v1/sources`, the
/// frozen `/openapi.json`) from its state, and the login and logout over the one `AdminAuth` it
/// shares with the admin gate: the login lockout (the endpoint's 401s, then the gate's 429
/// before the body is read), `RequestSecurity`'s login bucket, a session the gate admits at
/// once, and a logout that revokes it at once and saves `admin_sessions.json`. The password is
/// the one core mode wrote at its first start (`resolve_password`, admin-auth-rs).
#[test]
fn core_mode_answers_the_main_py_routes_login_and_logout() {
    let root = temp_dir("r1");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("r1-cwd");
    let mut core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("POWER_ORIGINAL_ROOT", &web);
        command
    });
    let written = std::fs::read_to_string(data.join("admin_password")).expect("the password file");
    let password = written.trim_end().to_string();
    assert_eq!(password.len(), 24, "token_urlsafe(18): {written:?}");
    let bearer = format!("Authorization: Bearer {password}");

    // The frozen /openapi.json, behind the gate.
    let frozen = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/core/openapi.json"))
        .expect("the frozen schema");
    let (head, body) = core.send(&get("/openapi.json", &[&bearer]));
    let length = frozen.len().to_string();
    let fields = [
        ("content-length", length.as_str()),
        ("content-type", "application/json"),
    ];
    assert_eq!(
        head,
        private_head("HTTP/1.1 200 OK", &fields, "/openapi.json")
    );
    assert_eq!(body, frozen);
    let (head, _) = core.send(&get("/openapi.json", &[]));
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");

    // get_db: an unknown source is the 404 with its repr; the last `source` wins.
    let (head, body) = core.send(&get("/status?source=O%27Brien", &[&bearer]));
    let detail = r#"{"detail":"Джерело \"O'Brien\" не знайдено"}"#;
    let length = detail.len().to_string();
    let fields = [
        ("content-length", length.as_str()),
        ("content-type", "application/json"),
    ];
    assert_eq!(
        head,
        private_head("HTTP/1.1 404 Not Found", &fields, "/status")
    );
    assert_eq!(String::from_utf8(body).expect("UTF-8"), detail);
    let (head, body) = core.send(&get("/status?source=nope&source=dtek-odesa", &[&bearer]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let status: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    let keys: Vec<&str> = status
        .as_object()
        .expect("a dict")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "server_time",
            "source",
            "polling",
            "proxy",
            "latest_snapshot",
            "stats",
            "recent_runs"
        ]
    );
    assert_eq!(status["server_time"], "2026-11-20T08:00:00.000+00:00");
    assert_eq!(status["source"]["id"], "dtek-odesa");
    assert_eq!(status["polling"]["enabled"], false);
    assert_eq!(status["polling"]["running"], false);
    assert_eq!(status["polling"]["fetcher"], serde_json::Value::Null);
    assert_eq!(status["latest_snapshot"], serde_json::Value::Null);
    assert_eq!(status["stats"]["snapshots"], 0);
    assert!(String::from_utf8_lossy(&body).contains(r#""interval_seconds":31536000.0"#));

    // POST /poll: a source without a poller is the 409; nothing is fetched.
    let (head, body) = core.send(&post(
        "/poll?source=dtek-odesa",
        "198.51.100.1",
        &[&bearer],
        "",
    ));
    assert!(head.starts_with("HTTP/1.1 409 Conflict\r\n"), "{head}");
    assert_eq!(
        String::from_utf8(body).expect("UTF-8"),
        r#"{"detail":"Опитування цього джерела вимкнено в конфігурації"}"#
    );

    // /api/v1/sources: the public view, and the admin's with the private cache rule.
    let (head, body) = core.send(&get("/api/v1/sources", &[]));
    assert_eq!(field(&head, "cache-control"), Some("no-store"), "{head}");
    assert_eq!(
        field(&head, "vary"),
        Some("Cookie, Authorization"),
        "{head}"
    );
    let public: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(public["default_source"], "dtek-kyiv");
    assert!(public["sources"][0].get("adapter").is_none(), "{public}");
    let (head, body) = core.send(&get("/api/v1/sources", &[&bearer]));
    assert_eq!(
        field(&head, "cache-control"),
        Some("private, no-store"),
        "{head}"
    );
    let private: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(private["count"], public["count"]);
    assert_eq!(private["sources"][0]["adapter"], "dtek");
    assert_eq!(private["sources"][0]["last_error"], serde_json::Value::Null);

    // The login lockout: ten wrong passwords are the endpoint's 401s and lock the client; the
    // eleventh attempt, even with the password, is the gate's 429 before its body is read.
    let wrong = r#"{"password": "wrong-password"}"#;
    let json = "Content-Type: application/json";
    for _ in 0..10 {
        let (head, body) = core.send(&post("/api/admin/login", "198.51.100.9", &[json], wrong));
        assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
        assert_eq!(
            String::from_utf8(body).expect("UTF-8"),
            r#"{"detail":"Неправильний пароль"}"#
        );
    }
    core.wait_for_line(|line| {
        line.ends_with(" WARNING power.admin: Спроби входу (login) з 198.51.100.9 заблоковано на 15 хв після 10 невдалих")
    });
    let correct = format!(r#"{{"password": "{password}"}}"#);
    let (head, _) = core.send(&post("/api/admin/login", "198.51.100.9", &[json], &correct));
    assert!(
        head.starts_with("HTTP/1.1 429 Too Many Requests\r\n"),
        "{head}"
    );
    assert_eq!(field(&head, "retry-after"), Some("900"), "{head}");

    // A login: the session cookie, which the gate admits at once.
    let (head, body) = core.send(&post(
        "/api/admin/login",
        "198.51.100.10",
        &[json],
        &correct,
    ));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(field(&head, "cache-control"), Some("no-store"), "{head}");
    assert_eq!(
        String::from_utf8(body).expect("UTF-8"),
        r#"{"authenticated":true,"expires_at":"2026-12-20T08:00:00+00:00"}"#
    );
    core.wait_for_line(|line| line.ends_with(" INFO power.admin: Вхід в адмінку з 198.51.100.10"));
    let set_cookie = field(&head, "set-cookie").expect("a cookie");
    assert!(
        set_cookie.ends_with("; HttpOnly; Max-Age=2592000; Path=/; SameSite=lax"),
        "{set_cookie}"
    );
    let token = set_cookie
        .strip_prefix("power_admin=")
        .and_then(|rest| rest.split(';').next())
        .expect("the value");
    let cookie = format!("Cookie: power_admin={token}");
    let (head, _) = core.send(&get("/status", &[&cookie]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");

    // The logout revokes the session at once and saves admin_sessions.json.
    let nonce = token.split('.').nth(1).expect("a nonce");
    let (head, body) = core.send(&post("/api/admin/logout", "198.51.100.10", &[&cookie], ""));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(
        field(&head, "set-cookie"),
        Some(
            r#"power_admin=""; expires=Fri, 20 Nov 2026 08:00:00 GMT; HttpOnly; Max-Age=0; Path=/; SameSite=lax"#
        )
    );
    assert_eq!(
        String::from_utf8(body).expect("UTF-8"),
        r#"{"authenticated":false}"#
    );
    let sessions =
        std::fs::read_to_string(data.join("admin_sessions.json")).expect("the sessions file");
    assert!(
        sessions.contains(&format!("\"{nonce}\": 1797753600")),
        "{sessions}"
    );
    let (head, _) = core.send(&get("/status", &[&cookie]));
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
    let (_, body) = core.send(&get("/api/admin/session", &[&cookie]));
    assert!(String::from_utf8_lossy(&body).starts_with(r#"{"authenticated":false,"#));
    // A logout from another site is refused and revokes nothing.
    let (head, _) = core.send(&post(
        "/api/admin/logout",
        "198.51.100.11",
        &["Sec-Fetch-Site: cross-site"],
        "",
    ));
    assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{head}");

    // RequestSecurity's login bucket: 30 a minute per client, before the gate and the body.
    for _ in 0..30 {
        let (head, _) = core.send(&post("/api/admin/login", "198.51.100.12", &[json], "{"));
        assert!(
            head.starts_with("HTTP/1.1 422 Unprocessable Content\r\n"),
            "{head}"
        );
    }
    let (head, body) = core.send(&post("/api/admin/login", "198.51.100.12", &[json], "{"));
    assert!(
        head.starts_with("HTTP/1.1 429 Too Many Requests\r\n"),
        "{head}"
    );
    assert_eq!(
        String::from_utf8(body).expect("UTF-8"),
        r#"{"detail":"Забагато запитів. Спробуйте пізніше."}"#
    );
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// A request with a JSON body that asks to close.
fn with_body(method: &str, target: &str, fields: &[&str], body: &str) -> Vec<u8> {
    let mut head = format!(
        "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:8000\r\nConnection: close\r\nContent-Type: application/json\r\n"
    );
    for field in fields {
        head.push_str(field);
        head.push_str("\r\n");
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    head.into_bytes()
}

fn json_of(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).expect("a JSON answer")
}

/// Slice R2: core mode answers the proxy admin routes (app/proxy.py:1554-1741) from its state:
/// the proxy settings it saves and reads back, `_ProxyAdminRoute`'s constant 422, the route's own
/// 422s and 404s, the pool, the provider log, an import whose new entry is checked in the
/// background (on loopback, so the outbound guard is never asked), and a health check of a proxy
/// on loopback. Nothing here connects beyond 127.0.0.1.
#[test]
fn core_mode_answers_the_proxy_admin_routes() {
    let root = temp_dir("r2");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("r2-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("POWER_ORIGINAL_ROOT", &web);
        command
    });
    let written = std::fs::read_to_string(data.join("admin_password")).expect("the password file");
    let bearer = format!("Authorization: Bearer {}", written.trim_end());
    let bearer = [bearer.as_str()];
    let detail = |body: &[u8]| json_of(body)["detail"].clone();

    // The settings and the pool of a fresh database.
    let (head, body) = core.send(&get("/api/admin/proxy", &bearer));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(field(&head, "cache-control"), Some("private, no-store"));
    let status = json_of(&body);
    assert_eq!(status["provider_proxy_required"], false);
    assert_eq!(status["last_health_check"], serde_json::Value::Null);
    assert_eq!(status["pool"]["total_count"], 0);

    // What FastAPI refuses is `_ProxyAdminRoute`'s constant 422; the route's own 422 follows.
    for body in ["{", "[]", r#"{"port": 0}"#, r#"{"extra": 1}"#] {
        let (head, answer) = core.send(&with_body("PUT", "/api/admin/proxy", &bearer, body));
        assert!(head.starts_with("HTTP/1.1 422 "), "{body}: {head}");
        assert_eq!(detail(&answer), "Некоректні параметри проксі", "{body}");
    }
    // A lone surrogate, which pydantic refuses wherever it is (R2 review), on every body route.
    for (method, path, body) in [
        ("PUT", "/api/admin/proxy", r#"{"host": "\ud800"}"#),
        ("POST", "/api/admin/proxy/check", r#"{"\udc00": 1}"#),
        (
            "POST",
            "/api/admin/proxy/pool/import",
            r#"{"text": "1.2.3.4:5\udfff"}"#,
        ),
        ("POST", "/api/admin/proxy/pool/use", r#"["\ud800"]"#),
        ("POST", "/api/admin/proxy/pool", r#"{"host": "\ud800"} x"#),
    ] {
        let (head, answer) = core.send(&with_body(method, path, &bearer, body));
        assert!(head.starts_with("HTTP/1.1 422 "), "{path} {body}: {head}");
        assert_eq!(detail(&answer), "Некоректні параметри проксі", "{body}");
    }
    for body in ["{}", r#"{"host": null}"#] {
        let (head, answer) = core.send(&with_body("PUT", "/api/admin/proxy", &bearer, body));
        assert!(head.starts_with("HTTP/1.1 422 "), "{body}: {head}");
        assert_eq!(detail(&answer), "Вкажіть параметри проксі для збереження");
    }
    let (_, answer) = core.send(&with_body(
        "PUT",
        "/api/admin/proxy",
        &bearer,
        r#"{"host": "a/b"}"#,
    ));
    assert!(
        detail(&answer).as_str().is_some_and(|d| !d.is_empty()),
        "{answer:?}"
    );

    // A save is the service's settings at once and the proxy_settings row.
    let update = r#"{"host": "10.0.0.9", "port": "3128", "proxy_type": "http", "username": "u", "password": "p"}"#;
    let (head, answer) = core.send(&with_body("PUT", "/api/admin/proxy", &bearer, update));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let saved = json_of(&answer);
    assert_eq!(
        (saved["host"].clone(), saved["port"].clone()),
        ("10.0.0.9".into(), 3128.into())
    );
    assert_eq!(saved["has_auth"], true);
    let (_, body) = core.send(&get("/api/admin/proxy", &bearer));
    assert_eq!(json_of(&body)["url"], "http://10.0.0.9:3128");
    let db = rusqlite::Connection::open(data.join("dtek.db")).expect("the database");
    let row: (String, i64, String) = db
        .query_row(
            "SELECT host, port, username FROM proxy_settings WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("the saved row");
    assert_eq!(row, ("10.0.0.9".into(), 3128, "u".into()));
    drop(db);

    // Query parameters: lax ints, the last value, the constant 422 for what FastAPI refuses.
    let (head, body) = core.send(&get("/api/admin/proxy/pool?limit=5&limit=%2B1", &bearer));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["proxies"], serde_json::json!([]));
    let (head, body) = core.send(&get("/api/admin/proxy/pool?limit=1.5", &bearer));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(detail(&body), "Некоректні параметри проксі");
    let (head, body) = core.send(&get("/api/admin/proxy/logs?limit=3", &bearer));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let keys: Vec<String> = json_of(&body)
        .as_object()
        .expect("a dict")
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, ["count", "total_matching", "summary", "logs"]);
    let clear = b"DELETE /api/admin/proxy/logs?scope=all HTTP/1.1\r\nHost: 127.0.0.1:8000\r\nConnection: close\r\n";
    let mut clear = clear.to_vec();
    clear.extend_from_slice(format!("{}\r\n\r\n", bearer[0]).as_bytes());
    let (head, body) = core.send(&clear);
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body), serde_json::json!({"cleared": 0}));

    // The pool: an import whose new entry (on loopback) is checked in the background, the 404s.
    let list = r#"{"text": "127.0.0.1:9\nbad line\n127.0.0.1:9"}"#;
    let (head, body) = core.send(&with_body(
        "POST",
        "/api/admin/proxy/pool/import",
        &bearer,
        list,
    ));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let imported = json_of(&body);
    assert_eq!(
        (imported["added"].clone(), imported["duplicates"].clone()),
        (1.into(), 1.into())
    );
    assert_eq!(imported["errors"][0]["line"], 2);
    assert_eq!(imported["pool"]["total_count"], 1);
    let use_missing = r#"{"address": "192.0.2.99:80"}"#;
    let (head, body) = core.send(&with_body(
        "POST",
        "/api/admin/proxy/pool/use",
        &bearer,
        use_missing,
    ));
    assert!(head.starts_with("HTTP/1.1 404 "), "{head}");
    assert_eq!(detail(&body), "Проксі не знайдено в пулі");
    let removal = format!(
        "DELETE /api/admin/proxy/pool?address=192.0.2.99:80 HTTP/1.1\r\nHost: 127.0.0.1:8000\r\nConnection: close\r\n{}\r\n\r\n",
        bearer[0]
    );
    let (head, _) = core.send(removal.as_bytes());
    assert!(head.starts_with("HTTP/1.1 404 "), "{head}");

    // A health check of a proxy on loopback that refuses: the check's result, kept as the last.
    let check = r#"{"host": "127.0.0.1", "port": 9, "proxy_type": "http"}"#;
    let (head, body) = core.send(&with_body("POST", "/api/admin/proxy/check", &bearer, check));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let checked = json_of(&body);
    assert_eq!(checked["ok"], false, "{checked}");
    let (_, body) = core.send(&get("/api/admin/proxy", &bearer));
    assert_eq!(json_of(&body)["last_health_check"], checked);

    // The gate stays in front: no bearer, no answer of the route.
    let (head, _) = core.send(&get("/api/admin/proxy", &[]));
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
    let mut stderr = core.seen.join("\n");
    while let Ok(line) = core.lines.try_recv() {
        stderr.push('\n');
        stderr.push_str(&line);
    }
    assert!(!stderr.contains("net-guard: "), "{stderr}");
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// Slice R3: core mode answers the street sweep admin routes (app/admin_sweep_api.py:241-338)
/// from its state's sweeps, with the sweep switched off as the harness runs it: the overview and
/// a source's status through their response models, `PrivateRoute`'s constant 422 and headers,
/// `_sweep_errors`' 404 and 409, the route's own 422, a pause and a stop of an idle job, and the
/// Kyiv group sweep's settings saved and read back. Nothing here reaches a provider.
#[test]
fn core_mode_answers_the_street_sweep_routes() {
    let root = temp_dir("r3");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("r3-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("POWER_ORIGINAL_ROOT", &web);
        command
    });
    let written = std::fs::read_to_string(data.join("admin_password")).expect("the password file");
    let bearer = format!("Authorization: Bearer {}", written.trim_end());
    let bearer = [bearer.as_str()];
    let detail = |body: &[u8]| json_of(body)["detail"].clone();
    let private = |head: &str| {
        assert_eq!(
            field(head, "cache-control"),
            Some("private, no-store"),
            "{head}"
        );
        assert_eq!(field(head, "pragma"), Some("no-cache"), "{head}");
    };

    // The overview through `SweepOverview`, and a source through `SweepSource`.
    let (head, body) = core.send(&get("/api/admin/street-sweep", &bearer));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    private(&head);
    let overview = json_of(&body);
    let keys: Vec<String> = overview
        .as_object()
        .expect("a dict")
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, ["server_time", "enabled", "limits", "sources"]);
    assert_eq!(overview["enabled"], false);
    assert_eq!(overview["limits"]["max_delay_seconds"], 600.0);
    let first = &overview["sources"][0];
    assert_eq!(first["source_id"], "dtek-kyiv");
    assert_eq!(first["jobs"]["all"]["state"], "idle");
    let (head, body) = core.send(&get("/api/admin/street-sweep/dtek-kyiv", &bearer));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(&json_of(&body), first);

    // `_sweep_errors`: an unknown source is 404, a switched-off sweep 409; PrivateRoute's 422.
    let (head, body) = core.send(&get("/api/admin/street-sweep/nope", &bearer));
    assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"), "{head}");
    private(&head);
    assert_eq!(detail(&body), "Джерело не знайдено");
    let long = format!("/api/admin/street-sweep/{}", "s".repeat(65));
    let (head, body) = core.send(&get(&long, &bearer));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    private(&head);
    assert_eq!(detail(&body), "Некоректні поля запиту");
    let start = "/api/admin/street-sweep/dtek-kyiv/all/start";
    let (head, body) = core.send(&with_body("POST", start, &bearer, ""));
    assert!(head.starts_with("HTTP/1.1 409 Conflict\r\n"), "{head}");
    private(&head);
    let refused = detail(&body);
    assert!(
        refused
            .as_str()
            .is_some_and(|d| d.contains("POWER_STREET_SWEEP_ENABLED=0")),
        "{refused}"
    );
    for (path, body) in [
        (start, r#"{"delay_seconds": "5"}"#),
        (start, r#"{"extra": 1}"#),
        (start, "{"),
        (start, r#"{"restart": "\ud800"}"#),
        (start, r#"{"restart": true} x"#),
        ("/api/admin/street-sweep/dtek-kyiv/everything/start", ""),
        (
            "/api/admin/street-sweep/dtek-kyiv/group-sweep",
            r#"{"enabled": "\udc00"}"#,
        ),
    ] {
        let method = if path.ends_with("group-sweep") {
            "PATCH"
        } else {
            "POST"
        };
        let (head, answer) = core.send(&with_body(method, path, &bearer, body));
        assert!(head.starts_with("HTTP/1.1 422 "), "{path} {body}: {head}");
        assert_eq!(detail(&answer), "Некоректні поля запиту", "{body}");
    }
    let update = "/api/admin/street-sweep/nope/all";
    let (head, body) = core.send(&with_body(
        "PATCH",
        update,
        &bearer,
        r#"{"use_proxy": null}"#,
    ));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(
        detail(&body),
        "Вкажіть паузу, період або дозвіл запитів через проксі"
    );

    // A pause and a stop of an idle job change nothing and answer the source.
    for action in ["pause", "stop"] {
        let path = format!("/api/admin/street-sweep/dtek-kyiv-oblast/missing/{action}");
        let (head, body) = core.send(&with_body("POST", &path, &bearer, ""));
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{action}: {head}");
        assert_eq!(json_of(&body)["jobs"]["missing"]["state"], "idle");
    }
    let (head, body) = core.send(&with_body(
        "POST",
        "/api/admin/street-sweep/dtek-kyiv/catalog",
        &bearer,
        "",
    ));
    assert!(head.starts_with("HTTP/1.1 409 Conflict\r\n"), "{head}");
    assert_eq!(
        detail(&body),
        "Довідник джерел ДТЕК оновлює регіональний збирач графіків"
    );

    // The Kyiv group sweep: its settings saved, read back and in the database.
    let group = "/api/admin/street-sweep/dtek-kyiv/group-sweep";
    let (head, body) = core.send(&with_body(
        "PATCH",
        group,
        &bearer,
        r#"{"enabled": false, "delay_seconds": 7}"#,
    ));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    private(&head);
    let settings = &json_of(&body)["group_sweep"]["settings"];
    assert_eq!(
        settings,
        &serde_json::json!({"enabled": false, "delay_seconds": 7.0})
    );
    let db = rusqlite::Connection::open(data.join("dtek.db")).expect("the database");
    let row: (i64, f64) = db
        .query_row(
            "SELECT enabled, delay_seconds FROM kyiv_group_sweep_settings WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("the saved row");
    assert_eq!(row, (0, 7.0));
    drop(db);
    let (head, body) = core.send(&with_body("PATCH", group, &bearer, "{}"));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(
        detail(&body),
        "Вкажіть перемикач обходу YASNO або затримку між запитами"
    );
    let other = "/api/admin/street-sweep/dtek-kyiv-oblast/group-sweep";
    let (head, body) = core.send(&with_body("PATCH", other, &bearer, r#"{"enabled": true}"#));
    assert!(head.starts_with("HTTP/1.1 409 Conflict\r\n"), "{head}");
    assert_eq!(
        detail(&body),
        "Додаткова перевірка YASNO доступна лише для Києва"
    );

    // The gate stays in front: no bearer, no answer of the route.
    let (head, _) = core.send(&get("/api/admin/street-sweep", &[]));
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
    let mut stderr = core.seen.join("\n");
    while let Ok(line) = core.lines.try_recv() {
        stderr.push('\n');
        stderr.push_str(&line);
    }
    assert!(!stderr.contains("net-guard: "), "{stderr}");
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// Slice R4: core mode answers the address subscription routes (app/address_api.py:110-294) from
/// its address service: the dependency's 404 before any parameter, main.py's 422 with each
/// error's type and location, the routes' own refusals, a saved subscription in every view, a
/// label and an archive written to the database, the full-queue-free 409 of an archived poll,
/// pydantic's `string_unicode` for a key with a lone surrogate, the not-ported answer of a value
/// that keeps one, and the gate in front. Nothing asks the provider.
#[test]
fn core_mode_answers_the_address_routes() {
    let root = temp_dir("r4");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("r4-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("POWER_ORIGINAL_ROOT", &web);
        command
    });
    let written = std::fs::read_to_string(data.join("admin_password")).expect("the password file");
    let bearer = format!("Authorization: Bearer {}", written.trim_end());
    let bearer = [bearer.as_str()];
    let detail = |body: &[u8]| json_of(body)["detail"].clone();
    let errors = |body: &[u8]| -> Vec<(String, serde_json::Value)> {
        let found = json_of(body)["detail"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        found
            .iter()
            .map(|e| {
                (
                    e["type"].as_str().unwrap_or("").to_string(),
                    e["loc"].clone(),
                )
            })
            .collect()
    };
    // Two subscriptions of Kyiv, as the address service stores them, without a snapshot.
    let db = rusqlite::Connection::open(data.join("dtek.db")).expect("the database");
    db.execute_batch(
        "INSERT INTO address_subscriptions(source_id,settlement,street,building,label,created_at,updated_at)
         VALUES('dtek-kyiv','','вул. Хрещатик','1','Офіс','2026-11-20T07:00:00+00:00','2026-11-20T07:00:00+00:00'),
               ('dtek-kyiv','','вул. Хрещатик','2','','2026-11-20T07:00:00+00:00','2026-11-20T07:00:00+00:00');",
    )
    .expect("two subscriptions");
    drop(db);

    // The dependency: the default source, the 404 with the source's repr before any parameter.
    let (head, body) = core.send(&get("/api/v1/subscriptions", &bearer));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(
        field(&head, "cache-control"),
        Some("private, no-store"),
        "{head}"
    );
    let listed = json_of(&body);
    assert_eq!(listed["source_id"], "dtek-kyiv");
    assert_eq!(listed["count"], 2);
    assert_eq!(
        listed["subscriptions"][0]["last_checked"],
        serde_json::Value::Null
    );
    for (target, shown) in [
        (
            "/api/v1/address/streets?source=nope&limit=x",
            "Джерело 'nope' не знайдено",
        ),
        (
            "/api/v1/subscriptions/0/history?source=nope%27s",
            "Джерело \"nope's\" не знайдено",
        ),
    ] {
        let (head, body) = core.send(&get(target, &bearer));
        assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"), "{head}");
        assert_eq!(detail(&body), shown);
    }
    // main.py's 422: every error's type and location, path before query.
    let (head, body) = core.send(&get(
        "/api/v1/subscriptions/x/history?source=dtek-kyiv&limit=0&offset=-1",
        &bearer,
    ));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(
        field(&head, "cache-control"),
        Some("private, no-store"),
        "{head}"
    );
    let expected = [
        (
            "int_parsing",
            serde_json::json!(["path", "subscription_id"]),
        ),
        ("greater_than_equal", serde_json::json!(["query", "limit"])),
        ("greater_than_equal", serde_json::json!(["query", "offset"])),
    ];
    let expected: Vec<(String, serde_json::Value)> = expected
        .into_iter()
        .map(|(t, l)| (t.to_string(), l))
        .collect();
    assert_eq!(errors(&body), expected);

    // The routes' own refusals: no catalogue yet (502), an unsupported source (its reason, 422).
    let (head, body) = core.send(&get(
        "/api/v1/address/settlements?source=dtek-kyiv",
        &bearer,
    ));
    assert!(head.starts_with("HTTP/1.1 502 Bad Gateway\r\n"), "{head}");
    assert_eq!(
        detail(&body),
        "Не вдалося отримати дані адреси: Довідник адрес ще не завантажено фоновим збирачем"
    );
    let (head, body) = core.send(&get(
        "/api/v1/address/settlements?source=oe-chernihiv",
        &bearer,
    ));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["supported"], false);
    let (head, body) = core.send(&get("/api/v1/subscriptions/1?source=oe-chernihiv", &bearer));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(
        detail(&body),
        "Адресні підписки для цього постачальника поки не підтримуються"
    );

    // A subscription without a snapshot in every view.
    let (head, body) = core.send(&get("/api/v1/subscriptions/1?source=dtek-kyiv", &bearer));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let shown = json_of(&body);
    assert_eq!(shown["subscription"]["label"], "Офіс");
    assert_eq!(shown["snapshot"], serde_json::Value::Null);
    assert_eq!(shown["data_status"]["status"], "pending");
    for view in ["state", "raw"] {
        let (head, body) = core.send(&get(&format!("/api/v1/subscriptions/1/{view}"), &bearer));
        assert!(
            head.starts_with("HTTP/1.1 404 Not Found\r\n"),
            "{view}: {head}"
        );
        assert_eq!(detail(&body), "Дані цієї адреси ще не збережено");
    }
    let (head, body) = core.send(&get("/api/v1/subscriptions/1/history?limit=1", &bearer));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["next_offset"], serde_json::Value::Null);
    let (head, body) = core.send(&get("/api/v1/subscriptions/99", &bearer));
    assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"), "{head}");
    assert_eq!(
        detail(&body),
        "Адресу або підписку цього джерела не знайдено"
    );

    // A label and an archive, written to the database; the archived poll's 409.
    let one = "/api/v1/subscriptions/1?source=dtek-kyiv";
    let (head, body) = core.send(&with_body("PATCH", one, &bearer, r#"{"label": "Дім 🙂"}"#));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["subscription"]["label"], "Дім 🙂");
    let (head, body) = core.send(&with_body("DELETE", "/api/v1/subscriptions/2", &bearer, ""));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["subscription"]["archived"], true);
    let db = rusqlite::Connection::open(data.join("dtek.db")).expect("the database");
    let rows: Vec<(String, i64, i64)> = db
        .prepare("SELECT label, enabled, archived FROM address_subscriptions ORDER BY id")
        .and_then(|mut s| {
            s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })
        .expect("the rows");
    assert_eq!(rows, [("Дім 🙂".to_string(), 1, 0), (String::new(), 0, 1)]);
    drop(db);
    let (head, body) = core.send(&with_body(
        "POST",
        "/api/v1/subscriptions/2/poll?background=1",
        &bearer,
        "",
    ));
    assert!(head.starts_with("HTTP/1.1 409 Conflict\r\n"), "{head}");
    assert_eq!(detail(&body), "Підписку архівовано");
    let (_, body) = core.send(&get("/api/v1/subscriptions?archived=on", &bearer));
    assert_eq!(json_of(&body)["count"], 2);

    // Bodies: json_invalid before the dependency, the models' errors, lone surrogates.
    let create = "/api/v1/subscriptions?source=nope";
    let (head, body) = core.send(&with_body("POST", create, &bearer, "{"));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(errors(&body)[0].0, "json_invalid");
    let (head, body) = core.send(&with_body("POST", create, &bearer, "{}"));
    assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"), "{head}");
    assert_eq!(detail(&body), "Джерело 'nope' не знайдено");
    for (method, target, sent, kinds) in [
        ("PATCH", one, "{}", vec!["value_error"]),
        (
            "PATCH",
            one,
            r#"{"enabled": 0, "x": 1}"#,
            vec!["bool_type", "extra_forbidden"],
        ),
        (
            "PATCH",
            one,
            r#"{"\ud800": 1, "enabled": 0}"#,
            vec!["string_unicode"],
        ),
        (
            "POST",
            "/api/v1/subscriptions",
            r#"{"street": "\ud800"}"#,
            vec!["missing"],
        ),
    ] {
        let (head, answer) = core.send(&with_body(method, target, &bearer, sent));
        assert!(head.starts_with("HTTP/1.1 422 "), "{sent}: {head}");
        let found: Vec<String> = errors(&answer).into_iter().map(|(t, _)| t).collect();
        assert_eq!(found, kinds, "{sent}");
    }
    // A body that validates while it keeps a lone surrogate: the original's refusals before its
    // endpoint uses the text, and sqlite3's UnicodeEncodeError where it binds the text.
    let encode = |what: &str| format!("'utf-8' codec can't encode {what}: surrogates not allowed");
    for (method, target, sent, status, shown) in [
        (
            "PATCH",
            one,
            r#"{"label": "\ud800", "enabled": true}"#,
            "422 ",
            encode(r"character '\ud800' in position 0"),
        ),
        (
            "PATCH",
            "/api/v1/subscriptions/99",
            r#"{"label": "\ud800"}"#,
            "404 Not Found",
            "Адресу або підписку цього джерела не знайдено".to_string(),
        ),
        (
            "PATCH",
            "/api/v1/subscriptions/1?source=oe-chernihiv",
            r#"{"label": "\ud800"}"#,
            "422 ",
            "Адресні підписки для цього постачальника поки не підтримуються".to_string(),
        ),
        (
            "POST",
            "/api/v1/subscriptions?source=dtek-odesa",
            r#"{"street": "\ud800", "building": "1"}"#,
            "409 Conflict",
            "Опитування джерела вимкнено в конфігурації".to_string(),
        ),
        (
            "POST",
            "/api/v1/subscriptions",
            r#"{"street": "a\udc00\ud800", "building": "1"}"#,
            "422 ",
            encode("characters in position 1-2"),
        ),
        (
            "POST",
            "/api/v1/subscriptions",
            r#"{"street": "x", "building": "1", "label": "\udfff"}"#,
            "502 Bad Gateway",
            "Не вдалося отримати дані адреси: Довідник адрес ще не завантажено фоновим збирачем"
                .to_string(),
        ),
    ] {
        let (head, body) = core.send(&with_body(method, target, &bearer, sent));
        assert!(
            head.starts_with(&format!("HTTP/1.1 {status}")),
            "{sent}: {head}"
        );
        assert_eq!(detail(&body), shown.as_str(), "{sent}");
    }
    let (_, body) = core.send(&get(one, &bearer));
    assert_eq!(json_of(&body)["subscription"]["label"], "Дім 🙂");
    assert_eq!(json_of(&body)["subscription"]["enabled"], true);

    // The gate stays in front: no bearer, no answer of the route.
    let (head, _) = core.send(&get("/api/v1/subscriptions", &[]));
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
    let mut stderr = core.seen.join("\n");
    while let Ok(line) = core.lines.try_recv() {
        stderr.push('\n');
        stderr.push_str(&line);
    }
    assert!(!stderr.contains("net-guard: "), "{stderr}");
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// The harness's fake bot token (rust/harness/hermetic.py): it signs nothing real.
const BOT_TOKEN: &str = "7000000001:test-initdata-only";
/// Telegram `initData` for user 100000009 at `TEST_NOW`, signed with [`BOT_TOKEN`]
/// (rust/client-api-rs/make_inputs.py `init`).
const INIT_DATA: &str = "auth_date=1795161600&query_id=AAHq&user=%7B%22id%22%3A100000009%2C%22first_name%22%3A%22%D0%9D%D0%BE%D0%B2%D0%B0%22%2C%22language_code%22%3A%22uk%22%7D&hash=8f12f48e05a9640121f406fcc3187d4e2ae954d80a84699bf0bc759e7f79b2d7";
/// The same user 301 s before `TEST_NOW`: expired.
const OLD_INIT_DATA: &str = "auth_date=1795161299&user=%7B%22id%22%3A100000009%7D&hash=98c081e4f84f57145d33bfbe241921379a92d421c8af657c3058fc4808269221";

/// Slice R5: core mode answers the Telegram client routes, the admin users routes and the client
/// MQTT routes (app/client_api.py, app/mqtt_api.py) from its state: the Telegram login with its
/// session, the last use written by `authenticate_client`, the personal API token, the
/// dependencies' order (the body first, then `identity`, then `source_id`, then the parameters),
/// `PrivateRoute`'s headers and constant 422, lone surrogates kept in a body, the MQTT routes
/// without a broker, the admin's view and block of an account, and the identity limiter's 429.
#[test]
fn core_mode_answers_the_client_routes() {
    let root = temp_dir("r5");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("r5-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command
            .env("POWER_ORIGINAL_ROOT", &web)
            .env("TELEGRAM_BOT_TOKEN", BOT_TOKEN);
        command
    });
    let written = std::fs::read_to_string(data.join("admin_password")).expect("the password file");
    let admin = format!("Authorization: Bearer {}", written.trim_end());
    let admin = [admin.as_str()];
    let detail = |body: &[u8]| json_of(body)["detail"].clone();
    let private = |head: &str| {
        assert_eq!(
            field(head, "cache-control"),
            Some("private, no-store"),
            "{head}"
        );
        assert_eq!(field(head, "pragma"), Some("no-cache"), "{head}");
    };
    let from = |n: u8| format!("X-Forwarded-For: 192.0.2.{n}");

    // The login: an expired initData, then a new account with its session.
    let login = |init: &str, n: u8| {
        let sent = format!(r#"{{"init_data": "{init}"}}"#);
        core.send(&with_body(
            "POST",
            "/api/client/auth/telegram",
            &[&from(n)],
            &sent,
        ))
    };
    let (head, body) = login(OLD_INIT_DATA, 1);
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
    private(&head);
    assert_eq!(
        detail(&body),
        "Авторизація Telegram застаріла. Відкрийте застосунок знову"
    );
    let (head, body) = login(INIT_DATA, 1);
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    private(&head);
    let logged = json_of(&body);
    assert_eq!(logged["expires_in"], 3600);
    assert_eq!(logged["user"]["telegram_id"], 100000009);
    assert_eq!(logged["user"]["first_name"], "Нова");
    assert_eq!(logged["user"]["last_api_at"], serde_json::Value::Null);
    let session = logged["session_token"]
        .as_str()
        .expect("a session")
        .to_string();
    assert!(
        session.starts_with("dtek_session_") && session.len() == 56,
        "{session}"
    );
    let bearer = format!("Authorization: Bearer {session}");

    // `identity`: the last use is written, the 401 names the scheme.
    let (head, body) = core.send(&get("/api/client/me", &[&bearer, &from(2)]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    private(&head);
    assert_eq!(json_of(&body)["last_api_at"], "2026-11-20T08:00:00+00:00");
    let (head, body) = core.send(&get("/api/client/me", &[&from(3)]));
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
    private(&head);
    assert_eq!(field(&head, "www-authenticate"), Some("Bearer"), "{head}");
    assert_eq!(
        detail(&body),
        "Потрібен персональний токен або сесія Telegram"
    );
    // The personal token: issued with the session only.
    let (head, body) = core.send(&with_body("POST", "/api/client/token", &[&bearer], ""));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let token = json_of(&body)["token"]
        .as_str()
        .expect("a token")
        .to_string();
    assert!(token.starts_with("dtek_api_"), "{token}");
    let personal = format!("Authorization: Bearer {token}");
    let (head, body) = core.send(&with_body("POST", "/api/client/token", &[&personal], ""));
    assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{head}");
    assert_eq!(
        detail(&body),
        "Керування токеном доступне після входу через Telegram"
    );

    // FastAPI's order: the body before `identity`, `identity` before the parameters, then
    // `source_id` before the endpoint's own parameters.
    let bad_json = with_body(
        "POST",
        "/api/client/subscriptions",
        &[&from(4)],
        r#"{"source": "#,
    );
    let (head, body) = core.send(&bad_json);
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    private(&head);
    assert_eq!(detail(&body), "Некоректні поля запиту");
    let (head, _) = core.send(&get("/api/client/notifications?limit=0", &[&from(4)]));
    assert!(head.starts_with("HTTP/1.1 401 "), "{head}");
    let (head, _) = core.send(&get("/api/client/notifications?limit=0", &[&bearer]));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    for (target, status, shown) in [
        (
            "/api/client/address/streets?source=nope&limit=0",
            "404 ",
            "Запис не знайдено",
        ),
        (
            "/api/client/address/settlements?source=oe-chernihiv",
            "422 ",
            "Адресні підписки цього постачальника не підтримуються",
        ),
        (
            "/api/client/address/settlements",
            "422 ",
            "Некоректні поля запиту",
        ),
        (
            "/api/client/address/settlements?source=dtek-kyiv",
            "502 ",
            "Постачальник тимчасово не повертає графік цієї адреси",
        ),
    ] {
        let (head, body) = core.send(&get(target, &[&bearer]));
        assert!(
            head.starts_with(&format!("HTTP/1.1 {status}")),
            "{target}: {head}"
        );
        private(&head);
        assert_eq!(detail(&body), shown, "{target}");
    }
    let (head, body) = core.send(&get("/api/client/sources", &[&personal]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["sources"][0]["supported"], true);

    // A lone surrogate the value keeps is the constant 422 on every body route (each `str`
    // field has a length constraint: pydantic's `string_unicode`); one `json.loads` drops (a key
    // repeated later) is gone.
    for (method, target, sent, status, shown) in [
        (
            "POST",
            "/api/client/subscriptions",
            r#"{"source": "dtek-kyiv", "street": "x\ud800", "building": "1"}"#,
            "422 ",
            "Некоректні поля запиту",
        ),
        (
            "PATCH",
            "/api/client/subscriptions/9",
            r#"{"label": "\ud800"}"#,
            "422 ",
            "Некоректні поля запиту",
        ),
        (
            "POST",
            "/api/client/auth/telegram",
            r#"{"init_data": "\ud800"}"#,
            "422 ",
            "Некоректні поля запиту",
        ),
        (
            "PATCH",
            "/api/admin/users/1",
            r#"{"\ud800": true}"#,
            "422 ",
            "Некоректні поля запиту",
        ),
        (
            "POST",
            "/api/client/subscriptions",
            r#"{"source": "\ud800", "source": "nope", "street": "x", "building": "1"}"#,
            "404 ",
            "Запис не знайдено",
        ),
        (
            "PATCH",
            "/api/client/subscriptions/9",
            r#"{"label": "\ud800", "label": "x"}"#,
            "404 ",
            "Запис не знайдено",
        ),
    ] {
        let mut fields = vec![bearer.clone(), from(5)];
        if target.starts_with("/api/admin/") {
            fields = vec![admin[0].to_string()];
        }
        let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
        let (head, body) = core.send(&with_body(method, target, &fields, sent));
        assert!(
            head.starts_with(&format!("HTTP/1.1 {status}")),
            "{sent}: {head}"
        );
        private(&head);
        assert_eq!(detail(&body), shown, "{sent}");
    }

    // The body is refused by validation, after `identity`: anonymous, it is the 401.
    let sent = r#"{"source": "dtek-kyiv", "street": "x", "building": "1", "label": "\ud800"}"#;
    let (head, _) = core.send(&with_body(
        "POST",
        "/api/client/subscriptions",
        &[&from(8)],
        sent,
    ));
    assert!(head.starts_with("HTTP/1.1 401 "), "{head}");
    let sent = r#"{"label": "\ud800"}"#;
    let (head, _) = core.send(&with_body(
        "PATCH",
        "/api/client/subscriptions/1",
        &[&from(8)],
        sent,
    ));
    assert!(head.starts_with("HTTP/1.1 401 "), "{head}");

    // MQTT without a broker.
    let (head, body) = core.send(&get("/api/client/mqtt", &[&personal]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let info = json_of(&body);
    assert_eq!(info["enabled"], false);
    assert_eq!(info["enrolled"], false);
    for (method, shown) in [
        ("POST", "MQTT is not configured"),
        ("DELETE", "MQTT broker is unavailable"),
    ] {
        let sent = with_body(method, "/api/client/mqtt/credentials", &[&bearer], "");
        let (head, body) = core.send(&sent);
        assert!(head.starts_with("HTTP/1.1 503 "), "{head}");
        private(&head);
        assert_eq!(field(&head, "retry-after"), Some("10"), "{head}");
        assert_eq!(detail(&body), shown);
    }

    // The admin's view of the account, then its block: its credentials stop at once.
    let (head, body) = core.send(&get("/api/admin/users?q=100000009", &admin));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let users = json_of(&body);
    assert_eq!(users["total"], 1);
    assert_eq!(users["users"][0]["has_api_token"], true);
    let (head, _) = core.send(&get("/api/admin/users?direction=ASC", &admin));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    // `offset` 0 to MAX_SQL_INT (ADR-021 fix of app/client_api.py; past it was main.py's 500).
    let (head, body) = core.send(&get("/api/admin/users?offset=9223372036854775807", &admin));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["users"], serde_json::json!([]));
    let (head, body) = core.send(&get("/api/admin/users?offset=9223372036854775808", &admin));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(detail(&body), "Некоректні поля запиту");
    let (head, body) = core.send(&with_body(
        "PATCH",
        "/api/admin/users/1",
        &admin,
        r#"{"enabled": false}"#,
    ));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["enabled"], false);
    let (head, _) = core.send(&get("/api/client/me", &[&personal, &from(6)]));
    assert!(head.starts_with("HTTP/1.1 401 "), "{head}");
    let (head, _) = core.send(&get("/api/admin/users", &[]));
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");

    // The `user` JSON decodes as in the worker thread FastAPI runs the `def` login in: 2994
    // containers, not module code's 2998 (telegram-auth-rs tests/fixtures/depth.json; R5 review).
    let deep = |pre: &str, n: usize, post: &str, hash: &str| {
        let user = format!("{pre}{}{}{post}", "[".repeat(n), "]".repeat(n));
        format!("auth_date=1795161600&user={user}&hash={hash}").replace('"', "\\\"")
    };
    let user_x = r#"{"id":100000007,"x":"#;
    for (init, status, said) in [
        (
            deep(
                "",
                2995,
                "",
                "3ddaa42f90c3f94b0742a35e05148a0858436baa26cf394e9d06e797025e8663",
            ),
            "401 Unauthorized",
            "Некоректний користувач Telegram",
        ),
        (
            deep(
                user_x,
                2994,
                "}",
                "d387a30f9cca336587d108916aed77c003286499a23c70017a1ce288a75d1167",
            ),
            "401 Unauthorized",
            "Некоректний користувач Telegram",
        ),
        (
            deep(
                user_x,
                2993,
                "}",
                "957044761c20a683ba3d20fec34a88641b62742d9bae1de3c6033a5af0ed180f",
            ),
            "200 OK",
            "",
        ),
    ] {
        let (head, body) = login(&init, 9);
        assert!(
            head.starts_with(&format!("HTTP/1.1 {status}\r\n")),
            "{head}"
        );
        if !said.is_empty() {
            assert_eq!(detail(&body), said);
        }
    }

    // The identity limiter: 30 refusals a minute per client, then its 429.
    for _ in 0..30 {
        let (head, _) = core.send(&get("/api/client/me", &[&from(7)]));
        assert!(head.starts_with("HTTP/1.1 401 "), "{head}");
    }
    let (head, body) = core.send(&get("/api/client/me", &[&from(7)]));
    assert!(head.starts_with("HTTP/1.1 429 "), "{head}");
    private(&head);
    assert_eq!(field(&head, "retry-after"), Some("60"), "{head}");
    assert_eq!(detail(&body), "Забагато запитів. Спробуйте трохи пізніше");

    let mut stderr = core.seen.join("\n");
    while let Ok(line) = core.lines.try_recv() {
        stderr.push('\n');
        stderr.push_str(&line);
    }
    assert!(!stderr.contains("net-guard: "), "{stderr}");
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// Slice R6: core mode answers the service integration routes, the grouped v2 routes and the admin
/// integration routes: an integration made and its token issued by the admin, `identity`'s 401
/// (before an invalid parameter), 403 and the scopes, `PrivateRoute`'s constant 422 and
/// `integration_errors`' 422, the catalogue's 503 with `Retry-After`, the status, watches
/// registered, listed and deleted, a states batch whose id keeps a lone surrogate, the v2
/// cursor's refusals and its `RecursionError` past the worker thread's budget, a rotation and a
/// revocation, and no outbound attempt.
#[test]
fn core_mode_answers_the_integration_routes() {
    let root = temp_dir("r6");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("r6-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("POWER_ORIGINAL_ROOT", &web);
        command
    });
    let written = std::fs::read_to_string(data.join("admin_password")).expect("the password file");
    let admin = format!("Authorization: Bearer {}", written.trim_end());
    let detail = |body: &[u8]| json_of(body)["detail"].clone();
    let private = |head: &str| {
        assert_eq!(
            field(head, "cache-control"),
            Some("private, no-store"),
            "{head}"
        );
        assert_eq!(field(head, "pragma"), Some("no-cache"), "{head}");
    };
    let v1 = "/api/integrations/v1";
    let create = |body: &str| {
        core.send(&with_body(
            "POST",
            "/api/admin/integrations",
            &[&admin],
            body,
        ))
    };

    // The admin makes two integrations; without allowed_sources every source the API serves.
    let (head, made) = create(
        r#"{"name": "Карта", "scopes": ["catalog:read", "states:read", "watches:write", "changes:read"], "max_watches": 2}"#,
    );
    assert!(head.starts_with("HTTP/1.1 201 Created\r\n"), "{head}");
    private(&head);
    let made = json_of(&made);
    let token = made["token"].as_str().expect("a token").to_string();
    assert!(
        token.starts_with("dtek_service_") && token.len() == 56,
        "{token}"
    );
    let client = made["client"]["id"].as_str().expect("an id").to_string();
    let sources = made["client"]["allowed_sources"].as_array().cloned();
    assert!(sources.is_some_and(|s| s.iter().any(|x| x == "dtek-kyiv")));
    let bearer = format!("Authorization: Bearer {token}");
    let (head, other) = create(
        r#"{"name": "Довідник", "scopes": ["catalog:read"], "allowed_sources": ["dtek-kyiv"]}"#,
    );
    assert!(head.starts_with("HTTP/1.1 201 Created\r\n"), "{head}");
    let other = json_of(&other)["token"].as_str().unwrap_or("").to_string();
    let other = format!("Authorization: Bearer {other}");
    let (head, refused) =
        create(r#"{"name": "x", "scopes": ["catalog:read"], "allowed_sources": ["nope"]}"#);
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(detail(&refused), "Джерело не доступне для інтеграцій");
    let (head, listed) = core.send(&get("/api/admin/integrations?limit=1", &[&admin]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&listed)["total"], 2);
    // `offset` 0 to MAX_SQL_INT (ADR-021 fix of app/service_auth.py; past it was main.py's 500).
    let last = "/api/admin/integrations?offset=9223372036854775807";
    let (head, listed) = core.send(&get(last, &[&admin]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&listed)["integrations"], serde_json::json!([]));
    let past = "/api/admin/integrations?offset=9223372036854775808";
    let (head, refused) = core.send(&get(past, &[&admin]));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    private(&head);
    assert_eq!(detail(&refused), "Некоректні поля запиту");

    // `identity`: the sources, the 401 before an invalid parameter, the 403 of a missing scope.
    let (head, body) = core.send(&get(&format!("{v1}/sources"), &[&bearer]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    private(&head);
    let listed = json_of(&body)["sources"].as_array().cloned();
    assert!(listed.is_some_and(|s| !s.is_empty()));
    let invalid = format!("{v1}/catalog/settlements?source_id=dtek-kyiv&limit=0");
    let (head, body) = core.send(&get(&invalid, &[]));
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
    private(&head);
    assert_eq!(field(&head, "www-authenticate"), Some("Bearer"), "{head}");
    assert_eq!(detail(&body), "Потрібен службовий токен інтеграції");
    let (head, body) = core.send(&get(&invalid, &[&bearer]));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    private(&head);
    assert_eq!(detail(&body), "Некоректні поля запиту");
    let (head, body) = core.send(&get(&format!("{v1}/status"), &[&other]));
    assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{head}");
    assert_eq!(detail(&body), "Інтеграція не має потрібного дозволу");
    // No catalogue yet: the 503 with Retry-After.
    let pending = format!("{v1}/catalog/settlements?source_id=dtek-kyiv");
    let (head, body) = core.send(&get(&pending, &[&bearer]));
    assert!(
        head.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
        "{head}"
    );
    assert_eq!(field(&head, "retry-after"), Some("60"), "{head}");
    assert_eq!(detail(&body)["code"], "catalog_pending");
    let (head, body) = core.send(&get(&format!("{v1}/status"), &[&bearer]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let status = json_of(&body);
    assert_eq!(status["backfill_pending"], false);
    assert_eq!(status["state_feed"]["max_limit"], 500);

    // States: an unknown id, a body json.loads cannot read, an id that keeps a lone surrogate.
    let states = format!("{v1}/states/batch");
    let batch = |body: &str| core.send(&with_body("POST", &states, &[&bearer], body));
    let (head, body) = batch(r#"{"address_ids": ["x"]}"#);
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["states"], serde_json::json!([]));
    let (head, body) = batch(r#"{"address_ids": ["#);
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(detail(&body), "Некоректні поля запиту");
    let (head, body) = batch(r#"{"address_ids": ["a\ud800"]}"#);
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(detail(&body), "Некоректні параметри інтеграції");

    // Watches: registered (202), listed, deleted once.
    let watch = r#"{"watches": [{"source_id": "dtek-kyiv", "street": "вул. Хрещатик"}]}"#;
    let target = format!("{v1}/watches");
    let (head, body) = core.send(&with_body("POST", &target, &[&bearer], watch));
    assert!(head.starts_with("HTTP/1.1 202 Accepted\r\n"), "{head}");
    let id = json_of(&body)["watches"][0]["id"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let (head, body) = core.send(&get(&target, &[&bearer]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["limit"], 2);
    for expected in ["200 OK", "404 Not Found"] {
        let target = format!("{v1}/watches/{id}");
        let (head, _) = core.send(&with_body("DELETE", &target, &[&bearer], ""));
        assert!(
            head.starts_with(&format!("HTTP/1.1 {expected}\r\n")),
            "{head}"
        );
    }

    // Grouped v2: a partial cursor, a reset, a malformed address cursor, and one nested past the
    // worker thread's budget (the RecursionError main.py answers with its 500).
    let v2 = "/api/integrations/v2";
    let partial = format!("{v2}/changes?source_id=dtek-kyiv&group_after=0");
    let (head, body) = core.send(&get(&partial, &[&bearer]));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(detail(&body), "Потрібні всі три поля курсора");
    let (head, body) = core.send(&get(
        &format!("{v2}/changes?source_id=dtek-kyiv"),
        &[&bearer],
    ));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["reset"], true);
    let malformed = format!("{v2}/addresses?source_id=dtek-kyiv&after=@@");
    let (head, body) = core.send(&get(&malformed, &[&bearer]));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(detail(&body), "Некоректні параметри інтеграції");
    let deep = |n: usize| {
        let text = format!("{}{}", "[".repeat(n), "]".repeat(n));
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in text.as_bytes().chunks(3) {
            let bits = chunk.iter().fold(0u32, |n, b| (n << 8) | u32::from(*b));
            let bits = bits << (8 * (3 - chunk.len()));
            for i in 0..=chunk.len() {
                out.push(char::from(alphabet[((bits >> (18 - 6 * i)) & 63) as usize]));
            }
        }
        out
    };
    for (n, expected) in [(2994, "422 "), (2995, "500 ")] {
        let target = format!("{v2}/addresses?source_id=dtek-kyiv&after={}", deep(n));
        let (head, _) = core.send(&get(&target, &[&bearer]));
        assert!(
            head.starts_with(&format!("HTTP/1.1 {expected}")),
            "{n}: {head}"
        );
    }

    // A rotation ends the old token; a revocation the new one.
    let target = format!("/api/admin/integrations/{client}/token");
    let (head, body) = core.send(&with_body("POST", &target, &[&admin], ""));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let rotated = json_of(&body)["token"].as_str().unwrap_or("").to_string();
    let rotated = format!("Authorization: Bearer {rotated}");
    let sources = format!("{v1}/sources");
    for (who, expected) in [(&bearer, "401 "), (&rotated, "200 ")] {
        let (head, _) = core.send(&get(&sources, &[who]));
        assert!(head.starts_with(&format!("HTTP/1.1 {expected}")), "{head}");
    }
    let (head, _) = core.send(&with_body("DELETE", &target, &[&admin], ""));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let (head, _) = core.send(&get(&sources, &[&rotated]));
    assert!(head.starts_with("HTTP/1.1 401 "), "{head}");

    let mut stderr = core.seen.join("\n");
    while let Ok(line) = core.lines.try_recv() {
        stderr.push('\n');
        stderr.push_str(&line);
    }
    assert!(!stderr.contains("net-guard: "), "{stderr}");
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// Slice R7: core mode answers the Telegram bot and bootstrap routes: `identity`'s 401 before an
/// invalid parameter and its 403, the bot's metadata, an account made and changed by the bot, a
/// link that waits for the catalogue (202), the catalogue's and the schedule's pending answers
/// (202, 503 with `Retry-After`), the long poll's reset, its `incomplete_checkpoint`, its wait at
/// the head and its interests, the bootstrap route class's authentication before the body (the
/// 401 and 403 with `PRIVATE_HEADERS`, the body never parsed), its pending status, a body whose
/// external id keeps a lone surrogate (the import route's 422 since the ADR-021 fix of
/// app/subscription_bootstrap.py, nothing written), and no outbound attempt.
#[test]
fn core_mode_answers_the_bot_routes() {
    let root = temp_dir("r7");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("r7-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("POWER_ORIGINAL_ROOT", &web);
        command.env("TELEGRAM_BOT_TOKEN", "4012345:AAE-test-token");
        command.env("TELEGRAM_BOT_USERNAME", "dtek_test_bot");
        command
    });
    let written = std::fs::read_to_string(data.join("admin_password")).expect("the password file");
    let admin = format!("Authorization: Bearer {}", written.trim_end());
    let detail = |body: &[u8]| json_of(body)["detail"].clone();
    let private = |head: &str| {
        assert_eq!(
            field(head, "cache-control"),
            Some("private, no-store"),
            "{head}"
        );
        assert_eq!(field(head, "pragma"), Some("no-cache"), "{head}");
    };
    let create = |body: &str| {
        core.send(&with_body(
            "POST",
            "/api/admin/integrations",
            &[&admin],
            body,
        ))
    };
    let (head, made) = create(
        r#"{"name": "Telegram-бот", "scopes": ["catalog:read", "states:read", "users:read", "users:write", "users:subscriptions-bootstrap"], "allowed_sources": ["dtek-kyiv"]}"#,
    );
    assert!(head.starts_with("HTTP/1.1 201 Created\r\n"), "{head}");
    let token = json_of(&made)["token"].as_str().unwrap_or("").to_string();
    let bot = format!("Authorization: Bearer {token}");
    let (head, other) = create(r#"{"name": "Каталог", "scopes": ["catalog:read"]}"#);
    assert!(head.starts_with("HTTP/1.1 201 Created\r\n"), "{head}");
    let other = json_of(&other)["token"].as_str().unwrap_or("").to_string();
    let other = format!("Authorization: Bearer {other}");
    let tg = "/api/integrations/v1/telegram";

    // `identity` before the path parameter; the scopes; the metadata.
    let (head, body) = core.send(&get(&format!("{tg}/users/0"), &[]));
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
    private(&head);
    assert_eq!(detail(&body), "Потрібен службовий токен інтеграції");
    let (head, _) = core.send(&get(&format!("{tg}/users/0"), &[&bot]));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    let (head, _) = core.send(&get(&format!("{tg}/bot"), &[&other]));
    assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{head}");
    let (head, body) = core.send(&get(&format!("{tg}/bot"), &[&bot]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    private(&head);
    assert_eq!(json_of(&body)["bot_id"], 4012345);
    assert_eq!(json_of(&body)["username"], "dtek_test_bot");

    // An account made by the bot, then changed.
    let user = format!("{tg}/users/100000009");
    let (head, body) = core.send(&get(&user, &[&bot]));
    assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"), "{head}");
    assert_eq!(detail(&body)["code"], "not_found");
    let (head, body) = core.send(&with_body(
        "PUT",
        &user,
        &[&bot],
        r#"{"first_name": "Бот"}"#,
    ));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["user"]["first_name"], "Бот");
    let (head, body) = core.send(&with_body("PUT", &user, &[&bot], r#"{"username": "u"}"#));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["user"]["first_name"], "Бот");
    assert_eq!(json_of(&body)["user"]["username"], "u");
    let (head, body) = core.send(&with_body(
        "PUT",
        &user,
        &[&bot],
        r#"{"username": "a\u0007"}"#,
    ));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(detail(&body), "Некоректні поля запиту");

    // No catalogue yet: the create and the picker wait for it, the schedule for its snapshot.
    let link = r#"{"source_id": "dtek-kyiv", "street": "вул. Хрещатик", "building": "1"}"#;
    let (head, body) = core.send(&with_body(
        "POST",
        &format!("{user}/subscriptions"),
        &[&bot],
        link,
    ));
    assert!(head.starts_with("HTTP/1.1 202 Accepted\r\n"), "{head}");
    private(&head);
    assert_eq!(json_of(&body)["code"], "collection_pending");
    let (head, body) = core.send(&get(&format!("{user}/subscriptions"), &[&bot]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["total"], 0);
    let picker = "/api/integrations/v1/catalog/buildings?source_id=dtek-kyiv&street=x";
    let (head, _) = core.send(&get(picker, &[&bot]));
    assert!(head.starts_with("HTTP/1.1 202 Accepted\r\n"), "{head}");
    let schedule = "/api/integrations/v1/sources/dtek-kyiv/schedule";
    let (head, body) = core.send(&get(schedule, &[&bot]));
    assert!(
        head.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
        "{head}"
    );
    assert_eq!(field(&head, "retry-after"), Some("60"), "{head}");
    assert_eq!(detail(&body)["code"], "schedule_pending");

    // The long poll: a reset, half a checkpoint, a one-second wait at the head.
    let (head, body) = core.send(&get(&format!("{tg}/changes?wait_seconds=0"), &[&bot]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let page = json_of(&body);
    assert_eq!(page["reset"], true);
    let (head, body) = core.send(&get(&format!("{tg}/changes?regional_after=0"), &[&bot]));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(detail(&body)["code"], "incomplete_checkpoint");
    let at = format!(
        "{tg}/changes?regional_after={}&address_after={}&epoch={}&wait_seconds=1",
        page["regional_cursor"], page["address_cursor"], page["epoch"]
    );
    let started = Instant::now();
    let (head, body) = core.send(&get(&at, &[&bot]));
    let took = started.elapsed();
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["reset"], false);
    assert!(
        took >= Duration::from_millis(900) && took < Duration::from_secs(5),
        "{took:?}"
    );

    // The bootstrap: authentication before the body, the pending status, a kept lone surrogate.
    let boot = format!("{tg}/bootstrap");
    let (head, body) = core.send(&with_body("POST", &boot, &[], "not json"));
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
    private(&head);
    assert_eq!(field(&head, "www-authenticate"), Some("Bearer"), "{head}");
    assert_eq!(detail(&body), "Потрібен службовий токен інтеграції");
    let (head, _) = core.send(&with_body("POST", &boot, &[&other], "not json"));
    assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{head}");
    private(&head);
    let (head, body) = core.send(&get(&boot, &[&bot]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["completed"], false);
    let kept = r#"{"bootstrap_id": "0f8fad5b-d9cb-469f-a165-70867728950e", "bot_id": 1, "owners": [{"telegram_id": 100000010, "addresses": [{"source_id": "dtek-kyiv", "street": "s", "building": "1", "external_ids": ["e\ud800"]}]}]}"#;
    // ADR-021 fix: the import route's 422 (it was main.py's 500 with the UnicodeEncodeError line).
    let (head, body) = core.send(&with_body("POST", &boot, &[&bot], kept));
    assert!(
        head.starts_with("HTTP/1.1 422 Unprocessable Content\r\n"),
        "{head}"
    );
    private(&head);
    assert_eq!(detail(&body), "Некоректні параметри інтеграції");
    let (head, body) = core.send(&get(&boot, &[&bot]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["completed"], false);

    let mut stderr = core.seen.join("\n");
    while let Ok(line) = core.lines.try_recv() {
        stderr.push('\n');
        stderr.push_str(&line);
    }
    assert!(!stderr.contains("UnicodeEncodeError"), "{stderr}");
    assert!(!stderr.contains("net-guard: "), "{stderr}");
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// Slice R7 review: a write whose client closes its connection (or its sending side) right after
/// the whole request is sent is still done, as under uvicorn, which does not cancel the endpoint
/// when its client goes (a `def` endpoint runs on in its worker thread). hyper ends such a
/// connection on the end-of-file and drops the request's future with it; before the fix the
/// accounts below were never written.
#[test]
fn a_write_whose_client_left_right_after_sending_it_is_done() {
    let root = temp_dir("r7-gone");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("r7-gone-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("POWER_ORIGINAL_ROOT", &web);
        command
    });
    let written = std::fs::read_to_string(data.join("admin_password")).expect("the password file");
    let admin = format!("Authorization: Bearer {}", written.trim_end());
    let (head, made) = core.send(&with_body(
        "POST",
        "/api/admin/integrations",
        &[&admin],
        r#"{"name": "Бот", "scopes": ["users:read", "users:write"], "allowed_sources": ["dtek-kyiv"]}"#,
    ));
    assert!(head.starts_with("HTTP/1.1 201 Created\r\n"), "{head}");
    let token = json_of(&made)["token"].as_str().unwrap_or("").to_string();
    let bot = format!("Authorization: Bearer {token}");
    let users = "/api/integrations/v1/telegram/users";
    for (id, how) in [
        (100000021, std::net::Shutdown::Write),
        (100000022, std::net::Shutdown::Both),
    ] {
        let user = format!("{users}/{id}");
        let mut stream = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, core.port)))
            .expect("connect");
        stream
            .write_all(&with_body(
                "PUT",
                &user,
                &[&bot],
                r#"{"first_name": "Gone"}"#,
            ))
            .expect("the request");
        stream.shutdown(how).expect("the end of the request");
        drop(stream);
        let deadline = Instant::now() + STEP;
        loop {
            let (head, body) = core.send(&get(&user, &[&bot]));
            if head.starts_with("HTTP/1.1 200 OK\r\n") {
                assert_eq!(json_of(&body)["user"]["first_name"], "Gone");
                break;
            }
            assert!(
                head.starts_with("HTTP/1.1 404 Not Found\r\n"),
                "{how:?}: {head}"
            );
            assert!(
                Instant::now() < deadline,
                "{how:?}: the account of a client that left was never written"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let mut stderr = core.seen.join("\n");
    while let Ok(line) = core.lines.try_recv() {
        stderr.push('\n');
        stderr.push_str(&line);
    }
    assert!(!stderr.contains("net-guard: "), "{stderr}");
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// Slice R8: core mode answers the MCP admin routes (app/mcp_auth.py) and `McpGateway._handle` on
/// the MCP host (app/mcp_server.py) from its state: the switch and accounts the administrator
/// sets, the transport's refusals before and after the body (the 64 KiB cap with the rest read
/// after the 413, `100 Continue`), JSON-RPC errors and notifications, the tools of a full account,
/// an id that keeps a lone surrogate (`JSONResponse`'s `UnicodeEncodeError`, main.py's 500) and
/// tool arguments that keep one (not ported). Nothing here connects beyond 127.0.0.1.
#[test]
fn core_mode_answers_the_mcp_routes() {
    let root = temp_dir("r8");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("r8-cwd");
    let fallbacks = root.join("fallbacks.log");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command
            .env("POWER_ORIGINAL_ROOT", &web)
            .env("POWER_MCP_HOST", "mcp.test")
            .env("RUST_ANYTHING_FALLBACK_LOG", &fallbacks);
        command
    });
    let written = std::fs::read_to_string(data.join("admin_password")).expect("the password file");
    let admin = format!("Authorization: Bearer {}", written.trim_end());
    let detail = |body: &[u8]| json_of(body)["detail"].clone();
    let mcp_head = |status_line: &str, length: usize, extra: &[(&str, &str)]| {
        let length = length.to_string();
        let mut fields = vec![
            ("cache-control", "private, no-store"),
            ("x-content-type-options", "nosniff"),
        ];
        fields.extend_from_slice(extra);
        fields.push(("content-length", &length));
        fields.push(("content-type", "application/json"));
        finished_head(status_line, &fields, "/mcp")
    };
    let rpc = |fields: &[&str], body: &str| {
        let mut head = "POST /mcp HTTP/1.1\r\nHost: mcp.test\r\nConnection: close\r\n".to_string();
        for field in fields {
            head.push_str(field);
            head.push_str("\r\n");
        }
        head.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        core.send(head.as_bytes())
    };

    // The switch is off at a first start: the 503 before any token is looked at.
    let (head, body) = rpc(&[], "{}");
    let disabled = br#"{"detail":"MCP server is disabled"}"#;
    assert_eq!(
        head,
        mcp_head("HTTP/1.1 503 Service Unavailable", disabled.len(), &[])
    );
    assert_eq!(body, disabled);
    // The admin routes: the status, a body json.loads cannot read, the model's 422, the switch.
    let (head, body) = core.send(&get("/api/admin/mcp", &[&admin]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["endpoint"], "https://mcp.test/mcp");
    let (head, _) = core.send(&with_body("PATCH", "/api/admin/mcp", &[&admin], "{"));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(field(&head, "pragma"), Some("no-cache"), "{head}");
    let (head, body) = core.send(&with_body(
        "PATCH",
        "/api/admin/mcp",
        &[&admin],
        r#"{"enabled": 1}"#,
    ));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(detail(&body), "Некоректні поля запиту");
    let (head, body) = core.send(&with_body(
        "PATCH",
        "/api/admin/mcp",
        &[&admin],
        r#"{"enabled": true}"#,
    ));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["enabled"], true);
    let create = |body: &str| {
        core.send(&with_body(
            "POST",
            "/api/admin/mcp/accounts",
            &[&admin],
            body,
        ))
    };
    let (head, made) = create(r#"{"name": "Аналітика"}"#);
    assert!(head.starts_with("HTTP/1.1 201 Created\r\n"), "{head}");
    let token = json_of(&made)["token"].as_str().unwrap_or("").to_string();
    let id = json_of(&made)["account"]["id"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let (head, body) = create(r#"{"name": "аналітика"}"#);
    assert!(
        head.starts_with("HTTP/1.1 201 Created\r\n"),
        "{head}: {body:?}"
    );
    let (head, body) = create(r#"{"name": "Аналітика"}"#);
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(
        detail(&body),
        "Обліковий запис MCP із такою назвою вже існує"
    );
    let (head, body) = core.send(&with_body(
        "PATCH",
        "/api/admin/mcp/accounts/nope",
        &[&admin],
        r#"{"name": "Y"}"#,
    ));
    assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"), "{head}");
    assert_eq!(detail(&body), "Обліковий запис MCP не знайдено");
    let bearer = format!("Authorization: Bearer {token}");
    let wanted = [
        "Content-Type: application/json",
        "Accept: application/json, text/event-stream",
    ];
    let full = [&bearer as &str, wanted[0], wanted[1]];

    // The gateway: the token, the method, the transport fields, then the body.
    let (head, body) = rpc(&wanted, r#"{"jsonrpc": "2.0", "id": 1, "method": "ping"}"#);
    let required = br#"{"detail":"A separate MCP bearer token is required"}"#;
    let realm = [("www-authenticate", "Bearer realm=\"mcp\"")];
    assert_eq!(
        head,
        mcp_head("HTTP/1.1 401 Unauthorized", required.len(), &realm)
    );
    assert_eq!(body, required);
    let (head, body) = core.send(
        format!("GET /mcp HTTP/1.1\r\nHost: mcp.test\r\nConnection: close\r\n{bearer}\r\n\r\n")
            .as_bytes(),
    );
    let post = br#"{"detail":"Use POST for stateless MCP"}"#;
    assert_eq!(
        head,
        mcp_head(
            "HTTP/1.1 405 Method Not Allowed",
            post.len(),
            &[("allow", "POST")]
        )
    );
    assert_eq!(body, post);
    let (head, _) = rpc(&[&bearer, wanted[0]], "{}");
    assert!(
        head.starts_with("HTTP/1.1 406 Not Acceptable\r\n"),
        "{head}"
    );
    let (head, _) = rpc(&[&bearer, wanted[1]], "{}");
    assert!(
        head.starts_with("HTTP/1.1 415 Unsupported Media Type\r\n"),
        "{head}"
    );
    let ping = r#"{"jsonrpc": "2.0", "id": 7, "method": "ping"}"#;
    let (head, body) = rpc(&full, ping);
    let pong = br#"{"jsonrpc":"2.0","id":7,"result":{}}"#;
    assert_eq!(head, mcp_head("HTTP/1.1 200 OK", pong.len(), &[]));
    assert_eq!(body, pong);
    let (head, body) = rpc(&full, "{");
    assert!(head.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{head}");
    assert_eq!(json_of(&body)["error"]["code"], -32700);
    let (head, body) = rpc(
        &full,
        r#"{"jsonrpc": "2.0", "method": "notifications/initialized"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 202 Accepted\r\n"), "{head}");
    assert!(body.is_empty());
    let (head, body) = rpc(
        &full,
        r#"{"jsonrpc": "2.0", "id": "a", "method": "tools/call", "params": {"name": "list_databases"}}"#,
    );
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let text = json_of(&body)["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(
        text.starts_with(r#"{"databases": [{"id": "power""#),
        "{text}"
    );
    // Past 64 KiB the 413 goes out and the rest of the body is read after it; the connection is
    // answered, not reset.
    let large = format!(
        r#"{{"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {{"x": "{}"}}}}"#,
        "y".repeat(70_000)
    );
    let (head, body) = rpc(&full, &large);
    let cap = br#"{"detail":"MCP request exceeds 64 KiB"}"#;
    assert_eq!(
        head,
        mcp_head("HTTP/1.1 413 Content Too Large", cap.len(), &[])
    );
    assert_eq!(body, cap);
    // `100 Continue` goes out when `request.stream()` first reads, never before a refusal.
    let mut stream =
        TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, core.port))).expect("connect");
    stream.set_read_timeout(Some(STEP)).expect("a timeout");
    let asked = format!(
        "POST /mcp HTTP/1.1\r\nHost: mcp.test\r\nConnection: close\r\n{bearer}\r\n{}\r\n{}\r\nExpect: 100-continue\r\nContent-Length: {}\r\n\r\n",
        wanted[0],
        wanted[1],
        ping.len()
    );
    stream.write_all(asked.as_bytes()).expect("the head");
    let mut interim = [0u8; 25];
    stream.read_exact(&mut interim).expect("the interim answer");
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    stream.write_all(ping.as_bytes()).expect("the body");
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).expect("the answer");
    assert!(answer.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let (head, _) = rpc(&["Expect: 100-continue", wanted[0], wanted[1]], ping);
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
    // A lone surrogate json.loads keeps in the id: the answer cannot be encoded (main.py's 500).
    let kept = r#"{"jsonrpc": "2.0", "id": "\ud800", "method": "ping"}"#;
    let (head, body) = rpc(&full, kept);
    assert!(
        head.starts_with("HTTP/1.1 500 Internal Server Error\r\n"),
        "{head}"
    );
    assert_eq!(detail(&body), "Внутрішня помилка сервера");
    // ... and in tool arguments: not ported.
    let kept = r#"{"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_tables", "arguments": {"database": "\ud800"}}}"#;
    let (head, _) = rpc(&full, kept);
    assert!(head.starts_with("HTTP/1.1 503 "), "{head}");
    // Rotation and deletion take the token away at once.
    let (head, _) = core.send(&with_body(
        "POST",
        &format!("/api/admin/mcp/accounts/{id}/token"),
        &[&admin],
        "",
    ));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let (head, _) = rpc(&full, ping);
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
    let (head, body) = core.send(&with_body(
        "DELETE",
        &format!("/api/admin/mcp/accounts/{id}"),
        &[&admin],
        "",
    ));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body), serde_json::json!({"ok": true}));
    let (head, _) = core.send(&with_body(
        "DELETE",
        &format!("/api/admin/mcp/accounts/{id}"),
        &[&admin],
        "",
    ));
    assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"), "{head}");

    let log = std::fs::read_to_string(&fallbacks).expect("the fallback log");
    assert_eq!(log.lines().collect::<Vec<_>>(), ["POST /mcp"]);
    let mut stderr = core.seen.join("\n");
    while let Ok(line) = core.lines.try_recv() {
        stderr.push('\n');
        stderr.push_str(&line);
    }
    assert!(!stderr.contains("net-guard: "), "{stderr}");
    assert!(
        stderr.contains("in position 23: surrogates not allowed"),
        "{stderr}"
    );
    drop(core);
    remove(&root);
    remove(&cwd);
}

/// A request on a connection the test keeps, and the bytes the core sends on it within `seconds`.
fn stream_bytes(port: u16, request: &[u8], seconds: u64) -> Vec<u8> {
    let mut stream =
        TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("a timeout");
    stream.write_all(request).expect("the request");
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut data = Vec::new();
    let mut buffer = [0u8; 65536];
    while Instant::now() < deadline {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&buffer[..n]),
            Err(_) => {}
        }
    }
    data
}

/// Slice R9: core mode answers the Kyiv Digital and YASNO routes (app/kd_api.py, app/yasno_api.py)
/// from its state, here with both integrations switched on and no session authorized, so nothing
/// reaches a provider: `_api_errors`' 401 of a session that is needed, a phone the service refuses
/// before any request (also one that keeps a lone surrogate, which the unconstrained `phone` field
/// takes), `string_unicode` for a lone surrogate in a constrained field, an address id past 64 bits
/// that never reaches the client, the outage query model, and the head and first frames of both
/// push streams (KD's `event: ready` chunk with its size in lower-case hex, YASNO's head alone).
#[test]
fn core_mode_answers_the_kd_and_yasno_routes() {
    let root = temp_dir("r9");
    let data = startable_folder(&root.join("data-copy"));
    // No KD database yet: the service makes it on first use.
    std::fs::remove_file(data.join("kd.db")).expect("kd.db");
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("r9-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command
            .env("POWER_ORIGINAL_ROOT", &web)
            .env("KD_ENABLED", "1")
            .env("YASNO_ENABLED", "1");
        command
    });
    let written = std::fs::read_to_string(data.join("admin_password")).expect("the password file");
    let bearer = format!("Authorization: Bearer {}", written.trim_end());
    let json = "Content-Type: application/json";
    let fields = [bearer.as_str(), json];
    let detail = |body: &[u8]| json_of(body)["detail"].clone();
    let surrogate = format!("{}ud800", char::from(92u8));

    let (head, body) = core.send(&get("/api/kd/status", &[&bearer]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["enabled"], true);
    let (head, body) = core.send(&get("/api/yasno/status", &[&bearer]));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["authorized"], false);
    for target in ["/api/kd/subscriptions", "/api/kd/dtek/streets?search=ab"] {
        let (head, body) = core.send(&get(target, &[&bearer]));
        assert!(
            head.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
            "{target}: {head}"
        );
        assert_eq!(detail(&body), "Потрібна авторизація Kyiv Digital");
    }
    for body in [
        r#"{"phone": "x"}"#.to_string(),
        format!(r#"{{"phone": "{surrogate}"}}"#),
    ] {
        let (head, answer) = core.send(&with_body("POST", "/api/kd/login", &fields, &body));
        assert!(head.starts_with("HTTP/1.1 422 "), "{body}: {head}");
        assert_eq!(
            detail(&answer),
            "Номер має виглядати +380XXXXXXXXX",
            "{body}"
        );
    }
    let body = format!(r#"{{"phone": "+380501234567", "recaptcha_token": "{surrogate}", "x": 1}}"#);
    let (head, answer) = core.send(&with_body("POST", "/api/kd/login", &fields, &body));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    assert_eq!(
        detail(&answer),
        serde_json::json!([
            {"type": "string_unicode", "loc": ["body", "recaptcha_token"], "msg": "Некоректне значення"},
            {"type": "extra_forbidden", "loc": ["body", "x"], "msg": "Некоректне значення"}
        ])
    );
    let big = "99999999999999999999999";
    let (head, body) = core.send(&with_body(
        "PUT",
        &format!("/api/kd/subscriptions/{big}/notifications"),
        &fields,
        r#"{"enabled": true, "at_night": false}"#,
    ));
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");
    assert_eq!(detail(&body), "Потрібна авторизація Kyiv Digital");
    for target in [
        format!("/api/yasno/addresses/{big}/planned-outages"),
        format!("/api/yasno/outages?region_id={big}&group=1"),
        "/api/yasno/addresses".to_string(),
    ] {
        let (head, body) = core.send(&get(&target, &[&bearer]));
        assert!(
            head.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
            "{target}: {head}"
        );
        assert_eq!(detail(&body), "Потрібна авторизація YASN\u{43e}");
    }
    let (head, body) = core.send(&get("/api/yasno/outages?h=1&region_id=x", &[&bearer]));
    assert!(head.starts_with("HTTP/1.1 422 "), "{head}");
    let kinds: Vec<String> = json_of(&body)["detail"]
        .as_array()
        .expect("a list")
        .iter()
        .map(|e| e["type"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(kinds, ["int_parsing", "extra_forbidden"]);

    // The streams: their heads at once, KD's ready frame as one chunk of 0x4017 bytes.
    let kd = stream_bytes(
        core.port,
        format!("GET /api/kd/stream HTTP/1.1\r\nHost: 127.0.0.1:8000\r\n{bearer}\r\n\r\n")
            .as_bytes(),
        2,
    );
    let text = String::from_utf8_lossy(&kd);
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text:.400}");
    assert_eq!(
        field(&text, "cache-control"),
        Some("private, no-store, no-cache, no-transform")
    );
    assert_eq!(
        field(&text, "content-type"),
        Some("text/event-stream; charset=utf-8")
    );
    assert_eq!(field(&text, "transfer-encoding"), Some("chunked"));
    assert!(
        text.contains("\r\n\r\n4017\r\nevent: ready\ndata: {}\n\n:"),
        "{text:.400}"
    );
    let yasno = stream_bytes(
        core.port,
        format!("GET /api/yasno/stream HTTP/1.1\r\nHost: 127.0.0.1:8000\r\n{bearer}\r\n\r\n")
            .as_bytes(),
        1,
    );
    let text = String::from_utf8_lossy(&yasno);
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
    assert!(
        text.ends_with("transfer-encoding: chunked\r\n\r\n"),
        "{text}"
    );

    let mut stderr = core.seen.join("\n");
    while let Ok(line) = core.lines.try_recv() {
        stderr.push('\n');
        stderr.push_str(&line);
    }
    assert!(!stderr.contains("net-guard: "), "{stderr}");
    drop(core);
    remove(&root);
    remove(&cwd);
}

#[test]
fn core_mode_workers_ws_and_proxyhub_admin() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use worker_protocol::{
        PROTOCOL_VERSION, PressureState, ServerToWorker, WorkerCapabilities, WorkerTelemetry,
        WorkerToServer,
    };

    let root = temp_dir("workers");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("workers-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command.env("POWER_ORIGINAL_ROOT", &web);
        command.env("POWER_WORKERS_ENABLED", "1");
        command.env("POWER_WORKER_TOKEN", "worker-e2e-secret-token-123456");
        command.env("POWER_PROXYHUB_ENABLED", "0");
        command
    });
    let written = std::fs::read_to_string(data.join("admin_password")).expect("the password file");
    let bearer = format!("Authorization: Bearer {}", written.trim_end());
    let bearer = [bearer.as_str()];

    // 1. Unauthenticated /api/workers/v1/ws is rejected with 401.
    let (head, _) = core.send(&get("/api/workers/v1/ws", &[]));
    assert!(head.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{head}");

    // 2. ProxyHub admin GET + PUT persistence + secret masking (loopback base_url so net-guard stays clean).
    let (head, body) = core.send(&get("/api/admin/proxy/hub", &bearer));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let hub0 = json_of(&body);
    assert_eq!(hub0["config"]["enabled"], false);

    let (head, body) = core.send(&with_body(
        "PUT",
        "/api/admin/proxy/hub",
        &bearer,
        r#"{"enabled":true,"mode":"fallback","base_url":"http://127.0.0.1:18999","api_key":"phk_e2e_secret_000111222","countries":["UA","PL","DE"]}"#,
    ));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let hub1 = json_of(&body);
    assert_eq!(hub1["config"]["enabled"], true);
    assert_eq!(hub1["config"]["api_key_set"], true);
    assert_eq!(hub1["config"]["api_key_prefix"], "phk_e2e_");
    assert!(
        !String::from_utf8_lossy(&body).contains("phk_e2e_secret_000111222"),
        "raw ProxyHub key must never appear in admin response"
    );

    // 3. Workers admin endpoint shows 0 online workers initially.
    let (head, body) = core.send(&get("/api/admin/workers", &bearer));
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let ws0 = json_of(&body);
    assert_eq!(ws0["enabled"], true);
    assert_eq!(ws0["online_workers"], 0);

    // 4. Live RFC 6455 WebSocket upgrade over HTTP/1.1 on loopback.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async {
        let stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, core.port))
            .await
            .expect("tcp connect");
        let url = format!("ws://127.0.0.1:{}/api/workers/v1/ws", core.port);
        let mut req = url.into_client_request().expect("ws request");
        req.headers_mut().insert(
            "Authorization",
            "Bearer worker-e2e-secret-token-123456".parse().unwrap(),
        );
        let (mut ws, resp) = tokio_tungstenite::client_async(req, stream)
            .await
            .expect("ws upgrade 101");
        assert_eq!(resp.status().as_u16(), 101);

        let hello = WorkerToServer::Hello {
            protocol_version: PROTOCOL_VERSION,
            worker_id: "gcp-e2e-vm".into(),
            version: "0.1.0".into(),
            arch: "x86_64".into(),
            capabilities: WorkerCapabilities {
                browser_cdp: true,
                http_fetch: false,
                home_proxy: true,
                proxyhub: true,
            },
            telemetry: WorkerTelemetry {
                mem_total_mb: 969,
                mem_available_mb: 540,
                swap_total_mb: 2048,
                swap_used_mb: 4,
                swap_growth_30s_mb: 0,
                mem_psi_some_avg10: Some(0.0),
                worker_rss_mb: 16,
                chromium_rss_mb: 190,
                chromium_running: true,
                cpu_load_1m: Some(0.15),
                in_flight_browser: 0,
                max_browser_slots: 1,
                available_browser_slots: 1,
                pressure_state: PressureState::Ok,
                home_proxy_ok: Some(true),
                proxyhub_ok: Some(true),
                paused: false,
            },
        };
        ws.send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
            .await
            .expect("send hello");

        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("welcome timeout")
            .expect("welcome stream")
            .expect("welcome frame");
        let welcome: ServerToWorker =
            serde_json::from_str(frame.to_text().expect("text frame")).expect("parse welcome");
        assert!(matches!(
            welcome,
            ServerToWorker::Welcome {
                protocol_version: PROTOCOL_VERSION,
                ..
            }
        ));

        // 5. Admin API now reports the live online worker.
        let (head, body) = core.send(&get("/api/admin/workers", &bearer));
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        let ws1 = json_of(&body);
        assert_eq!(ws1["online_workers"], 1);
        assert_eq!(ws1["workers"][0]["worker_id"], "gcp-e2e-vm");
        assert_eq!(ws1["workers"][0]["status"], "online");
        assert_eq!(ws1["workers"][0]["telemetry"]["mem_available_mb"], 540);

        // 6. Admin pause + recycle_browser command reaches worker over WS immediately.
        let (head, body) = core.send(&with_body(
            "POST",
            "/api/admin/workers/gcp-e2e-vm/state",
            &bearer,
            r#"{"paused":true,"recycle_browser":true}"#,
        ));
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert_eq!(json_of(&body)["ok"], true);

        let ctrl_frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("control timeout")
            .expect("control stream")
            .expect("control frame");
        let ctrl: ServerToWorker =
            serde_json::from_str(ctrl_frame.to_text().expect("ctrl text")).expect("parse ctrl");
        assert!(matches!(
            ctrl,
            ServerToWorker::Control {
                paused: Some(true),
                recycle_browser: true,
                ..
            }
        ));

        let _ = ws.close(None).await;
    });

    let mut stderr = core.seen.join("\n");
    while let Ok(line) = core.lines.try_recv() {
        stderr.push('\n');
        stderr.push_str(&line);
    }
    assert!(!stderr.contains("net-guard: "), "{stderr}");
    drop(core);
    remove(&root);
    remove(&cwd);
}

#[test]
fn core_mode_is_default_when_power_rust_core_is_unset_and_accepts_power_web_root() {
    let root = temp_dir("default-core");
    let data = startable_folder(&root.join("data-copy"));
    let web = web_root(&root.join("project"));
    let cwd = temp_dir("default-core-cwd");
    let core = Core::start(|port| {
        let mut command = core_command(&data, &cwd, port);
        command
            .env_remove("POWER_RUST_CORE")
            .env_remove("POWER_ORIGINAL_ROOT")
            .env("POWER_WEB_ROOT", &web);
        command
    });
    let (head, body) = core.send(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert_eq!(json_of(&body)["status"], "ok");
    let (index_head, index_body) = core.send(b"GET /index.html HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    assert!(index_head.starts_with("HTTP/1.1 200 OK\r\n"), "{index_head}");
    assert_eq!(index_body, b"<p>index</p>");
    drop(core);
    remove(&root);
    remove(&cwd);
}
