//! CPython 3.13.9 `html.parser.HTMLParser` (`convert_charrefs=True`) and `html.unescape`, for the
//! unit crates of the port.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1).
//! [`feed`] reports the start tags, end tags and data one `feed()` passes to the handlers, without
//! `close()`: text that may hold a cut reference, an unfinished tag and the content of an unclosed
//! `<script>`, `<style>`, `<textarea>` or `<title>` stay buffered and are never reported. Data of
//! `<script>`/`<style>` is raw, other data unescaped. Positions are code points, as the regexes
//! of html.parser see them; tag names are lowered with `str.lower()`. Comments, declarations and
//! processing instructions are dropped, as the default handlers do. The named references and the
//! invalid numeric ones (`tables/`) are generated from CPython by `make_tables.py`.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::LazyLock;

use py_case::lower;
use py_text::PyInt;

/// The `ValueError` of `int()` on a decimal reference over 4300 digits: its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntError(pub String);

/// The handler methods of an `HTMLParser` subclass.
pub trait Handler {
    fn start(&mut self, tag: &str);
    fn end(&mut self, tag: &str);
    fn data(&mut self, text: String);
}

/// A table of `make_tables.py`: `<key>\t<hex code points>` per line; the first row of a key wins
/// (charrefs.txt lists a replaced code point before a dropped one).
fn table(text: &'static str, hex_keys: bool) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (key, value) in text.lines().filter_map(|line| line.split_once('\t')) {
        let value = value
            .split(' ')
            .filter_map(|hex| char::from_u32(u32::from_str_radix(hex, 16).ok()?))
            .collect();
        let key = match hex_keys {
            true => u32::from_str_radix(key, 16)
                .ok()
                .and_then(char::from_u32)
                .map(String::from),
            false => Some(key.to_string()),
        };
        if let Some(key) = key {
            out.entry(key).or_insert(value);
        }
    }
    out
}

fn int(digits: &str) -> Result<PyInt, IntError> {
    py_text::parse_int(digits).map_err(|e| IntError(e.int_message(digits)))
}

static HTML5: LazyLock<HashMap<String, String>> =
    LazyLock::new(|| table(include_str!("../tables/html5.txt"), false));
static CHARREFS: LazyLock<HashMap<String, String>> =
    LazyLock::new(|| table(include_str!("../tables/charrefs.txt"), true));

/// `[\t\n\r\f ]`.
fn space(c: char) -> bool {
    matches!(c as u32, 9 | 10 | 12 | 13 | 32)
}

/// `[\t\n\r\f />]`: where a tag or attribute name ends.
fn name_end(c: char) -> bool {
    space(c) || c == '/' || c == '>'
}

/// `html.unescape(text)`.
pub fn unescape(text: &str) -> Result<String, IntError> {
    unescape_chars(&text.chars().collect::<Vec<_>>())
}

fn unescape_chars(s: &[char]) -> Result<String, IntError> {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == '&'
            && let Some((text, end)) = charref(s, i + 1)?
        {
            out.push_str(&text);
            i = end;
            continue;
        }
        out.push(s[i]);
        i += 1;
    }
    Ok(out)
}

fn run_end(s: &[char], from: usize, f: impl Fn(char) -> bool) -> usize {
    from + s
        .get(from..)
        .map_or(0, |rest| rest.iter().take_while(|c| f(**c)).count())
}

/// One match of `_charref` after its `&`: the replacement and the end.
fn charref(s: &[char], p: usize) -> Result<Option<(String, usize)>, IntError> {
    let semicolon = |e: usize| e + usize::from(s.get(e) == Some(&';'));
    if s.get(p) == Some(&'#') {
        let e = run_end(s, p + 1, |c| c.is_ascii_digit());
        if e > p + 1 {
            let digits: String = s[p + 1..e].iter().collect();
            let num = match int(&digits)? {
                PyInt::Small(n) => u64::try_from(n).unwrap_or(u64::MAX),
                PyInt::Big(_) => u64::MAX,
            };
            return Ok(Some((numeric(num), semicolon(e))));
        }
        let e = run_end(s, p + 2, |c| c.is_ascii_hexdigit());
        if matches!(s.get(p + 1), Some('x' | 'X')) && e > p + 2 {
            let num = s[p + 2..e].iter().fold(0u64, |n, c| {
                n.saturating_mul(16)
                    .saturating_add(u64::from(c.to_digit(16).unwrap_or(0)))
            });
            return Ok(Some((numeric(num), semicolon(e))));
        }
        return Ok(None);
    }
    // [^\t\n\f <&#;]{1,32}: no carriage return in this class.
    let e = p + s.get(p..).map_or(0, |rest| {
        rest.iter()
            .take(32)
            .take_while(|c| !matches!(**c as u32, 9 | 10 | 12 | 32 | 0x3C | 0x26 | 0x23 | 0x3B))
            .count()
    });
    if e == p {
        return Ok(None);
    }
    let end = semicolon(e);
    let name: Vec<char> = s[p..end].to_vec();
    let text: String = name.iter().collect();
    if let Some(value) = HTML5.get(&text) {
        return Ok(Some((value.clone(), end)));
    }
    for x in (2..name.len()).rev() {
        let prefix: String = name[..x].iter().collect();
        if let Some(value) = HTML5.get(&prefix) {
            return Ok(Some((
                value.clone() + &name[x..].iter().collect::<String>(),
                end,
            )));
        }
    }
    Ok(Some((format!("&{text}"), end)))
}

