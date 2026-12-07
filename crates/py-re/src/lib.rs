//! CPython 3.13 `re` for `str` patterns, for the unit crates of the port.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1). The
//! `regex` crate and `fancy-regex` differ from CPython's `sre` where ported patterns depend on
//! it: here `\w`, `\b`, `\d` and `\s` follow `str.isalnum()`, `str.isdecimal()` and
//! `str.isspace()` (Unicode 15.1, from py-text); IGNORECASE compares the simple lowercase of a
//! character (U+0130 is `i`, from py-case) plus `re._casefix`'s extra pairs (U+1C80 and `в`,
//! U+017F and `s`); a class under IGNORECASE is tested with the lowercase of the character only
//! when one of its members is cased (`[/\-]` is not); and `$` also matches before a final
//! newline. The matcher backtracks in sre's order (alternatives left to right, greedy repeats
//! longest first), so spans and groups are CPython's, and `finditer`, `sub` and `split` follow
//! the 3.7+ rule for empty matches.
//!
//! Syntax: literals and escapes, `.`, classes with ranges, negation and `\d \D \w \W \s \S`,
//! groups `(...)`, `(?:...)`, `(?P<name>...)`, lookarounds `(?=...)`, `(?!...)`, `(?<=...)`,
//! `(?<!...)` (fixed width behind), the quantifiers `* + ? {m} {m,} {,n} {m,n}` and their lazy
//! forms, and the anchors `^ $ \A \Z \b \B`. Positions are code point offsets. Not supported
//! (`Regex::new` refuses them): backreferences, inline flags, MULTILINE, DOTALL, VERBOSE, ASCII,
//! LOCALE. Classes over ranges outside the BMP lower each member, where sre also compares the
//! uppercase.

#![forbid(unsafe_code)]

/// `re` flags this crate supports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    pub ignore_case: bool,
}

/// No flags.
pub const NOFLAG: Flags = Flags { ignore_case: false };
/// `re.I`.
pub const IGNORECASE: Flags = Flags { ignore_case: true };

const INF: usize = usize::MAX;
const MAX_PARSE_DEPTH: usize = 128;
const MAX_CASED: char = '\u{1ffff}';
const MAX_EXEC_STEPS: usize = 10_000_000;

/// `re._casefix._EXTRA_CASES` of CPython 3.13: a lowercase character and one that matches it
/// under IGNORECASE although their lowercases differ.
#[rustfmt::skip]
const EXTRA_CASES: [(u32, u32); 56] = [
    (0x69, 0x131), (0x73, 0x17f), (0xb5, 0x3bc), (0x131, 0x69), (0x17f, 0x73), (0x345, 0x3b9),
    (0x345, 0x1fbe), (0x390, 0x1fd3), (0x3b0, 0x1fe3), (0x3b2, 0x3d0), (0x3b5, 0x3f5),
    (0x3b8, 0x3d1), (0x3b9, 0x345), (0x3b9, 0x1fbe), (0x3ba, 0x3f0), (0x3bc, 0xb5), (0x3c0, 0x3d6),
    (0x3c1, 0x3f1), (0x3c2, 0x3c3), (0x3c3, 0x3c2), (0x3c6, 0x3d5), (0x3d0, 0x3b2), (0x3d1, 0x3b8),
    (0x3d5, 0x3c6), (0x3d6, 0x3c0), (0x3f0, 0x3ba), (0x3f1, 0x3c1), (0x3f5, 0x3b5), (0x432, 0x1c80),
    (0x434, 0x1c81), (0x43e, 0x1c82), (0x441, 0x1c83), (0x442, 0x1c84), (0x442, 0x1c85),
    (0x44a, 0x1c86), (0x463, 0x1c87), (0x1c80, 0x432), (0x1c81, 0x434), (0x1c82, 0x43e),
    (0x1c83, 0x441), (0x1c84, 0x442), (0x1c84, 0x1c85), (0x1c85, 0x442), (0x1c85, 0x1c84),
    (0x1c86, 0x44a), (0x1c87, 0x463), (0x1c88, 0xa64b), (0x1e61, 0x1e9b), (0x1e9b, 0x1e61),
    (0x1fbe, 0x345), (0x1fbe, 0x3b9), (0x1fd3, 0x390), (0x1fe3, 0x3b0), (0xa64b, 0x1c88),
    (0xfb05, 0xfb06), (0xfb06, 0xfb05),
];

/// `re._casefix._EXTRA_CASES` as (lowercase, extra) pairs.
pub fn extra_cases() -> &'static [(u32, u32)] {
    &EXTRA_CASES
}

