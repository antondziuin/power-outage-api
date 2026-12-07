//! CPython 3.13 `pathlib.Path.glob` for a pattern of one path segment, as the original calls it
//! (`directory.glob(f"{prefix}-auto-*.db")`, `.glob("*.py")`).
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1).
//! `glob` translates the pattern with `fnmatch._translate` (`*`, `?`, `[...]` with `!`, ranges,
//! the removal of empty ranges and the escapes CPython adds) and matches every directory entry
//! with `re` semantics: case-insensitive on Windows (`re.IGNORECASE`: simple lowercase of both
//! sides plus CPython's extra equivalences `re._casefix`, e.g. `ı`/`i`, `ſ`/`s`, `µ`/`μ`),
//! case-sensitive on POSIX. A pattern without `*?[` is a literal: the entry is returned when it
//! exists. Patterns of several segments (`a/*.db`, `**`) are not ported ([`GlobError::Segments`]).
//!
//! Case mapping comes from Rust's Unicode tables, CPython 3.13 uses Unicode 15.1: characters
//! whose case changed between the versions may match differently.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

/// Why `Path.glob` refuses a pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GlobError {
    /// `NotImplementedError: Non-relative patterns are unsupported` (a drive or a root).
    NonRelative,
    /// `ValueError: Unacceptable pattern: '.'` (an empty pattern).
    Unacceptable,
    /// `re.PatternError`: a range CPython's `re` refuses (`bad character range`).
    BadRange,
    /// A pattern of several path segments: not ported.
    Segments,
}

impl GlobError {
    /// The Python exception class.
    pub fn class(&self) -> &'static str {
        match self {
            Self::NonRelative | Self::Segments => "NotImplementedError",
            Self::Unacceptable => "ValueError",
            Self::BadRange => "PatternError",
        }
    }
}

impl fmt::Display for GlobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NonRelative => "Non-relative patterns are unsupported",
            Self::Unacceptable => "Unacceptable pattern: '.'",
            Self::BadRange => "bad character range",
            Self::Segments => "patterns of several path segments are not ported",
        })
    }
}

impl std::error::Error for GlobError {}

/// `re._casefix._EXTRA_CASES` of CPython 3.13: lowercase characters `re.IGNORECASE` treats as
/// equal although their lowercase differs.
const EXTRA_CASES: [(u32, &[u32]); 50] = [
    (105, &[305]),
    (115, &[383]),
    (181, &[956]),
    (305, &[105]),
    (383, &[115]),
    (837, &[953, 8126]),
    (912, &[8147]),
    (944, &[8163]),
    (946, &[976]),
    (949, &[1013]),
    (952, &[977]),
    (953, &[837, 8126]),
    (954, &[1008]),
    (956, &[181]),
    (960, &[982]),
    (961, &[1009]),
    (962, &[963]),
    (963, &[962]),
    (966, &[981]),
    (976, &[946]),
    (977, &[952]),
    (981, &[966]),
    (982, &[960]),
    (1008, &[954]),
    (1009, &[961]),
    (1013, &[949]),
    (1074, &[7296]),
    (1076, &[7297]),
    (1086, &[7298]),
    (1089, &[7299]),
    (1090, &[7300, 7301]),
    (1098, &[7302]),
    (1123, &[7303]),
    (7296, &[1074]),
    (7297, &[1076]),
    (7298, &[1086]),
    (7299, &[1089]),
    (7300, &[1090, 7301]),
    (7301, &[1090, 7300]),
    (7302, &[1098]),
    (7303, &[1123]),
    (7304, &[42571]),
    (7777, &[7835]),
    (7835, &[7777]),
    (8126, &[837, 953]),
    (8147, &[912]),
    (8163, &[944]),
    (42571, &[7304]),
    (64261, &[64262]),
    (64262, &[64261]),
];

/// `_sre.unicode_tolower`: the simple lowercase mapping (`İ` -> `i`).
pub fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn upper(c: char) -> char {
    let mut it = c.to_uppercase();
    match (it.next(), it.next()) {
        (Some(u), None) => u,
        _ => c,
    }
}

fn extra(c: char) -> &'static [u32] {
    EXTRA_CASES
        .iter()
        .find(|(k, _)| *k == u32::from(c))
        .map_or(&[], |(_, v)| v)
}

#[derive(Clone, Debug)]
enum Item {
    /// `*`: any run of characters but the separator.
    Star,
    /// `?`: one character but the separator.
    One,
    /// `[!]`: any one character.
    Any,
    /// An empty set: never matches.
    Never,
    Set(Set),
}

