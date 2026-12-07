//! `xml.etree.ElementTree.fromstring` (expat with namespace processing) as far as a reader of
//! xlsx parts needs it: elements named `{uri}local`, attributes, `text` (character data, references and
//! CDATA up to the first child), `iter(tag)`, `find(tag)`. A document expat refuses is
//! [`ParseError`]. Not reproduced: a DTD's own entities (a reference to one is refused) and
//! encodings other than UTF-8, UTF-16 (with a byte order mark), ISO-8859-1 and US-ASCII.

/// `xml.etree.ElementTree.ParseError`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError;

type Result<T> = std::result::Result<T, ParseError>;

const MAX_ELEMENT_DEPTH: usize = 1024;

#[derive(Debug, Default)]
pub struct Element {
    pub tag: String,
    pub attrs: Vec<(String, String)>,
    pub text: String,
    pub children: Vec<Element>,
}

impl Drop for Element {
    fn drop(&mut self) {
        let mut stack = std::mem::take(&mut self.children);
        while let Some(mut child) = stack.pop() {
            stack.append(&mut child.children);
        }
    }
}

impl Element {
    /// `element.iter(tag)`: the element and its descendants named `tag`, in document order.
    pub fn iter<'a>(&'a self, tag: &str) -> Vec<&'a Element> {
        let mut out = Vec::new();
        let mut stack = vec![self];
        while let Some(e) = stack.pop() {
            if e.tag == tag {
                out.push(e);
            }
            stack.extend(e.children.iter().rev());
        }
        out
    }

    /// `element.find(tag)`: the first child named `tag`.
    pub fn find(&self, tag: &str) -> Option<&Element> {
        self.children.iter().find(|c| c.tag == tag)
    }

    /// `element.get(name)`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

fn is_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..)
}

fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

fn name_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == ':' || (c as u32 >= 0xC0 && !c.is_whitespace())
}

fn name_char(c: char) -> bool {
    name_start(c) || c.is_alphanumeric() || matches!(c, '-' | '.' | '\u{B7}')
}

/// The document as text: byte order mark or declared encoding, then line ends normalized.
fn decode(bytes: &[u8]) -> Result<Vec<char>> {
    let text = if let Some(rest) = bytes.strip_prefix(b"\xEF\xBB\xBF") {
        String::from_utf8(rest.to_vec()).map_err(|_| ParseError)?
    } else if bytes.starts_with(b"\xFF\xFE") || bytes.starts_with(b"\xFE\xFF") {
        let le = bytes[0] == 0xFF;
        let units: Vec<u16> = bytes[2..]
            .chunks(2)
            .map(|p| match (p, le) {
                ([a, b], true) => u16::from_le_bytes([*a, *b]),
                ([a, b], false) => u16::from_be_bytes([*a, *b]),
                _ => 0xD800,
            })
            .collect();
        String::from_utf16(&units).map_err(|_| ParseError)?
    } else {
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(200)]).to_lowercase();
        let declared = head
            .strip_prefix("<?xml")
            .and_then(|d| d.split("?>").next())
            .and_then(|d| d.split("encoding").nth(1))
            .and_then(|d| d.split(['"', '\'']).nth(1))
            .map(str::to_string);
        match declared.as_deref() {
            None | Some("utf-8" | "utf8") => {
                String::from_utf8(bytes.to_vec()).map_err(|_| ParseError)?
            }
            Some("iso-8859-1" | "latin-1" | "latin1") => {
                bytes.iter().map(|&b| char::from(b)).collect()
            }
            Some("us-ascii" | "ascii") if bytes.is_ascii() => {
                String::from_utf8(bytes.to_vec()).map_err(|_| ParseError)?
            }
            _ => return Err(ParseError),
        }
    };
    Ok(text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .collect())
}

struct Parser {
    s: Vec<char>,
    i: usize,
}