/// `_sre.unicode_tolower`: the simple lowercase mapping of CPython 3.13 (Unicode 15.1).
pub fn lower(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    if u32::from(c) == 0x130 {
        // `str.lower()` gives "i" and a combining dot; sre keeps the first character.
        return 'i';
    }
    let mut buf = [0; 4];
    let lowered = py_case::lower(c.encode_utf8(&mut buf));
    let mut chars = lowered.chars();
    match (chars.next(), chars.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// `_sre.unicode_iscased`, for pattern characters.
fn iscased(c: char) -> bool {
    lower(c) != c || c.to_uppercase().ne(std::iter::once(c))
}

fn extras(c: char) -> impl Iterator<Item = char> {
    let c = u32::from(c);
    EXTRA_CASES
        .iter()
        .filter(move |(k, _)| *k == c)
        .filter_map(|(_, v)| char::from_u32(*v))
}

/// A category of a class: `\d`, `\w`, `\s` and their negations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Category {
    Digit(bool),
    Word(bool),
    Space(bool),
}

impl Category {
    fn matches(self, c: char) -> bool {
        match self {
            Category::Digit(yes) => py_text::is_decimal(c) == yes,
            Category::Word(yes) => py_text::is_word(c) == yes,
            Category::Space(yes) => py_text::is_space(c) == yes,
        }
    }
}

/// One character position: a literal, `.`, a category or a class.
#[derive(Clone, Debug)]
struct Set {
    chars: Vec<char>,
    ranges: Vec<(char, char)>,
    categories: Vec<Category>,
    negate: bool,
    /// Test the lowercase of the character (IGNORECASE over a cased set).
    fold: bool,
}

impl Set {
    fn matches(&self, c: char) -> bool {
        let c = if self.fold { lower(c) } else { c };
        let hit = self.chars.binary_search(&c).is_ok()
            || self.ranges.iter().any(|&(a, b)| a <= c && c <= b)
            || self.categories.iter().any(|k| k.matches(c));
        hit != self.negate
    }

    /// The set as sre compiles it under `flags` (`_optimize_charset` with `fixup`).
    fn build(
        mut chars: Vec<char>,
        ranges: Vec<(char, char)>,
        categories: Vec<Category>,
        negate: bool,
        flags: Flags,
    ) -> Set {
        let cased = chars.iter().any(|&c| iscased(c))
            || ranges
                .iter()
                .any(|&(a, b)| (a..=b.min(MAX_CASED)).any(iscased));
        let fold = flags.ignore_case && cased;
        let mut out = Set {
            chars: Vec::new(),
            ranges: Vec::new(),
            categories,
            negate,
            fold,
        };
        if fold {
            for &(a, b) in &ranges {
                if a <= MAX_CASED {
                    chars.extend(a..=b.min(MAX_CASED));
                }
                if b > MAX_CASED {
                    out.ranges.push((a.max('\u{20000}'), b));
                }
            }
            for c in chars {
                let l = lower(c);
                out.chars.push(l);
                out.chars.extend(extras(l));
            }
        } else {
            out.chars = chars;
            out.ranges = ranges;
        }
        out.chars.sort_unstable();
        out.chars.dedup();
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    Begin,
    End,
    BeginText,
    EndText,
    Boundary(bool),
}

#[derive(Clone, Debug)]
enum Node {
    Set(Set),
    Seq(Vec<Node>),
    Alt(Vec<Node>),
    Group(usize, Box<Node>),
    Repeat(Box<Node>, usize, usize, bool),
    Look {
        behind: bool,
        negate: bool,
        node: Box<Node>,
        width: usize,
    },
    Assert(At),
}

impl Node {
    /// The fixed width of a lookbehind body.
    fn width(&self) -> Option<usize> {
        match self {
            Node::Set(_) => Some(1),
            Node::Seq(items) => items
                .iter()
                .try_fold(0usize, |n, i| n.checked_add(i.width()?)),
            Node::Alt(arms) => {
                let first = arms.first()?.width()?;
                arms.iter()
                    .all(|a| a.width() == Some(first))
                    .then_some(first)
            }
            Node::Group(_, inner) => inner.width(),
            Node::Repeat(inner, min, max, _) if min == max => inner.width()?.checked_mul(*min),
            Node::Repeat(..) => None,
            Node::Look { .. } | Node::Assert(_) => Some(0),
        }
    }
}

struct Parser {
    p: Vec<char>,
    i: usize,
    flags: Flags,
    groups: usize,
    names: Vec<(String, usize)>,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.p.get(self.i).copied()
    }

    fn next(&mut self) -> Result<char, String> {
        let c = self.peek().ok_or("unexpected end of pattern")?;
        self.i += 1;
        Ok(c)
    }

    fn eat(&mut self, c: char) -> bool {
        let found = self.peek() == Some(c);
        self.i += usize::from(found);
        found
    }

    fn eat_str(&mut self, s: &str) -> bool {
        let n = s.chars().count();
        let found = self
            .p
            .get(self.i..self.i + n)
            .is_some_and(|w| w.iter().copied().eq(s.chars()));
        self.i += if found { n } else { 0 };
        found
    }

    fn alt(&mut self) -> Result<Node, String> {
        let mut arms = vec![self.seq()?];
        while self.eat('|') {
            arms.push(self.seq()?);
        }
        Ok(match arms.len() {
            1 => arms.remove(0),
            _ => Node::Alt(arms),
        })
    }

    fn seq(&mut self) -> Result<Node, String> {
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            let atom = self.atom()?;
            items.push(self.quantified(atom)?);
        }
        Ok(Node::Seq(items))
    }

    fn number(&mut self) -> Option<usize> {
        let start = self.i;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.i += 1;
        }
        let digits: String = self.p[start..self.i].iter().collect();
        digits.parse().ok()
    }

    /// `{m}`, `{m,}`, `{,n}`, `{m,n}`; anything else leaves `{` a literal.
    fn braces(&mut self) -> Option<(usize, usize)> {
        let start = self.i;
        self.i += 1;
        let min = self.number();
        let bounds = if self.eat(',') {
            let max = self.number();
            (min.unwrap_or(0), max.unwrap_or(INF))
        } else {
            let n = min.unwrap_or(INF);
            (n, n)
        };
        if self.eat('}') && bounds.0 != INF {
            Some(bounds)
        } else {
            self.i = start;
            None
        }
    }

    fn quantified(&mut self, atom: Node) -> Result<Node, String> {
        let (min, max) = match self.peek() {
            Some('*') => (0, INF),
            Some('+') => (1, INF),
            Some('?') => (0, 1),
            Some('{') => match self.braces() {
                Some(bounds) => {
                    self.i -= 1;
                    bounds
                }
                None => return Ok(atom),
            },
            _ => return Ok(atom),
        };
        self.i += 1;
        if matches!(atom, Node::Assert(_) | Node::Look { .. }) {
            return Err("nothing to repeat".into());
        }
        if min > max {
            return Err("min repeat greater than max repeat".into());
        }
        let greedy = !self.eat('?');
        if matches!(self.peek(), Some('*' | '+' | '?')) {
            return Err("multiple repeat".into());
        }
        Ok(Node::Repeat(Box::new(atom), min, max, greedy))
    }

    fn literal(&self, c: char) -> Node {
        Node::Set(Set::build(
            vec![c],
            Vec::new(),
            Vec::new(),
            false,
            self.flags,
        ))
    }

    fn category(&self, k: Category) -> Node {
        Node::Set(Set::build(
            Vec::new(),
            Vec::new(),
            vec![k],
            false,
            self.flags,
        ))
    }

    fn atom(&mut self) -> Result<Node, String> {
        match self.next()? {
            '(' => self.group(),
            '[' => self.class(),
            '.' => Ok(Node::Set(Set::build(
                vec!['\n'],
                Vec::new(),
                Vec::new(),
                true,
                NOFLAG,
            ))),
            '^' => Ok(Node::Assert(At::Begin)),
            '$' => Ok(Node::Assert(At::End)),
            '\\' => self.escape(),
            c @ ('*' | '+' | '?') => Err(format!("nothing to repeat at {c}")),
            c => Ok(self.literal(c)),
        }
    }

    fn escape(&mut self) -> Result<Node, String> {
        let c = self.next()?;
        Ok(match c {
            'b' => Node::Assert(At::Boundary(true)),
            'B' => Node::Assert(At::Boundary(false)),
            'A' => Node::Assert(At::BeginText),
            'Z' => Node::Assert(At::EndText),
            _ => match escaped(c, false)? {
                Escaped::Char(c) => self.literal(c),
                Escaped::Category(k) => self.category(k),
            },
        })
    }

    fn group(&mut self) -> Result<Node, String> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err("pattern nested too deeply".into());
        }
        self.depth += 1;
        let parsed = self.group_body();
        self.depth -= 1;
        parsed
    }

    fn group_body(&mut self) -> Result<Node, String> {
        let node = if self.eat_str("?:") {
            self.alt()?
        } else if self.eat_str("?P<") {
            let start = self.i;
            while self.peek().is_some_and(|c| c != '>') {
                self.i += 1;
            }
            let name: String = self.p[start..self.i].iter().collect();
            self.next()?;
            self.groups += 1;
            let index = self.groups;
            self.names.push((name, index));
            Node::Group(index, Box::new(self.alt()?))
        } else if let Some((behind, negate)) = [("?=", false, false), ("?!", false, true)]
            .into_iter()
            .chain([("?<=", true, false), ("?<!", true, true)])
            .find_map(|(s, b, n)| self.eat_str(s).then_some((b, n)))
        {
            let node = self.alt()?;
            let width = match behind {
                true => node
                    .width()
                    .ok_or("look-behind requires fixed-width pattern")?,
                false => 0,
            };
            Node::Look {
                behind,
                negate,
                node: Box::new(node),
                width,
            }
        } else if self.peek() == Some('?') {
            return Err("unsupported group".into());
        } else {
            self.groups += 1;
            let index = self.groups;
            Node::Group(index, Box::new(self.alt()?))
        };
        match self.eat(')') {
            true => Ok(node),
            false => Err("missing ), unterminated subpattern".into()),
        }
    }

    fn class_char(&mut self) -> Result<Escaped, String> {
        match self.next()? {
            '\\' => {
                let c = self.next()?;
                escaped(c, true)
            }
            c => Ok(Escaped::Char(c)),
        }
    }

    fn class(&mut self) -> Result<Node, String> {
        let negate = self.eat('^');
        let (mut chars, mut ranges, mut categories) = (Vec::new(), Vec::new(), Vec::new());
        let mut first = true;
        loop {
            match self.peek() {
                None => return Err("unterminated character set".into()),
                Some(']') if !first => {
                    self.i += 1;
                    break;
                }
                _ => {}
            }
            first = false;
            match self.class_char()? {
                Escaped::Category(k) => categories.push(k),
                Escaped::Char(lo) => {
                    let range = self.peek() == Some('-')
                        && self.p.get(self.i + 1).is_some_and(|&c| c != ']');
                    if range {
                        self.i += 1;
                        let Escaped::Char(hi) = self.class_char()? else {
                            return Err("bad character range".into());
                        };
                        if hi < lo {
                            return Err("bad character range".into());
                        }
                        ranges.push((lo, hi));
                    } else {
                        chars.push(lo);
                    }
                }
            }
        }
        Ok(Node::Set(Set::build(
            chars, ranges, categories, negate, self.flags,
        )))
    }
}

