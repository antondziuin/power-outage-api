//! The safety envelope of core mode (rust/notes/p5-routes-plan.md section 2.2, items 1-3;
//! ADR-033 D1, D18, D21): what the environment must hold before the core may touch a file.
//!
//! Everything here reads the environment and compares paths. The only file system access is the
//! resolution of a path that the lexical comparison let through (`std::fs::canonicalize` of the
//! path or of its deepest existing ancestor, a metadata lookup, as `Path.resolve()` makes it in
//! `hermetic.refuse_forbidden_data_dir`), and the link count of a data path that is a file (a
//! hard link is a name that resolution cannot map back, so a file with more than one name is
//! refused; Python's rule has no such check): nothing is opened for reading or writing, nothing
//! is created, no listing or mtime changes. The writer lock (`super::lock`) comes after.

use std::ffi::OsString;
use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Core mode never starts an original (ADR-033 D1).
pub const ORIGINAL_COMMAND: &str = "POWER_ORIGINAL_COMMAND";
/// The outbound guard's switch (ADR-033 D18): `loopback` or `any`, nothing else.
pub const OUTBOUND: &str = "POWER_OUTBOUND";
/// The folder that holds the original's `app/` and `web/` (the door's `POWER_ORIGINAL_ROOT`).
/// When set, its `data/` and `rust/harness/seed-data` are refused as well.
pub const WEB_ROOT: &str = "POWER_WEB_ROOT";
pub const ORIGINAL_ROOT: &str = "POWER_ORIGINAL_ROOT";
/// For tests only: one more repository root whose `data/` and `rust/harness/seed-data` are
/// refused, so a test can prove the refusal on a temporary stand-in instead of the real
/// repository. It only ever adds a refused folder; it can never take one away.
pub const TEST_REPOSITORY: &str = "DTEK_CORE_TEST_REPOSITORY";

/// Data paths that must be set to an absolute path (core-inventories.md section 1). Each
/// defaults to a path relative to the working folder or the project root in the original.
pub const DATA_PATHS: [&str; 6] = [
    "DTEK_DB_PATH",
    "KD_DB_PATH",
    "YASNO_DB_PATH",
    "POWER_ADMIN_PASSWORD_FILE",
    "POWER_BACKUP_DIR",
    "POWER_BROWSER_STATE_DIR",
];
/// Paths that must be set, to an absolute path or to the empty value, which means "none" (the
/// log file, the shared problems log) or "the built-in catalogue" (the sources file).
pub const OPTIONAL_PATHS: [&str; 3] = [
    "POWER_LOG_FILE",
    "POWER_SHARED_PROBLEMS_FILE",
    "POWER_SOURCES_FILE",
];
/// The worker switches (section 2.2 item 2, ADR-033 D21): each must be present, whatever its
/// value, so no default of the original (pollers on, KD on, ...) is ever taken silently.
pub const WORKER_SWITCHES: [&str; 14] = [
    "DTEK_POLL_ON_STARTUP",
    "DTEK_POLL_INTERVAL",
    "POWER_ADDRESS_POLL_INTERVAL",
    "POWER_STREET_SWEEP_ENABLED",
    "POWER_ADDRESS_SUBSCRIPTIONS_ONLY",
    "POWER_REGIONAL_CATALOG_INTERVAL",
    "POWER_GROUP_LOOKUP_ENABLED",
    "POWER_BACKUP_INTERVAL_HOURS",
    "KD_ENABLED",
    "YASNO_ENABLED",
    "PROXY_ENABLED",
    "POWER_MQTT_HOST",
    "TELEGRAM_BOT_TOKEN",
    "DTEK_FETCHER",
];

/// `POWER_OUTBOUND` (ADR-033 D18).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outbound {
    /// Only loopback addresses and `localhost` lookups; every other attempt is refused and
    /// logged (the harness and the standby test site).
    Loopback,
    /// No restriction (production, in its cutover ADR).
    Any,
}