/// A numeric character reference: the invalid ones replaced or dropped, as html.unescape does.
fn numeric(num: u64) -> String {
    match u32::try_from(num).ok().and_then(char::from_u32) {
        None => '\u{FFFD}'.to_string(),
        Some(c) => CHARREFS
            .get(&c.to_string())
            .cloned()
            .unwrap_or_else(|| c.to_string()),
    }
}

struct Parser<'h, H: Handler> {
    s: Vec<char>,
    /// The CDATA or RCDATA element whose end tag the parser waits for.
    cdata: Option<String>,
    escapable: bool,
    handler: &'h mut H,
}

/// One `feed(text)` of a fresh parser, reported to `handler`.
pub fn feed(text: &str, handler: &mut impl Handler) -> Result<(), IntError> {
    Parser {
        s: text.chars().collect(),
        cdata: None,
        escapable: true,
        handler,
    }
    .goahead()
}

impl<H: Handler> Parser<'_, H> {
    fn starts(&self, i: usize, pattern: &str) -> bool {
        pattern
            .chars()
            .enumerate()
            .all(|(k, c)| self.s.get(i + k) == Some(&c))
    }

    fn find(&self, pattern: &str, from: usize) -> Option<usize> {
        (from..self.s.len()).find(|&i| self.starts(i, pattern))
    }

    fn text(&self, from: usize, to: usize) -> String {
        self.s[from..to].iter().collect()
    }

    fn data(&mut self, text: String) {
        self.handler.data(text);
    }

    fn start(&mut self, tag: &str) {
        self.handler.start(tag);
    }

    fn end(&mut self, tag: &str) {
        self.handler.end(tag);
    }

    /// `goahead(0)`.
    fn goahead(&mut self) -> Result<(), IntError> {
        let n = self.s.len();
        let mut i = 0;
        while i < n {
            let j = match &self.cdata {
                None => match self.find("<", i) {
                    Some(j) => j,
                    None => {
                        // A reference that may be cut at the end waits for more text.
                        let from = i.max(n.saturating_sub(34));
                        let amp = (from..n).rev().find(|&k| self.s[k] == '&');
                        if amp.is_some_and(|a| !self.s[a..].iter().any(|c| space(*c) || *c == ';'))
                        {
                            break;
                        }
                        n
                    }
                },
                Some(tag) => match self.cdata_end(i, tag) {
                    Some(j) => j,
                    None => break,
                },
            };
            if i < j {
                let text = match self.escapable {
                    true => unescape_chars(&self.s[i..j])?,
                    false => self.text(i, j),
                };
                self.data(text);
            }
            i = j;
            if i == n {
                break;
            }
            let next = if self.starts(i, "<")
                && self.s.get(i + 1).is_some_and(char::is_ascii_alphabetic)
            {
                self.parse_starttag(i)?
            } else if self.starts(i, "</") {
                self.parse_endtag(i)
            } else if self.starts(i, "<!--") {
                self.parse_comment(i)
            } else if self.starts(i, "<?") {
                self.find(">", i + 2).map(|p| p + 1)
            } else if self.starts(i, "<!") {
                self.parse_declaration(i)
            } else if i + 1 < n {
                self.data("<".to_string());
                Some(i + 1)
            } else {
                break;
            };
            match next {
                Some(k) => i = k,
                None => break,
            }
        }
        Ok(())
    }

    /// `</tag(?=[\t\n\r\f />])`, ASCII letters in any case.
    fn cdata_end(&self, from: usize, tag: &str) -> Option<usize> {
        let tag: Vec<char> = tag.chars().collect();
        (from..self.s.len()).find(|&i| {
            self.starts(i, "</")
                && tag.iter().enumerate().all(|(k, c)| {
                    self.s
                        .get(i + 2 + k)
                        .is_some_and(|d| d.eq_ignore_ascii_case(c))
                })
                && self.s.get(i + 2 + tag.len()).is_some_and(|c| name_end(*c))
        })
    }

    /// `(?:[\t\n\r\f ]|/(?!>))*`.
    fn skip_spaces(&self, mut k: usize) -> usize {
        while let Some(&c) = self.s.get(k) {
            if !(space(c) || (c == '/' && self.s.get(k + 1) != Some(&'>'))) {
                break;
            }
            k += 1;
        }
        k
    }

    /// `[\t\n\r\f ]*=[\t\n\r\f ]*` and a value: its end and where the value starts.
    fn value(&self, k: usize) -> Option<(usize, usize)> {
        let k = run_end(&self.s, k, space);
        if self.s.get(k) != Some(&'=') {
            return None;
        }
        let k = run_end(&self.s, k + 1, space);
        match self.s.get(k) {
            Some(&quote) if quote == '\'' || quote == '"' => self
                .find(&quote.to_string(), k + 1)
                .map(|close| (close + 1, k)),
            _ => Some((run_end(&self.s, k, |c| !(space(c) || c == '>')), k)),
        }
    }

    /// Whether an attribute name may start at `k` (the look-behind and first character).
    fn attribute_at(&self, k: usize) -> bool {
        let before = self.s[k - 1];
        (space(before) || matches!(before, '\'' | '"' | '/'))
            && self.s.get(k).is_some_and(|c| !name_end(*c))
    }

    /// `locatetagend.match(rawdata, p)`: the end of the tag that starts with a letter at `p`.
    fn locatetagend(&self, p: usize) -> usize {
        let slash_or_space = |c: char| space(c) || c == '/';
        let mut k = run_end(
            &self.s,
            run_end(&self.s, p + 1, |c| !name_end(c)),
            slash_or_space,
        );
        while self.attribute_at(k) {
            k = run_end(&self.s, k + 1, |c| !(name_end(c) || c == '='));
            k = self.value(k).map_or(k, |(end, _)| end);
            k = run_end(&self.s, k, slash_or_space);
        }
        k + usize::from(self.s.get(k) == Some(&'>'))
    }

    /// The tag name that starts with a letter at `p`, lowered.
    fn tag(&self, p: usize) -> (String, usize) {
        let end = run_end(&self.s, p + 1, |c| !name_end(c));
        (lower(&self.text(p, end)), end)
    }

    fn parse_starttag(&mut self, i: usize) -> Result<Option<usize>, IntError> {
        let endpos = self.locatetagend(i + 1);
        if self.s[endpos - 1] != '>' {
            return Ok(None);
        }
        let (tag, tag_end) = self.tag(i + 1);
        let mut k = self.skip_spaces(tag_end);
        // attrfind_tolerant; a value is unescaped, which raises on a decimal reference over 4300 digits.
        while k < endpos && self.attribute_at(k) {
            let mut end = run_end(&self.s, k + 1, |c| !(name_end(c) || c == '='));
            if let Some((value_end, start)) = self.value(end) {
                let mut value = &self.s[start..value_end];
                if value.len() >= 2
                    && matches!(value[0], '\'' | '"')
                    && value[value.len() - 1] == value[0]
                {
                    value = &value[1..value.len() - 1];
                }
                for amp in
                    (0..value.len()).filter(|&a| value[a] == '&' && value.get(a + 1) == Some(&'#'))
                {
                    let e = run_end(value, amp + 2, |c| c.is_ascii_digit());
                    if e > amp + 2 {
                        int(&value[amp + 2..e].iter().collect::<String>())?;
                    }
                }
                end = value_end;
            }
            k = self.skip_spaces(end);
        }
        let rest = self.text(k, endpos);
        match py_text::strip(&rest) {
            ">" => {
                self.start(&tag);
                if tag == "script" || tag == "style" || tag == "textarea" || tag == "title" {
                    self.escapable = tag == "textarea" || tag == "title";
                    self.cdata = Some(tag);
                }
            }
            "/>" => {
                self.start(&tag);
                self.end(&tag);
            }
            _ => self.data(self.text(i, endpos)),
        }
        Ok(Some(endpos))
    }

    fn parse_endtag(&mut self, i: usize) -> Option<usize> {
        let close = self.find(">", i + 2)?;
        if !self.s.get(i + 2).is_some_and(char::is_ascii_alphabetic) {
            // `</>` is dropped; anything else up to `>` is a bogus comment.
            return Some(if close == i + 2 { i + 3 } else { close + 1 });
        }
        let j = self.locatetagend(i + 2);
        if self.s[j - 1] != '>' {
            return None;
        }
        let (tag, _) = self.tag(i + 2);
        self.end(&tag);
        self.cdata = None;
        self.escapable = true;
        Some(j)
    }

    fn parse_comment(&self, i: usize) -> Option<usize> {
        let close = (i + 4..self.s.len()).find_map(|p| match () {
            _ if self.starts(p, "-->") => Some(p + 3),
            _ if self.starts(p, "--!>") => Some(p + 4),
            _ => None,
        });
        close.or_else(|| match () {
            _ if self.starts(i + 4, "->") => Some(i + 6),
            _ if self.starts(i + 4, ">") => Some(i + 5),
            _ => None,
        })
    }

    fn parse_declaration(&self, i: usize) -> Option<usize> {
        if self.starts(i, "<![CDATA[") {
            return self.find("]]>", i + 9).map(|p| p + 3);
        }
        let doctype = "<!doctype".chars().enumerate().all(|(k, c)| {
            self.s
                .get(i + k)
                .is_some_and(|d| d.eq_ignore_ascii_case(&c))
        });
        let from = if doctype { i + 9 } else { i + 2 };
        self.find(">", from).map(|p| p + 1)
    }
}