enum Escaped {
    Char(char),
    Category(Category),
}

/// An escape after `\` (`in_class`: `\b` is a backspace).
fn escaped(c: char, in_class: bool) -> Result<Escaped, String> {
    let char_of = |n: u32| char::from_u32(n).map(Escaped::Char).ok_or("bad escape");
    Ok(match c {
        'd' => Escaped::Category(Category::Digit(true)),
        'D' => Escaped::Category(Category::Digit(false)),
        'w' => Escaped::Category(Category::Word(true)),
        'W' => Escaped::Category(Category::Word(false)),
        's' => Escaped::Category(Category::Space(true)),
        'S' => Escaped::Category(Category::Space(false)),
        'n' => char_of(10)?,
        't' => char_of(9)?,
        'r' => char_of(13)?,
        'f' => char_of(12)?,
        'v' => char_of(11)?,
        'a' => char_of(7)?,
        'b' if in_class => char_of(8)?,
        c if c.is_ascii_alphanumeric() => return Err(format!("bad escape \\{c}")),
        c => Escaped::Char(c),
    })
}

type Caps = Vec<Option<(usize, usize)>>;
type CapTrail = Vec<(usize, Option<(usize, usize)>)>;

#[derive(Clone, Copy, Debug, Default)]
struct RepState {
    count: usize,
    start_pos: usize,
}