/// A character set (`[...]` or one literal character), as `re` compiles it.
#[derive(Clone, Debug, Default)]
struct Set {
    negate: bool,
    members: HashSet<char>,
    /// Ranges beyond the BMP (`RANGE_UNI_IGNORE`).
    wide: Vec<(char, char)>,
}

/// A compiled one-segment pattern.
#[derive(Clone, Debug)]
pub struct Pattern {
    items: Vec<Item>,
    fold: bool,
    /// The segment is `*`, which `glob.translate` makes `[^sep]+`.
    star: bool,
}

const SEP: char = if cfg!(windows) { '\\' } else { '/' };

impl Set {
    fn add(&mut self, c: char, fold: bool) {
        let c = if fold { lower(c) } else { c };
        self.members.insert(c);
        if fold {
            self.members
                .extend(extra(c).iter().filter_map(|&k| char::from_u32(k)));
        }
    }

    fn add_range(&mut self, lo: char, hi: char, fold: bool) {
        for c in lo..=hi {
            if u32::from(c) > 0xFFFF && fold {
                self.wide.push((lo, hi));
                return;
            }
            self.add(c, fold);
        }
    }

    fn contains(&self, c: char, fold: bool) -> bool {
        let c = if fold { lower(c) } else { c };
        let hit = self.members.contains(&c)
            || self
                .wide
                .iter()
                .any(|&(lo, hi)| (lo..=hi).contains(&c) || (lo..=hi).contains(&upper(c)));
        hit != self.negate
    }
}

/// `fnmatch._translate` of a `[` at `chars[start - 1]`: the set and the index after it, or
/// `None` when no `]` closes it (then `[` is a literal).
fn bracket(chars: &[char], start: usize, fold: bool) -> Option<Result<(Item, usize), GlobError>> {
    let n = chars.len();
    let mut j = start;
    if j < n && chars[j] == '!' {
        j += 1;
    }
    if j < n && chars[j] == ']' {
        j += 1;
    }
    while j < n && chars[j] != ']' {
        j += 1;
    }
    if j >= n {
        return None;
    }
    let text = |a: usize, b: usize| chars[a..b].iter().collect::<String>();
    let escape = |s: &str| s.replace('\\', "\\\\");
    let mut stuff = if !chars[start..j].contains(&'-') {
        escape(&text(start, j))
    } else {
        let mut chunks = Vec::new();
        let mut i = start;
        let mut k = if chars[start] == '!' {
            start + 2
        } else {
            start + 1
        };
        while let Some(found) = (k..j).find(|&x| chars[x] == '-') {
            chunks.push(text(i, found));
            i = found + 1;
            k = found + 3;
        }
        let chunk = text(i, j);
        match chunks.last_mut() {
            Some(last) if chunk.is_empty() => last.push('-'),
            _ => chunks.push(chunk),
        }
        for k in (1..chunks.len()).rev() {
            let (Some(a), Some(b)) = (chunks[k - 1].chars().last(), chunks[k].chars().next())
            else {
                continue;
            };
            if a > b {
                let mut merged: String = chunks[k - 1]
                    .chars()
                    .take(chunks[k - 1].chars().count() - 1)
                    .collect();
                merged.extend(chunks[k].chars().skip(1));
                chunks[k - 1] = merged;
                chunks.remove(k);
            }
        }
        chunks
            .iter()
            .map(|s| escape(s).replace('-', "\\-"))
            .collect::<Vec<_>>()
            .join("-")
    };
    stuff = stuff.chars().fold(String::new(), |mut out, c| {
        if "&~|".contains(c) {
            out.push('\\');
        }
        out.push(c);
        out
    });
    Some(Ok((
        match stuff.as_str() {
            "" => Item::Never,
            "!" => Item::Any,
            _ => {
                if let Some(rest) = stuff.strip_prefix('!') {
                    stuff = format!("^{rest}");
                } else if stuff.starts_with(['^', '[']) {
                    stuff = format!("\\{stuff}");
                }
                match class(&stuff, fold) {
                    Ok(set) => Item::Set(set),
                    Err(e) => return Some(Err(e)),
                }
            }
        },
        j + 1,
    )))
}

