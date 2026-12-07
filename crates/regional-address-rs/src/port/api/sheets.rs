//! The readers of provider pages and tables: `html_rows`, `select_options`, `xlsx_rows`, and
//! `csv.reader` (CPython 3.13's `_csv` state machine, the `excel` dialect) over
//! `io.StringIO(content.decode("utf-8-sig"))`.

use py_formats::re_ci::ci_at;
use py_formats::{etree as xml, zipfile as zip};
use py_text::is_decimal;

use super::text::{chars, clean_text};
use super::{Error, catalog_error, py};

pub const MAX_XLSX_BYTES: u64 = 64 * 1024 * 1024;
const NS: &str = "{http://schemas.openxmlformats.org/spreadsheetml/2006/main}";

/// `_Rows`: the rows of every HTML table as lists of cell texts.
#[derive(Default)]
struct Rows {
    rows: Vec<Vec<String>>,
    row: Option<Vec<String>>,
    cell: Option<String>,
}

impl py_html::Handler for Rows {
    fn start(&mut self, tag: &str) {
        match tag {
            "tr" => self.row = Some(Vec::new()),
            "td" | "th" if self.row.is_some() => self.cell = Some(String::new()),
            "br" => {
                if let Some(cell) = &mut self.cell {
                    cell.push(' ');
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: &str) {
        match tag {
            "td" | "th" if self.row.is_some() && self.cell.is_some() => {
                let cell = self.cell.take().unwrap_or_default();
                if let Some(row) = &mut self.row {
                    row.push(clean_text(&cell));
                }
            }
            "tr" => {
                if let Some(row) = self.row.take() {
                    self.rows.push(row);
                }
            }
            _ => {}
        }
    }

    fn data(&mut self, text: String) {
        if let Some(cell) = &mut self.cell {
            cell.push_str(&text);
        }
    }
}

/// `html_rows(text)`. `close()` only reports data no `</tr>` can follow, so one `feed` gives
/// the original's rows.
pub fn html_rows(text: &str) -> Result<Vec<Vec<String>>, Error> {
    let mut rows = Rows::default();
    py_html::feed(text, &mut rows).map_err(|e| Error::new("ValueError", e.0))?;
    Ok(rows.rows)
}

fn first_from(s: &[char], from: usize, c: char) -> Option<usize> {
    s.get(from..)?
        .iter()
        .position(|&x| x == c)
        .map(|p| from + p)
}

/// `re.search(r'<select[^>]*name="%s"[^>]*>(.*?)</select>' % re.escape(name), text,
/// re.S | re.I)`: the group, with the engine's backtracking order.
fn select_body(s: &[char], name: &str) -> Option<Vec<char>> {
    let select = chars("<select");
    let close = chars("</select>");
    let lit = chars(&format!("name=\"{name}\""));
    for st in 0..s.len() {
        if !ci_at(s, st, &select) {
            continue;
        }
        let p0 = st + select.len();
        let limit = first_from(s, p0, '>').unwrap_or(s.len());
        for q in (p0..=limit).rev() {
            if !ci_at(s, q, &lit) {
                continue;
            }
            let Some(gt) = first_from(s, q + lit.len(), '>') else {
                continue;
            };
            if let Some(end) = (gt + 1..s.len()).find(|&k| ci_at(s, k, &close)) {
                return Some(s[gt + 1..end].to_vec());
            }
        }
    }
    None
}

/// `re.findall(r'<option[^>]*value="(\d+)"[^>]*>([^<]*)', body, re.I)`.
fn options(g: &[char]) -> Vec<(String, String)> {
    let option = chars("<option");
    let value = chars("value=\"");
    let mut out = Vec::new();
    let mut i = 0;
    'scan: while i < g.len() {
        if ci_at(g, i, &option) {
            let p0 = i + option.len();
            let limit = first_from(g, p0, '>').unwrap_or(g.len());
            for q in (p0..=limit).rev() {
                if !ci_at(g, q, &value) {
                    continue;
                }
                let d0 = q + value.len();
                let mut d1 = d0;
                while d1 < g.len() && is_decimal(g[d1]) {
                    d1 += 1;
                }
                if d1 == d0 || g.get(d1) != Some(&'"') {
                    continue;
                }
                let Some(gt) = first_from(g, d1 + 1, '>') else {
                    continue;
                };
                let end = first_from(g, gt + 1, '<').unwrap_or(g.len());
                out.push((g[d0..d1].iter().collect(), g[gt + 1..end].iter().collect()));
                i = end;
                continue 'scan;
            }
        }
        i += 1;
    }
    out
}

/// `select_options(text, name)`: `(value, label)` of the options of the `<select name=...>`,
/// without the `"0"` placeholder.
pub fn select_options(text: &str, name: &str) -> Result<Vec<(String, String)>, Error> {
    let Some(body) = select_body(&chars(text), name) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (value, label) in options(&body) {
        if value != "0" {
            let label = py_html::unescape(&label).map_err(|e| Error::new("ValueError", e.0))?;
            out.push((value, clean_text(&label)));
        }
    }
    Ok(out)
}

const MAX_OPENXML_COLUMNS: usize = 16_384;

fn xml_root(
    archive: &zip::Archive<'_>,
    name: &str,
    budget: &mut usize,
) -> Result<xml::Element, Error> {
    let data = archive.read_bounded(name, *budget).map_err(|e| {
        if e.class == "ValueError" && e.message == "ZIP entry exceeds maximum size" {
            catalog_error("Таблиця черг завелика")
        } else {
            damaged(py(e))
        }
    })?;
    *budget = budget.saturating_sub(data.len());
    xml::parse(&data).map_err(|_| catalog_error("Некоректна таблиця черг (ParseError)"))
}

/// The errors the original's `except (BadZipFile, ParseError, KeyError)` turns into
/// `AddressCatalogError`; any other error passes.
fn damaged(error: Error) -> Error {
    match error.class.as_str() {
        "BadZipFile" | "KeyError" => {
            catalog_error(&format!("Некоректна таблиця черг ({})", error.class))
        }
        _ => error,
    }
}

/// `xlsx_rows(content)`: the first sheet of a workbook as rows of cell texts.
pub fn xlsx_rows(content: &[u8]) -> Result<Vec<Vec<String>>, Error> {
    let archive = zip::open(content).map_err(|e| damaged(py(e)))?;
    if archive.infos.iter().map(|i| i.file_size).sum::<u64>() > MAX_XLSX_BYTES {
        return Err(catalog_error("Таблиця черг завелика"));
    }
    let mut xml_budget = usize::try_from(MAX_XLSX_BYTES).unwrap_or(usize::MAX);
    let names = archive.names();
    let mut shared: Vec<String> = Vec::new();
    if names.contains(&"xl/sharedStrings.xml") {
        let root = xml_root(&archive, "xl/sharedStrings.xml", &mut xml_budget)?;
        let t = format!("{NS}t");
        shared = root
            .iter(&format!("{NS}si"))
            .into_iter()
            .map(|item| item.iter(&t).iter().map(|n| n.text.as_str()).collect())
            .collect();
    }
    let mut sheets: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| super::text::is_sheet_name(n))
        .collect();
    sheets.sort_unstable();
    let Some(&first) = sheets.first() else {
        return Err(catalog_error("У таблиці черг немає аркуша"));
    };
    let sheet = if sheets.contains(&"xl/worksheets/sheet1.xml") {
        "xl/worksheets/sheet1.xml"
    } else {
        first
    };
    let root = xml_root(&archive, sheet, &mut xml_budget)?;
    let mut rows = Vec::new();
    let mut materialized_bytes = 0usize;
    let max_materialized = usize::try_from(MAX_XLSX_BYTES).unwrap_or(usize::MAX);
    let (c_tag, v_tag, t_tag) = (format!("{NS}c"), format!("{NS}v"), format!("{NS}t"));
    for row in root.iter(&format!("{NS}row")) {
        let mut cells: Vec<(usize, String)> = Vec::new();
        for cell in row.iter(&c_tag) {
            let letters: String = cell
                .get("r")
                .unwrap_or_default()
                .chars()
                .take_while(char::is_ascii_uppercase)
                .collect();
            if letters.is_empty() {
                continue;
            }
            let column = letters.bytes().fold(0usize, |acc, b| {
                acc.saturating_mul(26).saturating_add(usize::from(b - 64))
            });
            let idx = column - 1;
            if idx >= MAX_OPENXML_COLUMNS {
                return Err(Error::new("MemoryError", ""));
            }
            let value = cell.find(&v_tag);
            let text = match (cell.get("t"), value) {
                (Some("s"), Some(v))
                    if !v.text.is_empty()
                        && v.text.chars().all(fetchers_rs::port::api::is_digit) =>
                {
                    let index = py_text::parse_int(&v.text)
                        .map_err(|e| Error::new("ValueError", e.int_message(&v.text)))?;
                    match index {
                        py_text::PyInt::Small(i)
                            if usize::try_from(i).is_ok_and(|i| i < shared.len()) =>
                        {
                            shared[usize::try_from(i).unwrap_or_default()].clone()
                        }
                        _ => v.text.clone(),
                    }
                }
                (Some("inlineStr"), _) => {
                    cell.iter(&t_tag).iter().map(|n| n.text.as_str()).collect()
                }
                (_, Some(v)) => v.text.clone(),
                (_, None) => String::new(),
            };
            materialized_bytes = materialized_bytes.saturating_add(text.len());
            if materialized_bytes > max_materialized {
                return Err(catalog_error("Таблиця черг завелика"));
            }
            match cells.iter_mut().find(|(k, _)| *k == idx) {
                Some(slot) => slot.1 = text,
                None => cells.push((idx, text)),
            }
        }
        if let Some(max) = cells.iter().map(|(k, _)| *k).max() {
            materialized_bytes =
                materialized_bytes.saturating_add((max + 1).saturating_mul(std::mem::size_of::<String>()));
            if materialized_bytes > max_materialized {
                return Err(catalog_error("Таблиця черг завелика"));
            }
            let mut row_out = vec![String::new(); max + 1];
            for (c, t) in cells {
                row_out[c] = t;
            }
            rows.push(row_out);
        }
    }
    Ok(rows)
}

/// `.decode("cp1251", errors="replace")`.
pub fn cp1251(content: &[u8]) -> String {
    let headers = py_httpx::Headers::from_pairs(&[("Content-Type", "text/html; charset=cp1251")]);
    py_httpx::text(&headers, content)
}

/// `list(csv.reader(io.StringIO(text)))`.
pub fn csv_rows(text: &str) -> Result<Vec<Vec<String>>, Error> {
    py_formats::csv::reader(text).map_err(py)
}

/// `content.decode("utf-8-sig")`.
pub fn utf8_sig(content: &[u8]) -> Result<String, Error> {
    py_formats::utf8_sig(content).map_err(py)
}