#[derive(Clone, Debug)]
struct Program {
    insts: Vec<Inst>,
    repeats: usize,
}

#[derive(Clone, Debug)]
enum Inst {
    Set(Set),
    RepeatSet {
        set: Set,
        min: usize,
        max: usize,
        greedy: bool,
    },
    Assert(At),
    Jump(usize),
    Split(usize),
    GroupStart(usize),
    GroupEnd(usize),
    RepInit(usize),
    RepStep {
        slot: usize,
        min: usize,
        max: usize,
        greedy: bool,
        body_pc: usize,
        exit_pc: usize,
    },
    RepNext {
        slot: usize,
        min: usize,
        head_pc: usize,
    },
    Look {
        behind: bool,
        negate: bool,
        sub: Program,
        width: usize,
    },
    Accept,
}

impl Program {
    fn compile(node: &Node) -> Program {
        let mut prog = Program {
            insts: Vec::new(),
            repeats: 0,
        };
        prog.emit_node(node);
        prog.insts.push(Inst::Accept);
        prog
    }

    fn emit_node(&mut self, node: &Node) {
        match node {
            Node::Set(set) => self.insts.push(Inst::Set(set.clone())),
            Node::Seq(items) => {
                for item in items {
                    self.emit_node(item);
                }
            }
            Node::Alt(arms) => {
                let mut jumps = Vec::with_capacity(arms.len());
                for (idx, arm) in arms.iter().enumerate() {
                    let is_last = idx + 1 == arms.len();
                    let split_pc = if is_last {
                        None
                    } else {
                        let pc = self.insts.len();
                        self.insts.push(Inst::Split(0));
                        Some(pc)
                    };
                    self.emit_node(arm);
                    if !is_last {
                        jumps.push(self.insts.len());
                        self.insts.push(Inst::Jump(0));
                    }
                    if let Some(pc) = split_pc {
                        let next_arm = self.insts.len();
                        self.insts[pc] = Inst::Split(next_arm);
                    }
                }
                let end_pc = self.insts.len();
                for j in jumps {
                    self.insts[j] = Inst::Jump(end_pc);
                }
            }
            &Node::Group(index, ref inner) => {
                self.insts.push(Inst::GroupStart(index));
                self.emit_node(inner);
                self.insts.push(Inst::GroupEnd(index));
            }
            &Node::Repeat(ref inner, min, max, greedy) => {
                let unwrapped = match &**inner {
                    Node::Seq(items) if items.len() == 1 => &items[0],
                    other => other,
                };
                if let Node::Set(set) = unwrapped {
                    self.insts.push(Inst::RepeatSet {
                        set: set.clone(),
                        min,
                        max,
                        greedy,
                    });
                    return;
                }
                let slot = self.repeats;
                self.repeats += 1;
                self.insts.push(Inst::RepInit(slot));
                let head_pc = self.insts.len();
                self.insts.push(Inst::RepStep {
                    slot,
                    min,
                    max,
                    greedy,
                    body_pc: head_pc + 1,
                    exit_pc: 0,
                });
                self.emit_node(inner);
                self.insts.push(Inst::RepNext { slot, min, head_pc });
                let exit_pc = self.insts.len();
                self.insts[head_pc] = Inst::RepStep {
                    slot,
                    min,
                    max,
                    greedy,
                    body_pc: head_pc + 1,
                    exit_pc,
                };
            }
            &Node::Look {
                behind,
                negate,
                ref node,
                width,
            } => {
                let sub = Program::compile(node);
                self.insts.push(Inst::Look {
                    behind,
                    negate,
                    sub,
                    width,
                });
            }
            &Node::Assert(a) => self.insts.push(Inst::Assert(a)),
        }
    }
}