/// `sre_parse` of the inside of `[...]` (no closing `]`).
fn class(stuff: &str, fold: bool) -> Result<Set, GlobError> {
    let chars: Vec<char> = stuff.chars().collect();
    let mut set = Set::default();
    let mut i = 0;
    if chars.first() == Some(&'^') {
        set.negate = true;
        i = 1;
    }
    let next = |i: &mut usize| {
        let c = chars.get(*i).copied();
        *i += 1;
        match c {
            Some('\\') => {
                *i += 1;
                chars.get(*i - 1).copied()
            }
            other => other,
        }
    };
    while i < chars.len() {
        let Some(lo) = next(&mut i) else { break };
        if chars.get(i) == Some(&'-') {
            i += 1;
            match next(&mut i) {
                None => {
                    set.add(lo, fold);
                    set.add('-', fold);
                }
                Some(hi) if hi < lo => return Err(GlobError::BadRange),
                Some(hi) => set.add_range(lo, hi, fold),
            }
        } else {
            set.add(lo, fold);
        }
    }
    Ok(set)
}

impl Pattern {
    /// `re.compile(glob.translate(pattern, recursive=True, include_hidden=True, seps=sep),
    /// re.IGNORECASE if fold)` for one segment.
    pub fn new(pattern: &str, fold: bool) -> Result<Self, GlobError> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut items = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            i += 1;
            match c {
                '*' if !matches!(items.last(), Some(Item::Star)) => items.push(Item::Star),
                '*' => {}
                '?' => items.push(Item::One),
                '[' => match bracket(&chars, i, fold) {
                    Some(found) => {
                        let (item, end) = found?;
                        items.push(item);
                        i = end;
                    }
                    None => items.push(literal(c, fold)),
                },
                c => items.push(literal(c, fold)),
            }
        }
        Ok(Self {
            items,
            fold,
            star: pattern == "*",
        })
    }

    /// `re.match(...)` of the whole name.
    pub fn is_match(&self, name: &str) -> bool {
        let name: Vec<char> = name.chars().collect();
        !(self.star && name.is_empty()) && self.matches(&self.items, &name)
    }

    fn matches(&self, items: &[Item], name: &[char]) -> bool {
        let n = name.len();
        let mut dp = vec![false; n + 1];
        dp[0] = true;
        for item in items {
            match item {
                Item::Star => {
                    for j in 1..=n {
                        if !self.is_sep(name[j - 1]) {
                            dp[j] |= dp[j - 1];
                        }
                    }
                }
                _ => {
                    let mut any = false;
                    for j in (1..=n).rev() {
                        let ok = dp[j - 1] && self.one(item, name[j - 1]);
                        dp[j] = ok;
                        any |= ok;
                    }
                    dp[0] = false;
                    if !any {
                        return false;
                    }
                }
            }
        }
        dp[n]
    }

    fn is_sep(&self, c: char) -> bool {
        if self.fold { lower(c) == SEP } else { c == SEP }
    }

    fn one(&self, item: &Item, c: char) -> bool {
        match item {
            Item::One => !self.is_sep(c),
            Item::Any => true,
            Item::Set(set) => set.contains(c, self.fold),
            Item::Never | Item::Star => false,
        }
    }
}

fn literal(c: char, fold: bool) -> Item {
    let mut set = Set::default();
    set.add(c, fold);
    Item::Set(set)
}

/// `pathlib.Path(directory).glob(pattern)` for a pattern of one segment, in the order the
/// directory lists its entries (`os.scandir`). A directory that cannot be listed gives nothing.
pub fn glob(directory: &Path, pattern: &str) -> Result<Vec<PathBuf>, GlobError> {
    let chars: Vec<char> = pattern.chars().collect();
    let windows = cfg!(windows);
    let is_sep = |c: &char| *c == '/' || (windows && *c == '\\');
    if chars.first().is_some_and(is_sep) || (windows && chars.get(1) == Some(&':')) {
        return Err(GlobError::NonRelative);
    }
    if chars.iter().any(is_sep) {
        return Err(GlobError::Segments);
    }
    if pattern.is_empty() || pattern == "." {
        return Err(GlobError::Unacceptable);
    }
    if pattern == ".." || pattern == "**" {
        return Err(GlobError::Segments);
    }
    if !pattern.contains(['*', '?', '[']) {
        let path = directory.join(pattern);
        return Ok(if path.symlink_metadata().is_ok() {
            vec![path]
        } else {
            Vec::new()
        });
    }
    let matcher = Pattern::new(pattern, windows)?;
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Ok(Vec::new());
    };
    Ok(entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| matcher.is_match(name))
        .map(|name| directory.join(name))
        .collect())
}