impl fmt::Display for Outbound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Outbound::Loopback => "loopback",
            Outbound::Any => "any",
        })
    }
}

/// What core mode may start with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    /// `DTEK_DB_PATH`, absolute; the writer lock lies next to it.
    pub db_path: PathBuf,
    pub outbound: Outbound,
}

/// Why core mode does not start. Shown as one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(pub String);

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A value as it may appear in a log line: control characters escaped, so the line stays one.
pub fn shown(value: &str) -> String {
    value.chars().flat_map(char::escape_debug).collect()
}

/// The text of a variable; `Err` when it is set but not Unicode.
fn text(name: &str, value: OsString) -> Result<String, String> {
    value.into_string().map_err(|value| {
        format!(
            "{name} is not valid Unicode (`{}`)",
            shown(&value.to_string_lossy())
        )
    })
}

/// Checks the environment (`env` reads one variable) and the data folders. `built_in` is the
/// repository this binary was built from (its `data/` and seed are refused too). Every problem
/// the environment shows is named in the one refusal; the folder checks come only after the
/// environment is complete.
pub fn check(
    env: &impl Fn(&str) -> Option<OsString>,
    built_in: Option<&Path>,
) -> Result<Envelope, Refusal> {
    let mut problems = Vec::new();
    if env(ORIGINAL_COMMAND).is_some() {
        problems.push(format!(
            "{ORIGINAL_COMMAND} is set: core mode never starts or proxies to an original (ADR-033 D1); remove it"
        ));
    }
    let outbound = match env(OUTBOUND).map(|value| text(OUTBOUND, value)) {
        None => {
            problems.push(format!("{OUTBOUND} is not set (loopback or any)"));
            None
        }
        Some(Err(problem)) => {
            problems.push(problem);
            None
        }
        Some(Ok(value)) => match value.as_str() {
            "loopback" => Some(Outbound::Loopback),
            "any" => Some(Outbound::Any),
            other => {
                problems.push(format!(
                    "{OUTBOUND} is `{}`, not loopback or any",
                    shown(other)
                ));
                None
            }
        },
    };
    let missing: Vec<&str> = DATA_PATHS
        .iter()
        .chain(&OPTIONAL_PATHS)
        .chain(&WORKER_SWITCHES)
        .copied()
        .filter(|name| env(name).is_none())
        .collect();
    if !missing.is_empty() {
        problems.push(format!(
            "not set: {} (core mode takes no default for a data path or a worker switch)",
            missing.join(", ")
        ));
    }
    let mut paths = Vec::new();
    for (name, may_be_empty) in DATA_PATHS
        .iter()
        .map(|name| (*name, false))
        .chain(OPTIONAL_PATHS.iter().map(|name| (*name, true)))
    {
        let Some(value) = env(name) else { continue };
        match text(name, value) {
            Err(problem) => problems.push(problem),
            Ok(value) if value.is_empty() && may_be_empty => {}
            Ok(value) if Path::new(&value).is_absolute() => {
                paths.push((name, PathBuf::from(value)));
            }
            Ok(value) => problems.push(format!(
                "{name} is `{}`, not an absolute path{}",
                shown(&value),
                if may_be_empty { " (or empty)" } else { "" }
            )),
        }
    }
    for name in WORKER_SWITCHES {
        if let Some(Err(problem)) = env(name).map(|value| text(name, value)) {
            problems.push(problem);
        }
    }
    if !problems.is_empty() {
        return Err(Refusal(problems.join("; ")));
    }
    let (Some(outbound), Some((_, db_path))) = (
        outbound,
        paths.iter().find(|(name, _)| *name == DATA_PATHS[0]),
    ) else {
        // INFALLIBLE: no problem was found, so both were read.
        return Err(Refusal("the environment could not be read".to_string()));
    };
    let db_path = db_path.clone();
    let mut roots: Vec<PathBuf> = here(built_in).map(Path::to_path_buf).into_iter().collect();
    for name in [WEB_ROOT, ORIGINAL_ROOT, TEST_REPOSITORY] {
        if let Some(root) = env(name).and_then(|value| value.into_string().ok())
            && !root.is_empty()
        {
            roots.push(std::path::absolute(&root).unwrap_or_else(|_| PathBuf::from(root)));
        }
    }
    let forbidden = forbidden_folders(&roots);
    for (name, path) in &paths {
        if let Some(what) = lexically_inside(path, &forbidden) {
            return Err(Refusal(format!(
                "{name} ({}) is inside {what}: core mode runs only on a copy",
                path.display()
            )));
        }
    }
    for (name, path) in &paths {
        if let Some(what) = resolved_inside(path, &forbidden) {
            return Err(Refusal(format!(
                "{name} ({}) resolves into {what}: core mode runs only on a copy",
                path.display()
            )));
        }
    }
    for (name, path) in &paths {
        match hard_links(path) {
            Ok(Some(links)) => {
                return Err(Refusal(format!(
                    "{name} ({}) has {links} hard links: core mode cannot tell where the other names lie, so it runs only on a plain copy",
                    path.display()
                )));
            }
            Ok(None) => {}
            Err(error) => {
                return Err(Refusal(format!(
                    "{name} ({}): its hard links cannot be counted: {error}",
                    path.display()
                )));
            }
        }
    }
    Ok(Envelope { db_path, outbound })
}