fn at(a: At, t: &[char], pos: usize) -> bool {
    match a {
        At::Begin | At::BeginText => pos == 0,
        At::End => pos == t.len() || (pos + 1 == t.len() && t[pos] == '\n'),
        At::EndText => pos == t.len(),
        At::Boundary(want) => {
            // sre: never at a boundary in an empty string.
            if t.is_empty() {
                return false;
            }
            let before = pos > 0 && py_text::is_word(t[pos - 1]);
            let after = pos < t.len() && py_text::is_word(t[pos]);
            (before != after) == want
        }
    }
}

#[derive(Clone, Copy)]
enum EndRule {
    Any,
    Exact(usize),
    Match {
        start: usize,
        full: bool,
        advance: bool,
    },
}

enum Choice {
    Branch {
        pc: usize,
        pos: usize,
        cap_len: usize,
        grp_len: usize,
        rep_len: usize,
    },
    RepMore {
        slot: usize,
        body_pc: usize,
        pos: usize,
        cap_len: usize,
        grp_len: usize,
        rep_len: usize,
    },
    SetStep {
        pc: usize,
        pos: usize,
        end: usize,
        down: bool,
        cap_len: usize,
        grp_len: usize,
        rep_len: usize,
    },
}

fn unwind_caps(caps: &mut Caps, cap_trail: &mut CapTrail, target: usize) {
    while cap_trail.len() > target {
        if let Some((idx, old)) = cap_trail.pop() {
            caps[idx] = old;
        }
    }
}

fn unwind_usize(values: &mut [usize], trail: &mut Vec<(usize, usize)>, target: usize) {
    while trail.len() > target {
        if let Some((idx, old)) = trail.pop() {
            values[idx] = old;
        }
    }
}

fn unwind_reps(reps: &mut [RepState], trail: &mut Vec<(usize, RepState)>, target: usize) {
    while trail.len() > target {
        if let Some((idx, old)) = trail.pop() {
            reps[idx] = old;
        }
    }
}