/// One open element: its raw name, the namespace declarations it made, the element.
struct Open {
    raw: String,
    scope: Vec<(String, Option<String>)>,
    element: Element,
    has_child: bool,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }

    fn starts(&self, lit: &str) -> bool {
        lit.chars()
            .enumerate()
            .all(|(k, c)| self.s.get(self.i + k) == Some(&c))
    }

    fn skip_space(&mut self) -> bool {
        let start = self.i;
        while self.peek().is_some_and(is_space) {
            self.i += 1;
        }
        self.i > start
    }

    fn until(&mut self, end: &str) -> Result<String> {
        let start = self.i;
        while !self.starts(end) {
            if self.i >= self.s.len() {
                return Err(ParseError);
            }
            self.i += 1;
        }
        let out: String = self.s[start..self.i].iter().collect();
        self.i += end.chars().count();
        Ok(out)
    }

    fn name(&mut self) -> Result<String> {
        let start = self.i;
        if !self.peek().is_some_and(name_start) {
            return Err(ParseError);
        }
        while self.peek().is_some_and(name_char) {
            self.i += 1;
        }
        Ok(self.s[start..self.i].iter().collect())
    }

    /// `&...;` after the `&`: the character(s) it stands for.
    fn reference(&mut self) -> Result<char> {
        let body = self.until(";")?;
        let code = if let Some(hex) = body.strip_prefix("#x") {
            u32::from_str_radix(hex, 16)
                .ok()
                .filter(|_| !hex.starts_with(['+', '-']))
        } else if let Some(dec) = body.strip_prefix('#') {
            dec.parse::<u32>()
                .ok()
                .filter(|_| !dec.starts_with(['+', '-']))
        } else {
            Some(match body.as_str() {
                "lt" => '<',
                "gt" => '>',
                "amp" => '&',
                "apos" => '\'',
                "quot" => '"',
                _ => return Err(ParseError),
            } as u32)
        };
        code.and_then(char::from_u32)
            .filter(|&c| is_char(c))
            .ok_or(ParseError)
    }

    fn comment_or_pi(&mut self) -> Result<bool> {
        if self.starts("<!--") {
            self.i += 4;
            let body = self.until("-->")?;
            if body.contains("--") || body.ends_with('-') {
                return Err(ParseError);
            }
            return Ok(true);
        }
        if self.starts("<?") {
            self.i += 2;
            let target = self.name()?;
            if target.eq_ignore_ascii_case("xml") {
                return Err(ParseError);
            }
            if !self.starts("?>") && !self.skip_space() {
                return Err(ParseError);
            }
            self.until("?>")?;
            return Ok(true);
        }
        Ok(false)
    }

    fn misc(&mut self, doctype: &mut bool) -> Result<()> {
        loop {
            self.skip_space();
            if self.comment_or_pi()? {
                continue;
            }
            if *doctype && self.starts("<!DOCTYPE") {
                *doctype = false;
                self.i += 9;
                let mut depth = 0usize;
                loop {
                    if self.starts("<!--") {
                        self.i += 4;
                        let body = self.until("-->")?;
                        if body.contains("--") || body.ends_with('-') || !body.chars().all(is_char) {
                            return Err(ParseError);
                        }
                        continue;
                    }
                    let c = self.peek().ok_or(ParseError)?;
                    match c {
                        '"' | '\'' => {
                            self.i += 1;
                            while self.peek().ok_or(ParseError)? != c {
                                self.i += 1;
                            }
                        }
                        '[' => {
                            if depth >= 1 {
                                return Err(ParseError);
                            }
                            depth += 1;
                        }
                        ']' => {
                            if depth == 0 {
                                return Err(ParseError);
                            }
                            depth -= 1;
                        }
                        '>' if depth == 0 => break,
                        _ => {}
                    }
                    self.i += 1;
                }
                self.i += 1;
                continue;
            }
            return Ok(());
        }
    }

    /// Attributes and the end of a start tag: `(attributes, empty element)`.
    fn attributes(&mut self) -> Result<(Vec<(String, String)>, bool)> {
        let mut attrs: Vec<(String, String)> = Vec::new();
        loop {
            let spaced = self.skip_space();
            if self.starts("/>") {
                self.i += 2;
                return Ok((attrs, true));
            }
            if self.starts(">") {
                self.i += 1;
                return Ok((attrs, false));
            }
            if !spaced {
                return Err(ParseError);
            }
            let name = self.name()?;
            self.skip_space();
            if self.peek() != Some('=') {
                return Err(ParseError);
            }
            self.i += 1;
            self.skip_space();
            let quote = self
                .peek()
                .filter(|&q| q == '"' || q == '\'')
                .ok_or(ParseError)?;
            self.i += 1;
            let mut value = String::new();
            loop {
                let c = self.peek().ok_or(ParseError)?;
                self.i += 1;
                match c {
                    c if c == quote => break,
                    '<' => return Err(ParseError),
                    '&' => value.push(self.reference()?),
                    '\t' | '\n' => value.push(' '),
                    c if is_char(c) => value.push(c),
                    _ => return Err(ParseError),
                }
            }
            if attrs.iter().any(|(k, _)| *k == name) {
                return Err(ParseError);
            }
            attrs.push((name, value));
        }
    }
}

fn lookup(stack: &[Open], prefix: &str) -> Option<Option<String>> {
    stack
        .iter()
        .rev()
        .flat_map(|o| o.scope.iter().rev())
        .find(|(p, _)| p == prefix)
        .map(|(_, uri)| uri.clone())
}