/// The number of names (hard links) of the file at `path`, when it is a file with more than one.
/// Resolving a path never shows the other names of a file, so one of them could lie in a
/// refused folder. Metadata only: on Windows the file is opened with no access right and every
/// sharing mode, as `std::fs::canonicalize` opens it, to read `nNumberOfLinks`.
fn hard_links(path: &Path) -> std::io::Result<Option<u64>> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            let links = link_count(path, &meta)?;
            Ok((links > 1).then_some(links))
        }
        _ => Ok(None),
    }
}

#[cfg(unix)]
fn link_count(_: &Path, meta: &std::fs::Metadata) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt as _;
    Ok(meta.nlink())
}

#[cfg(windows)]
fn link_count(path: &Path, _: &std::fs::Metadata) -> std::io::Result<u64> {
    use std::os::windows::fs::OpenOptionsExt as _;
    /// FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE.
    const SHARE_ALL: u32 = 0x7;
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(SHARE_ALL)
        .open(path)?;
    Ok(winapi_util::file::information(&file)?.number_of_links())
}

/// The folders core mode refuses to run in, with what they are: for each repository root its
/// pristine seed and its `data/` (`hermetic.DEFAULT_SEED_DIR`, `hermetic.REPO_DATA_DIR`).
pub fn forbidden_folders(roots: &[PathBuf]) -> Vec<(PathBuf, String)> {
    let mut folders = Vec::new();
    for root in roots {
        let root = normalized(root);
        folders.push((
            root.join("rust").join("harness").join("seed-data"),
            format!(
                "the pristine seed {}",
                root.join("rust")
                    .join("harness")
                    .join("seed-data")
                    .display()
            ),
        ));
        folders.push((
            root.join("data"),
            format!(
                "the repository's data folder {}",
                root.join("data").display()
            ),
        ));
    }
    folders
}

/// `path` with `.` dropped and `..` taken back lexically (`os.path.abspath`'s normalisation),
/// compared case-insensitively on Windows (`os.path.normcase`).
fn normalized(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn folded(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

fn inside(path: &Path, folder: &Path) -> bool {
    folded(path).starts_with(folded(folder))
}

/// The first forbidden folder `path` lies in, compared as written (no file system access).
pub fn lexically_inside<'a>(path: &Path, forbidden: &'a [(PathBuf, String)]) -> Option<&'a str> {
    let path = normalized(path);
    forbidden
        .iter()
        .find(|(folder, _)| inside(&path, folder))
        .map(|(_, what)| what.as_str())
}