/// Iterative backtracking VM with heap-allocated choice and undo stacks: O(1) OS stack
/// regardless of input length or repetition depth, preserving exact CPython `sre` order.
fn exec(
    prog: &Program,
    t: &[char],
    start: usize,
    rule: EndRule,
    caps: &mut Caps,
    cap_trail: &mut CapTrail,
) -> Option<usize> {
    let entry_cap_len = cap_trail.len();
    let mut grp_starts = vec![0usize; caps.len()];
    let mut grp_trail: Vec<(usize, usize)> = Vec::new();
    let mut reps = vec![RepState::default(); prog.repeats];
    let mut rep_trail: Vec<(usize, RepState)> = Vec::new();
    let mut choices: Vec<Choice> = Vec::new();

    let mut pc = 0usize;
    let mut pos = start;
    let mut steps = 0usize;
    let mut dead: Option<std::collections::HashSet<(usize, usize, usize)>> = None;

    loop {
        steps += 1;
        if steps > MAX_EXEC_STEPS {
            unwind_caps(caps, cap_trail, entry_cap_len);
            return None;
        }
        let memo_key = if steps > 4096 {
            if prog.repeats == 0 {
                Some((pc, pos, 0))
            } else if prog.repeats == 1 {
                match prog.insts[pc] {
                    Inst::RepStep {
                        slot: 0,
                        min,
                        max: INF,
                        ..
                    } => Some((pc, pos, reps[0].count.min(min))),
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        };
        if memo_key.is_some_and(|key| !dead.get_or_insert_with(Default::default).insert(key)) {
            let Some(choice) = choices.pop() else {
                unwind_caps(caps, cap_trail, entry_cap_len);
                return None;
            };
            match choice {
                Choice::Branch {
                    pc: next_pc,
                    pos: next_pos,
                    cap_len,
                    grp_len,
                    rep_len,
                } => {
                    unwind_caps(caps, cap_trail, cap_len);
                    unwind_usize(&mut grp_starts, &mut grp_trail, grp_len);
                    unwind_reps(&mut reps, &mut rep_trail, rep_len);
                    pc = next_pc;
                    pos = next_pos;
                }
                Choice::RepMore {
                    slot,
                    body_pc,
                    pos: next_pos,
                    cap_len,
                    grp_len,
                    rep_len,
                } => {
                    unwind_caps(caps, cap_trail, cap_len);
                    unwind_usize(&mut grp_starts, &mut grp_trail, grp_len);
                    unwind_reps(&mut reps, &mut rep_trail, rep_len);
                    let st = reps[slot];
                    rep_trail.push((slot, st));
                    reps[slot] = RepState {
                        count: st.count,
                        start_pos: next_pos,
                    };
                    pc = body_pc;
                    pos = next_pos;
                }
                Choice::SetStep {
                    pc: next_pc,
                    pos: next_pos,
                    end,
                    down,
                    cap_len,
                    grp_len,
                    rep_len,
                } => {
                    unwind_caps(caps, cap_trail, cap_len);
                    unwind_usize(&mut grp_starts, &mut grp_trail, grp_len);
                    unwind_reps(&mut reps, &mut rep_trail, rep_len);
                    if down && next_pos > end {
                        choices.push(Choice::SetStep {
                            pc: next_pc,
                            pos: next_pos - 1,
                            end,
                            down: true,
                            cap_len,
                            grp_len,
                            rep_len,
                        });
                    } else if !down && next_pos < end {
                        choices.push(Choice::SetStep {
                            pc: next_pc,
                            pos: next_pos + 1,
                            end,
                            down: false,
                            cap_len,
                            grp_len,
                            rep_len,
                        });
                    }
                    pc = next_pc;
                    pos = next_pos;
                }
            }
            continue;
        }

        let matched = match &prog.insts[pc] {
            Inst::Set(set) => {
                if pos < t.len() && set.matches(t[pos]) {
                    pos += 1;
                    pc += 1;
                    true
                } else {
                    false
                }
            }
            &Inst::RepeatSet {
                ref set,
                min,
                max,
                greedy,
            } => {
                let mut n = 0usize;
                while n < max && pos + n < t.len() && set.matches(t[pos + n]) {
                    n += 1;
                }
                if n < min {
                    false
                } else {
                    let next_pc = pc + 1;
                    if greedy {
                        if n > min {
                            choices.push(Choice::SetStep {
                                pc: next_pc,
                                pos: pos + n - 1,
                                end: pos + min,
                                down: true,
                                cap_len: cap_trail.len(),
                                grp_len: grp_trail.len(),
                                rep_len: rep_trail.len(),
                            });
                        }
                        pos += n;
                    } else {
                        if n > min {
                            choices.push(Choice::SetStep {
                                pc: next_pc,
                                pos: pos + min + 1,
                                end: pos + n,
                                down: false,
                                cap_len: cap_trail.len(),
                                grp_len: grp_trail.len(),
                                rep_len: rep_trail.len(),
                            });
                        }
                        pos += min;
                    }
                    pc = next_pc;
                    true
                }
            }
            &Inst::Assert(a) => {
                if at(a, t, pos) {
                    pc += 1;
                    true
                } else {
                    false
                }
            }
            &Inst::Jump(target) => {
                pc = target;
                true
            }
            &Inst::Split(alt_pc) => {
                choices.push(Choice::Branch {
                    pc: alt_pc,
                    pos,
                    cap_len: cap_trail.len(),
                    grp_len: grp_trail.len(),
                    rep_len: rep_trail.len(),
                });
                pc += 1;
                true
            }
            &Inst::GroupStart(index) => {
                grp_trail.push((index, grp_starts[index]));
                grp_starts[index] = pos;
                pc += 1;
                true
            }
            &Inst::GroupEnd(index) => {
                cap_trail.push((index, caps[index]));
                caps[index] = Some((grp_starts[index], pos));
                pc += 1;
                true
            }
            &Inst::RepInit(slot) => {
                rep_trail.push((slot, reps[slot]));
                reps[slot] = RepState {
                    count: 0,
                    start_pos: pos,
                };
                pc += 1;
                true
            }
            &Inst::RepStep {
                slot,
                min,
                max,
                greedy,
                body_pc,
                exit_pc,
            } => {
                let st = reps[slot];
                let can_more = st.count < max;
                let can_exit = st.count >= min;
                if greedy {
                    if can_more {
                        if can_exit {
                            choices.push(Choice::Branch {
                                pc: exit_pc,
                                pos,
                                cap_len: cap_trail.len(),
                                grp_len: grp_trail.len(),
                                rep_len: rep_trail.len(),
                            });
                        }
                        rep_trail.push((slot, st));
                        reps[slot] = RepState {
                            count: st.count,
                            start_pos: pos,
                        };
                        pc = body_pc;
                        true
                    } else if can_exit {
                        pc = exit_pc;
                        true
                    } else {
                        false
                    }
                } else if can_exit {
                    if can_more {
                        choices.push(Choice::RepMore {
                            slot,
                            body_pc,
                            pos,
                            cap_len: cap_trail.len(),
                            grp_len: grp_trail.len(),
                            rep_len: rep_trail.len(),
                        });
                    }
                    pc = exit_pc;
                    true
                } else if can_more {
                    rep_trail.push((slot, st));
                    reps[slot] = RepState {
                        count: st.count,
                        start_pos: pos,
                    };
                    pc = body_pc;
                    true
                } else {
                    false
                }
            }
            &Inst::RepNext { slot, min, head_pc } => {
                let st = reps[slot];
                // An empty iteration past the minimum ends the repeat.
                if pos == st.start_pos && st.count >= min {
                    false
                } else {
                    rep_trail.push((slot, st));
                    reps[slot] = RepState {
                        count: st.count + 1,
                        start_pos: st.start_pos,
                    };
                    pc = head_pc;
                    true
                }
            }
            &Inst::Look {
                behind,
                negate,
                ref sub,
                width,
            } => {
                let saved_cap_len = cap_trail.len();
                let hit = match behind {
                    true => {
                        pos >= width
                            && exec(sub, t, pos - width, EndRule::Exact(pos), caps, cap_trail)
                                .is_some()
                    }
                    false => exec(sub, t, pos, EndRule::Any, caps, cap_trail).is_some(),
                };
                if hit == negate {
                    unwind_caps(caps, cap_trail, saved_cap_len);
                    false
                } else {
                    if negate {
                        unwind_caps(caps, cap_trail, saved_cap_len);
                    }
                    pc += 1;
                    true
                }
            }
            Inst::Accept => {
                let ok = match rule {
                    EndRule::Any => true,
                    EndRule::Exact(want) => pos == want,
                    EndRule::Match {
                        start,
                        full,
                        advance,
                    } => !((full && pos != t.len()) || (advance && pos == start)),
                };
                if ok {
                    return Some(pos);
                }
                false
            }
        };

        if matched {
            continue;
        }

        let Some(choice) = choices.pop() else {
            unwind_caps(caps, cap_trail, entry_cap_len);
            return None;
        };
        match choice {
            Choice::Branch {
                pc: next_pc,
                pos: next_pos,
                cap_len,
                grp_len,
                rep_len,
            } => {
                unwind_caps(caps, cap_trail, cap_len);
                unwind_usize(&mut grp_starts, &mut grp_trail, grp_len);
                unwind_reps(&mut reps, &mut rep_trail, rep_len);
                pc = next_pc;
                pos = next_pos;
            }
            Choice::RepMore {
                slot,
                body_pc,
                pos: next_pos,
                cap_len,
                grp_len,
                rep_len,
            } => {
                unwind_caps(caps, cap_trail, cap_len);
                unwind_usize(&mut grp_starts, &mut grp_trail, grp_len);
                unwind_reps(&mut reps, &mut rep_trail, rep_len);
                let st = reps[slot];
                rep_trail.push((slot, st));
                reps[slot] = RepState {
                    count: st.count,
                    start_pos: next_pos,
                };
                pc = body_pc;
                pos = next_pos;
            }
            Choice::SetStep {
                pc: next_pc,
                pos: next_pos,
                end,
                down,
                cap_len,
                grp_len,
                rep_len,
            } => {
                unwind_caps(caps, cap_trail, cap_len);
                unwind_usize(&mut grp_starts, &mut grp_trail, grp_len);
                unwind_reps(&mut reps, &mut rep_trail, rep_len);
                if down && next_pos > end {
                    choices.push(Choice::SetStep {
                        pc: next_pc,
                        pos: next_pos - 1,
                        end,
                        down: true,
                        cap_len,
                        grp_len,
                        rep_len,
                    });
                } else if !down && next_pos < end {
                    choices.push(Choice::SetStep {
                        pc: next_pc,
                        pos: next_pos + 1,
                        end,
                        down: false,
                        cap_len,
                        grp_len,
                        rep_len,
                    });
                }
                pc = next_pc;
                pos = next_pos;
            }
        }
    }
}

/// A compiled pattern.
#[derive(Clone, Debug)]
pub struct Regex {
    prog: Program,
    groups: usize,
    names: Vec<(String, usize)>,
}

/// A match: code point offsets and the groups' texts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    spans: Vec<Option<(usize, usize)>>,
    texts: Vec<Option<String>>,
    names: Vec<(String, usize)>,
}

impl Match {
    /// `m.start()`.
    pub fn start(&self) -> usize {
        self.spans[0].map_or(0, |s| s.0)
    }

    /// `m.end()`.
    pub fn end(&self) -> usize {
        self.spans[0].map_or(0, |s| s.1)
    }

    /// `m[0]`.
    pub fn as_str(&self) -> &str {
        self.texts[0].as_deref().unwrap_or("")
    }

    /// `m[i]` (`None` for a group that did not take part).
    pub fn group(&self, i: usize) -> Option<&str> {
        self.texts.get(i)?.as_deref()
    }

    /// `m.span(i)`.
    pub fn span(&self, i: usize) -> Option<(usize, usize)> {
        *self.spans.get(i)?
    }

    /// `m.group(name)`.
    pub fn name(&self, name: &str) -> Option<&str> {
        let (_, i) = self.names.iter().find(|(n, _)| n == name)?;
        self.group(*i)
    }
}

impl Regex {
    /// `re.compile(pattern, flags)`.
    pub fn new(pattern: &str, flags: Flags) -> Result<Regex, String> {
        let mut parser = Parser {
            p: pattern.chars().collect(),
            i: 0,
            flags,
            groups: 0,
            names: Vec::new(),
            depth: 0,
        };
        let root = parser.alt()?;
        if parser.i != parser.p.len() {
            return Err("unbalanced parenthesis".into());
        }
        let prog = Program::compile(&root);
        Ok(Regex {
            prog,
            groups: parser.groups,
            names: parser.names,
        })
    }

    /// A match that starts at `start`; `full` requires it to end at the end of `t`, and
    /// `advance` refuses an empty one.
    fn at(&self, t: &[char], start: usize, full: bool, advance: bool) -> Option<Match> {
        let mut spans: Caps = vec![None; self.groups + 1];
        let mut cap_trail: CapTrail = Vec::new();
        let end = exec(
            &self.prog,
            t,
            start,
            EndRule::Match {
                start,
                full,
                advance,
            },
            &mut spans,
            &mut cap_trail,
        )?;
        spans[0] = Some((start, end));
        let texts = spans
            .iter()
            .map(|s| s.map(|(a, b)| t[a..b].iter().collect()))
            .collect();
        Some(Match {
            spans,
            texts,
            names: self.names.clone(),
        })
    }

    /// The first match at or after `from` (`advance`: not an empty one at `from`).
    pub fn search_from(&self, t: &[char], from: usize, advance: bool) -> Option<Match> {
        (from..=t.len()).find_map(|start| self.at(t, start, false, advance && start == from))
    }

    /// `pattern.search(text)`.
    pub fn search(&self, text: &str) -> Option<Match> {
        let t: Vec<char> = text.chars().collect();
        self.search_from(&t, 0, false)
    }

    /// `pattern.match(text)`.
    pub fn match_start(&self, text: &str) -> Option<Match> {
        let t: Vec<char> = text.chars().collect();
        self.at(&t, 0, false, false)
    }

    /// `pattern.fullmatch(text)`.
    pub fn fullmatch(&self, text: &str) -> Option<Match> {
        let t: Vec<char> = text.chars().collect();
        self.at(&t, 0, true, false)
    }

    /// `pattern.finditer(text)`.
    pub fn find_iter(&self, text: &str) -> Vec<Match> {
        let t: Vec<char> = text.chars().collect();
        let (mut out, mut pos, mut advance) = (Vec::new(), 0, false);
        while pos <= t.len() {
            let Some(found) = self.search_from(&t, pos, advance) else {
                break;
            };
            advance = found.end() == found.start();
            pos = found.end();
            out.push(found);
        }
        out
    }

    /// `pattern.findall(text)` of a pattern without groups or with one group.
    pub fn findall(&self, text: &str) -> Vec<String> {
        let group = usize::from(self.groups == 1);
        let found = self.find_iter(text);
        found
            .iter()
            .map(|m| m.group(group).unwrap_or("").to_string())
            .collect()
    }

    /// `pattern.sub(repl, text)` with a function.
    pub fn replace_all(&self, text: &str, mut repl: impl FnMut(&Match) -> String) -> String {
        let t: Vec<char> = text.chars().collect();
        let (mut out, mut last) = (String::with_capacity(text.len()), 0);
        for found in self.find_iter(text) {
            out.extend(&t[last..found.start()]);
            out.push_str(&repl(&found));
            last = found.end();
        }
        out.extend(&t[last..]);
        out
    }

    /// `pattern.sub(repl, text)` with a replacement without escapes or group references.
    pub fn sub(&self, text: &str, repl: &str) -> String {
        self.replace_all(text, |_| repl.to_string())
    }

    /// `pattern.split(text)` of a pattern without groups.
    pub fn split(&self, text: &str) -> Vec<String> {
        let t: Vec<char> = text.chars().collect();
        let (mut out, mut last) = (Vec::new(), 0);
        for found in self.find_iter(text) {
            out.push(t[last..found.start()].iter().collect());
            last = found.end();
        }
        out.push(t[last..].iter().collect());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_repeats_do_not_overflow_the_os_stack() {
        // Each of these uses a non-Set inner node (Seq, Group, Alt), which previously
        // recursed on the OS stack once per iteration and overflowed on long inputs.
        let pairs = "ab".repeat(25_000);
        let re_seq = Regex::new("(?:ab)+", NOFLAG).expect("compile");
        let m = re_seq.fullmatch(&pairs).expect("match");
        assert_eq!(m.start(), 0);
        assert_eq!(m.end(), 50_000);

        let re_grp = Regex::new("(ab)+", NOFLAG).expect("compile");
        let m = re_grp.fullmatch(&pairs).expect("match");
        assert_eq!(m.span(1), Some((49_998, 50_000)));
        assert_eq!(m.group(1), Some("ab"));

        let re_lazy = Regex::new("(?:ab)+?ab$", NOFLAG).expect("compile");
        let m = re_lazy.fullmatch(&pairs).expect("match");
        assert_eq!(m.end(), 50_000);

        let mut alt_input = "a".repeat(25_000);
        alt_input.push('c');
        let re_alt = Regex::new("(?:a|b)*c", NOFLAG).expect("compile");
        let m = re_alt.fullmatch(&alt_input).expect("match");
        assert_eq!(m.end(), 25_001);

        // Backtracking all the way back from a long greedy group repeat must stay O(1) stack.
        let mut back = "ab".repeat(15_000);
        back.push('x');
        let re_back = Regex::new("(ab)+abx", NOFLAG).expect("compile");
        let m = re_back.fullmatch(&back).expect("match");
        assert_eq!(m.span(1), Some((29_996, 29_998)));
    }

    #[test]
    fn repeat_capture_restoration_and_zero_width_termination() {
        let re = Regex::new("(a?){2,5}", NOFLAG).expect("compile");
        let m = re.match_start("a").expect("match");
        assert_eq!(m.span(0), Some((0, 1)));
        assert_eq!(m.span(1), Some((1, 1)));

        let re_empty = Regex::new("(?:|a)*", NOFLAG).expect("compile");
        let m = re_empty.match_start("aaa").expect("match");
        assert_eq!(m.span(0), Some((0, 3)));

        let re_keep = Regex::new("(?:(a)|b)*", NOFLAG).expect("compile");
        let m = re_keep.fullmatch("ab").expect("match");
        assert_eq!(m.span(1), Some((0, 1)));

        let re_look = Regex::new("(?=(a+))a+b", NOFLAG).expect("compile");
        let m = re_look.fullmatch("aaab").expect("match");
        assert_eq!(m.group(1), Some("aaa"));

        let re_neg = Regex::new("(?!(a))b", NOFLAG).expect("compile");
        let m = re_neg.fullmatch("b").expect("match");
        assert_eq!(m.group(1), None);
    }

    #[test]
    fn deeply_nested_groups_are_rejected_without_stack_overflow() {
        let deep = format!("{}{}", "(".repeat(200), ")".repeat(200));
        let err = Regex::new(&deep, NOFLAG).expect_err("deep nesting rejected");
        assert!(err.contains("nested too deeply"), "{err}");
    }
}