fn expand(stack: &[Open], name: &str, element: bool) -> Result<String> {
    let (prefix, local) = match name.split_once(':') {
        Some((p, l)) if !p.is_empty() && !l.is_empty() && !l.contains(':') => (p, l),
        Some(_) => return Err(ParseError),
        None if element => ("", name),
        None => return Ok(name.to_string()),
    };
    let uri = match prefix {
        "xml" => Some(XML_NS.to_string()),
        _ => match lookup(stack, prefix) {
            Some(uri) => uri,
            None if prefix.is_empty() => None,
            None => return Err(ParseError),
        },
    };
    match uri {
        Some(uri) => Ok(format!("{{{uri}}}{local}")),
        None if prefix.is_empty() => Ok(local.to_string()),
        None => Err(ParseError),
    }
}

/// `ElementTree.fromstring(bytes)`.
pub fn parse(bytes: &[u8]) -> Result<Element> {
    let mut p = Parser {
        s: decode(bytes)?,
        i: 0,
    };
    if p.starts("<?xml") && p.s.get(5).copied().is_some_and(is_space) {
        p.until("?>")?;
    }
    let mut doctype = true;
    p.misc(&mut doctype)?;
    let mut stack: Vec<Open> = Vec::new();
    let mut root: Option<Element> = None;
    loop {
        if stack.is_empty() && root.is_some() {
            p.misc(&mut false)?;
            return if p.i == p.s.len() {
                root.ok_or(ParseError)
            } else {
                Err(ParseError)
            };
        }
        let c = p.peek().ok_or(ParseError)?;
        if c != '<' {
            let Some(top) = stack.last_mut() else {
                return Err(ParseError);
            };
            p.i += 1;
            let ch = match c {
                '&' => p.reference()?,
                ']' if p.starts("]>") => return Err(ParseError),
                c if is_char(c) => c,
                _ => return Err(ParseError),
            };
            if !top.has_child {
                top.element.text.push(ch);
            }
            continue;
        }
        if p.starts("<![CDATA[") {
            let Some(top) = stack.last_mut() else {
                return Err(ParseError);
            };
            p.i += 9;
            let data = p.until("]]>")?;
            if data.chars().any(|c| !is_char(c)) {
                return Err(ParseError);
            }
            if !top.has_child {
                top.element.text.push_str(&data);
            }
            continue;
        }
        if stack.is_empty() && root.is_none() && (p.starts("<!--") || p.starts("<?")) {
            p.misc(&mut false)?;
            continue;
        }
        if p.comment_or_pi()? {
            continue;
        }
        if p.starts("</") {
            p.i += 2;
            let name = p.name()?;
            p.skip_space();
            if p.peek() != Some('>') {
                return Err(ParseError);
            }
            p.i += 1;
            let open = stack.pop().ok_or(ParseError)?;
            if open.raw != name {
                return Err(ParseError);
            }
            match stack.last_mut() {
                Some(parent) => {
                    parent.has_child = true;
                    parent.element.children.push(open.element);
                }
                None => root = Some(open.element),
            }
            continue;
        }
        p.i += 1;
        let raw = p.name()?;
        let (attrs, empty) = p.attributes()?;
        let mut scope = Vec::new();
        let mut plain = Vec::new();
        for (name, value) in attrs {
            if name == "xmlns" {
                scope.push((String::new(), (!value.is_empty()).then_some(value)));
            } else if let Some(prefix) = name.strip_prefix("xmlns:") {
                if value.is_empty() || prefix == "xmlns" {
                    return Err(ParseError);
                }
                scope.push((prefix.to_string(), Some(value)));
            } else {
                plain.push((name, value));
            }
        }
        if let Some(parent) = stack.last_mut() {
            parent.has_child = true;
        }
        if stack.len() >= MAX_ELEMENT_DEPTH {
            return Err(ParseError);
        }
        stack.push(Open {
            raw: raw.clone(),
            scope,
            element: Element::default(),
            has_child: false,
        });
        let tag = expand(&stack, &raw, true)?;
        let mut expanded: Vec<(String, String)> = Vec::new();
        for (name, value) in plain {
            let key = expand(&stack, &name, false)?;
            if expanded.iter().any(|(k, _)| *k == key) {
                return Err(ParseError);
            }
            expanded.push((key, value));
        }
        if let Some(top) = stack.last_mut() {
            top.element.tag = tag;
            top.element.attrs = expanded;
        }
        if empty {
            let open = stack.pop().ok_or(ParseError)?;
            match stack.last_mut() {
                Some(parent) => parent.element.children.push(open.element),
                None => root = Some(open.element),
            }
        }
    }
}