/// The first forbidden folder `path` resolves into, links and junctions followed.
fn resolved_inside<'a>(path: &Path, forbidden: &'a [(PathBuf, String)]) -> Option<&'a str> {
    let path = resolved(path);
    forbidden
        .iter()
        .find(|(folder, _)| inside(&path, &resolved(folder)))
        .map(|(_, what)| what.as_str())
}

/// `Path.resolve()` (not strict): the deepest existing ancestor canonicalized, the rest added.
fn resolved(path: &Path) -> PathBuf {
    let path = normalized(path);
    let mut rest = Vec::new();
    let mut base = path.as_path();
    loop {
        if let Ok(real) = std::fs::canonicalize(base) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                base = parent;
            }
            _ => return path,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn root() -> PathBuf {
        std::env::temp_dir().join("dtek-envelope-root")
    }

    /// A complete environment, as `hermetic.environment()` plus `core_environment()` give it.
    fn complete(data: &Path) -> HashMap<String, OsString> {
        let mut vars = HashMap::new();
        let at = |name: &str| data.join(name).into_os_string();
        for (name, file) in [
            ("DTEK_DB_PATH", "dtek.db"),
            ("KD_DB_PATH", "kd.db"),
            ("YASNO_DB_PATH", "yasno.db"),
            ("POWER_ADMIN_PASSWORD_FILE", "admin_password"),
            ("POWER_BACKUP_DIR", "backups"),
            ("POWER_BROWSER_STATE_DIR", "browser"),
            ("POWER_SOURCES_FILE", "sources.json"),
        ] {
            vars.insert(name.to_string(), at(file));
        }
        for name in ["POWER_LOG_FILE", "POWER_SHARED_PROBLEMS_FILE"] {
            vars.insert(name.to_string(), OsString::new());
        }
        for (name, value) in [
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
            ("TELEGRAM_BOT_TOKEN", "7000000001:AAHarness"),
            ("DTEK_FETCHER", "http"),
            ("POWER_OUTBOUND", "loopback"),
        ] {
            vars.insert(name.to_string(), OsString::from(value));
        }
        vars
    }

    fn run(vars: &HashMap<String, OsString>) -> Result<Envelope, Refusal> {
        let root = root();
        check(&|name: &str| vars.get(name).cloned(), Some(&root))
    }

    fn refused(vars: &HashMap<String, OsString>) -> String {
        run(vars).expect_err("a refusal").0
    }

    #[test]
    fn a_complete_environment_passes() {
        let data = std::env::temp_dir().join("dtek-envelope-data");
        let envelope = run(&complete(&data)).expect("passes");
        assert_eq!(envelope.db_path, data.join("dtek.db"));
        assert_eq!(envelope.outbound, Outbound::Loopback);
        let mut vars = complete(&data);
        vars.insert(OUTBOUND.to_string(), "any".into());
        assert_eq!(run(&vars).expect("passes").outbound, Outbound::Any);
    }

    #[test]
    fn each_variable_is_required() {
        let data = std::env::temp_dir().join("dtek-envelope-data");
        for name in DATA_PATHS
            .iter()
            .chain(&OPTIONAL_PATHS)
            .chain(&WORKER_SWITCHES)
            .chain(&[OUTBOUND])
        {
            let mut vars = complete(&data);
            vars.remove(*name);
            let problem = refused(&vars);
            assert!(problem.contains(name), "{name}: {problem}");
            assert!(!problem.contains('\n'), "{problem}");
        }
    }

    #[test]
    fn every_missing_variable_is_named_in_one_line() {
        let problem = refused(&HashMap::new());
        for name in DATA_PATHS.iter().chain(&WORKER_SWITCHES).chain(&[OUTBOUND]) {
            assert!(problem.contains(name), "{name}: {problem}");
        }
    }

    #[test]
    fn an_empty_worker_switch_counts_as_present() {
        let data = std::env::temp_dir().join("dtek-envelope-data");
        let mut vars = complete(&data);
        for name in WORKER_SWITCHES {
            vars.insert(name.to_string(), OsString::new());
        }
        run(&vars).expect("passes");
    }

    #[test]
    fn data_paths_must_be_absolute_and_not_empty() {
        let data = std::env::temp_dir().join("dtek-envelope-data");
        for name in DATA_PATHS {
            for value in ["", "data/dtek.db", " ", "dtek.db"] {
                let mut vars = complete(&data);
                vars.insert(name.to_string(), value.into());
                let problem = refused(&vars);
                assert!(problem.contains(name), "{problem}");
                assert!(problem.contains("not an absolute path"), "{problem}");
            }
        }
    }

    #[test]
    fn optional_paths_take_the_empty_value_or_an_absolute_path() {
        let data = std::env::temp_dir().join("dtek-envelope-data");
        for name in OPTIONAL_PATHS {
            let mut vars = complete(&data);
            vars.insert(name.to_string(), OsString::new());
            run(&vars).expect("empty passes");
            for value in ["data/logs/service.log", " ", "service.log"] {
                vars.insert(name.to_string(), value.into());
                let problem = refused(&vars);
                assert!(problem.contains(name), "{problem}");
            }
        }
    }

    #[test]
    fn outbound_takes_loopback_or_any_only() {
        let data = std::env::temp_dir().join("dtek-envelope-data");
        for value in ["", "Loopback", "none", "loopback ", "all"] {
            let mut vars = complete(&data);
            vars.insert(OUTBOUND.to_string(), value.into());
            assert!(refused(&vars).contains(OUTBOUND), "{value}");
        }
    }

    #[test]
    fn an_original_command_is_refused_even_when_empty() {
        let data = std::env::temp_dir().join("dtek-envelope-data");
        for value in ["[\"python\"]", ""] {
            let mut vars = complete(&data);
            vars.insert(ORIGINAL_COMMAND.to_string(), value.into());
            assert!(refused(&vars).contains(ORIGINAL_COMMAND), "{value}");
        }
    }

    #[test]
    fn the_seed_and_the_repository_data_are_refused_by_path() {
        let root = root();
        for data in [
            root.join("data"),
            root.join("data").join("sub"),
            root.join("rust").join("harness").join("seed-data"),
            root.join("rust")
                .join("x")
                .join("..")
                .join("harness")
                .join("seed-data"),
        ] {
            let problem = refused(&complete(&data));
            assert!(problem.contains("DTEK_DB_PATH"), "{problem}");
            assert!(problem.contains("is inside"), "{problem}");
        }
        // A folder named like them elsewhere is a copy.
        for data in [root.join("database"), root.join("rust").join("seed-data")] {
            run(&complete(&data)).expect("a copy passes");
        }
    }

    #[test]
    fn one_path_inside_is_enough() {
        let data = std::env::temp_dir().join("dtek-envelope-data");
        let mut vars = complete(&data);
        vars.insert(
            "POWER_BACKUP_DIR".to_string(),
            root().join("data").join("backups").into_os_string(),
        );
        assert!(refused(&vars).contains("POWER_BACKUP_DIR"));
    }

    #[test]
    fn the_original_root_and_the_test_repository_add_refused_folders() {
        let other = std::env::temp_dir().join("dtek-envelope-other");
        for name in [ORIGINAL_ROOT, TEST_REPOSITORY] {
            let mut vars = complete(&other.join("data"));
            run(&vars).expect("not refused without the root");
            vars.insert(name.to_string(), other.clone().into_os_string());
            assert!(
                refused(&vars).contains("repository's data folder"),
                "{name}"
            );
        }
    }

    #[test]
    fn the_real_repository_is_refused_without_touching_it() {
        // Lexical only: the real folders are never resolved, opened or listed here.
        let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let forbidden = forbidden_folders(std::slice::from_ref(&repository));
        let seed = repository.join("rust").join("harness").join("seed-data");
        assert!(lexically_inside(&seed.join("dtek.db"), &forbidden).is_some());
        assert!(lexically_inside(&repository.join("data").join("dtek.db"), &forbidden).is_some());
        if cfg!(windows) {
            let upper = PathBuf::from(repository.join("DATA").to_string_lossy().to_uppercase());
            assert!(lexically_inside(&upper.join("dtek.db"), &forbidden).is_some());
        }
        assert!(lexically_inside(&repository.join("database"), &forbidden).is_none());
    }

    #[test]
    fn a_data_file_with_a_second_name_is_refused() {
        let data = std::env::temp_dir().join(format!("dtek-envelope-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).expect("a folder");
        std::fs::write(data.join("kd.db"), "kd").expect("a file");
        run(&complete(&data)).expect("one name passes");
        std::fs::hard_link(data.join("kd.db"), data.join("other.db")).expect("a hard link");
        let problem = refused(&complete(&data));
        assert!(problem.starts_with("KD_DB_PATH ("), "{problem}");
        assert!(problem.contains(") has 2 hard links: "), "{problem}");
        std::fs::remove_file(data.join("other.db")).expect("the link goes");
        run(&complete(&data)).expect("one name again");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn values_are_shown_on_one_line() {
        assert_eq!(shown("a\nb\tc"), "a\\nb\\tc");
    }

    #[test]
    fn power_address_subscriptions_only_is_required() {
        let data = std::env::temp_dir().join("dtek-envelope-subs-only");
        let mut vars = complete(&data);
        vars.remove("POWER_ADDRESS_SUBSCRIPTIONS_ONLY");
        let problem = refused(&vars);
        assert!(
            problem.contains("POWER_ADDRESS_SUBSCRIPTIONS_ONLY"),
            "{problem}"
        );
    }
}

/// `check`'s built-in repository root as a folder of this host. A root that is not absolute here
/// names no folder: a core cross-built on Windows (stage O, aarch64) embeds its Windows checkout
/// path (`built_in_repository`), which Linux reads as one relative name, and the refusals would
/// then cover `rust/harness/seed-data` and `data/` under the core's working folder, where
/// `rust-anything app replay --fresh` copies the seed (found by the O2 preparation's Linux smoke).
#[cfg(not(windows))]
fn here(root: Option<&Path>) -> Option<&Path> {
    absolute_only(root)
}

/// On Windows the root is the build's absolute checkout path, as given.
#[cfg(windows)]
fn here(root: Option<&Path>) -> Option<&Path> {
    root
}

#[cfg(any(not(windows), test))]
fn absolute_only(root: Option<&Path>) -> Option<&Path> {
    root.filter(|root| root.is_absolute())
}

#[cfg(test)]
mod built_in_root {
    use std::path::Path;

    #[test]
    fn a_relative_built_in_root_names_no_folder() {
        let absolute = std::env::temp_dir();
        assert_eq!(
            super::absolute_only(Some(&absolute)),
            Some(absolute.as_path())
        );
        // What Linux makes of a Windows checkout path, and any other relative root.
        for relative in ["apps/dtek-data-api/../..", "example-power-outage-api/apps/dtek-data-api"] {
            assert_eq!(super::absolute_only(Some(Path::new(relative))), None);
        }
        assert_eq!(super::absolute_only(None), None);
        // Off Windows, the built-in root of a core built on Windows names nothing.
        if cfg!(not(windows)) {
            let windows = Path::new("C:\\example\\power-outage-api\\apps\\dtek-data-api")
                .join("..")
                .join("..");
            assert_eq!(super::here(Some(&windows)), None);
        }
        assert_eq!(super::here(Some(&absolute)), Some(absolute.as_path()));
    }
}
