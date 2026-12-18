//! The source catalog (GLOSSARY: source, `SourceId`, `Source`, module `sources`): provider,
//! region and parser of each feed, as `app/sources.py` defines it. A [`Source`] is built from
//! Python-like field values ([`PyValue`]) because the catalog file is JSON that the original
//! passes to `Source(**item)` unchecked: the same checks and messages apply to it.

use config_rs::port::api::{ConfigError, Settings};
use indexmap::IndexMap;
use py_value::{PyError, PyInt, PyValue};
use std::path::Path;

/// The source a single-source setup uses; its URL comes from `settings.source_url`.
pub const DEFAULT_SOURCE: &str = "dtek-kyiv";
/// `Source.__init__` parameters in order; the first five are required.
#[rustfmt::skip]
pub const FIELDS: [&str; 9] =
    ["id", "name", "provider", "region", "url", "adapter", "enabled", "poll_interval", "fetcher"];

/// A poll interval as the catalog gives it: Python keeps `300` and `300.0` apart, and JSON
/// output (`public()`, `interval_seconds`) shows the difference.
#[derive(Clone, Debug, PartialEq)]
pub enum Interval {
    Int(PyInt),
    Float(f64),
}

impl Interval {
    /// `float(value)`; `None` when an int is too large for a float (Python's `OverflowError`).
    pub fn as_f64(&self) -> Option<f64> {
        let x = match self {
            Interval::Int(PyInt::Small(i)) => *i as f64,
            Interval::Int(PyInt::Big(text)) => text.parse().ok()?,
            Interval::Float(x) => *x,
        };
        (!x.is_infinite() || matches!(self, Interval::Float(_))).then_some(x)
    }

    pub fn to_py(&self) -> PyValue {
        match self {
            Interval::Int(i) => PyValue::Int(i.clone()),
            Interval::Float(x) => PyValue::Float(*x),
        }
    }
}

/// The values `Source.fetcher` takes (`Settings.fetcher` when unset).
pub const FETCHERS: [&str; 3] = ["auto", "browser", "http"];

/// `Source` (`sources.py:17`), a validated catalog entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub region: String,
    pub url: String,
    pub adapter: String,
    pub enabled: bool,
    pub poll_interval: Option<Interval>,
    pub fetcher: Option<String>,
}

fn value_error(message: impl Into<String>) -> PyError {
    PyError::new("ValueError", message)
}

fn is_id(text: &str) -> bool {
    let ok = |c: char, first: bool| {
        c.is_ascii_lowercase() || c.is_ascii_digit() || (!first && (c == '_' || c == '-'))
    };
    text.chars().next().is_some_and(|c| ok(c, true)) && text.chars().all(|c| ok(c, false))
}

impl Source {
    /// `Source(**fields)`: argument binding (`TypeError`), then `__post_init__` (`ValueError`,
    /// `OverflowError` for an int interval too large for a float).
    pub fn new(mut fields: IndexMap<String, PyValue>) -> Result<Source, PyError> {
        if let Some(name) = fields.keys().find(|name| !FIELDS.contains(&name.as_str())) {
            let message = format!("Source.__init__() got an unexpected keyword argument '{name}'");
            return Err(PyError::new("TypeError", message));
        }
        let missing: Vec<String> = FIELDS[..5]
            .iter()
            .filter(|f| !fields.contains_key(**f as &str))
            .map(|f| format!("'{f}'"))
            .collect();
        if let Some((last, rest)) = missing.split_last() {
            let names = match rest {
                [] => last.clone(),
                [one] => format!("{one} and {last}"),
                _ => format!("{}, and {last}", rest.join(", ")),
            };
            let s = if rest.is_empty() { "" } else { "s" };
            let n = missing.len();
            let message =
                format!("Source.__init__() missing {n} required positional argument{s}: {names}");
            return Err(PyError::new("TypeError", message));
        }
        let mut take = |name: &str| fields.swap_remove(name);
        let text = |value: Option<PyValue>| value.and_then(|v| v.into_str().ok());
        let id = text(take("id")).filter(|id| is_id(id));
        let id = id.ok_or_else(|| value_error("id джерела має містити a-z, 0-9, _ або -"))?;
        let fail = |what: &str| value_error(format!("{id}: {what}"));
        let mut required = |name: &str, default: &str| match take(name) {
            None => Ok(default.to_string()),
            value => (text(value).filter(|s| !py_text::strip(s).is_empty()))
                .ok_or_else(|| fail(&format!("{name} має бути непорожнім рядком"))),
        };
        let (name, provider) = (required("name", "")?, required("provider", "")?);
        let (region, adapter) = (required("region", "")?, required("adapter", "dtek")?);
        let url = text(take("url")).ok_or_else(|| fail("url має бути рядком"))?;
        let parsed = py_net::urlsplit::urlsplit(&url).map_err(|e| value_error(e.message))?;
        if !matches!(parsed.scheme.as_str(), "http" | "https") || parsed.netloc.is_empty() {
            return Err(fail("потрібен абсолютний HTTP(S) URL"));
        }
        let enabled = match take("enabled") {
            None => true,
            Some(PyValue::Bool(b)) => b,
            Some(_) => return Err(fail("enabled має бути true/false")),
        };
        let poll_interval = match take("poll_interval").as_ref() {
            None | Some(PyValue::Null) => None,
            Some(PyValue::Int(i)) => Some(Interval::Int(i.clone())),
            Some(PyValue::Float(x)) => Some(Interval::Float(*x)),
            Some(_) => return Err(fail("poll_interval має бути додатним числом")), // bool, str, ...
        };
        if let Some(interval) = &poll_interval {
            let overflow = || PyError::new("OverflowError", "int too large to convert to float");
            let x = interval.as_f64().ok_or_else(overflow)?;
            if !x.is_finite() || x <= 0.0 {
                return Err(fail("poll_interval має бути додатним числом"));
            }
        }
        let fetcher = match take("fetcher") {
            None | Some(PyValue::Null) => None,
            value => Some(
                (text(value).filter(|s| FETCHERS.contains(&s.as_str())))
                    .ok_or_else(|| fail("fetcher має бути auto, browser або http"))?,
            ),
        };
        Ok(Source {
            id,
            name,
            provider,
            region,
            url,
            adapter,
            enabled,
            poll_interval,
            fetcher,
        })
    }

    /// `public()`: `dataclasses.asdict`, fields in declaration order.
    pub fn public(&self) -> IndexMap<String, PyValue> {
        let text = |s: &str| PyValue::Str(s.to_string());
        let values = [
            text(&self.id),
            text(&self.name),
            text(&self.provider),
            text(&self.region),
            text(&self.url),
            text(&self.adapter),
            PyValue::Bool(self.enabled),
            self.poll_interval
                .as_ref()
                .map_or(PyValue::Null, Interval::to_py),
            self.fetcher.as_deref().map_or(PyValue::Null, text),
        ];
        FIELDS.iter().map(|f| f.to_string()).zip(values).collect()
    }

    /// `dataclasses.replace(self, url=url)`: the same checks again with the new URL.
    pub fn with_url(&self, url: &str) -> Result<Source, PyError> {
        let mut fields = self.public();
        fields.insert("url".to_string(), PyValue::Str(url.to_string()));
        Source::new(fields)
    }

    /// The interval this source polls at under `settings`: its own, else `settings.poll_interval`.
    pub fn poll_interval_for(&self, settings: &Settings) -> Interval {
        self.poll_interval
            .clone()
            .unwrap_or(Interval::Float(settings.poll_interval))
    }

    /// `settings_for` (`sources.py:55`): `settings` with this source's URL, interval and fetcher,
    /// checked again (`dataclasses.replace` runs `__post_init__`; `project_root` as for
    /// `Settings::validated`). An int interval becomes a float here; `poll_interval_for` keeps it.
    pub fn settings_for(
        &self,
        settings: &Settings,
        project_root: &Path,
    ) -> Result<Settings, ConfigError> {
        let mut out = settings.clone();
        out.source_url = self.url.clone();
        if let Some(x) = self.poll_interval.as_ref().and_then(Interval::as_f64) {
            out.poll_interval = x;
        }
        if let Some(fetcher) = &self.fetcher {
            out.fetcher.clone_from(fetcher);
        }
        out.validated(project_root)
    }
}

/// (id, [name, provider, region], url, adapter) of the builtin sources with their own page.
#[rustfmt::skip]
const PAGES: [(&str, [&str; 3], &str, &str); 6] = [
    (DEFAULT_SOURCE, ["Київ", "ДТЕК", "kyiv"], "https://www.dtek-kem.com.ua/ua/shutdowns", "dtek"),
    ("dtek-kyiv-oblast", ["Київська область", "ДТЕК", "kyiv-oblast"], "https://www.dtek-krem.com.ua/ua/shutdowns", "dtek"),
    ("dtek-dnipro", ["Дніпро та Дніпропетровська область", "ДТЕК", "dnipropetrovsk"], "https://www.dtek-dnem.com.ua/ua/shutdowns", "dtek"),
    ("dtek-odesa", ["Одеса та Одеська область", "ДТЕК", "odesa"], "https://www.dtek-oem.com.ua/ua/shutdowns", "dtek"),
    ("dtek-donetsk", ["Донецька область", "ДТЕК", "donetsk"], "https://www.dtek-dem.com.ua/ua/shutdowns", "dtek"),
    ("mykolaiv", ["Миколаїв та Миколаївська область", "Миколаївобленерго", "mykolaiv"], "https://off.energy.mk.ua/", "mykolaiv"),
];

/// (region, name, provider, data file) of the `oe-*` sources.
#[rustfmt::skip]
const OE_REGIONS: [(&str, &str, &str, &str); 12] = [
    ("cherkasy", "Черкаська область", "Черкасиобленерго", "Cherkasyoblenergo"),
    ("chernihiv", "Чернігівська область", "Чернігівобленерго", "Chernihivoblenergo"),
    ("kharkiv", "Харківська область", "Харківобленерго", "Kharkivoblenerho"),
    ("khmelnytskyi", "Хмельницька область", "Хмельницькобленерго", "Khmelnytskoblenerho"),
    ("lviv", "Львівська область", "Львівобленерго", "Lvivoblenerho"),
    ("poltava", "Полтавська область", "Полтаваобленерго", "Poltavaoblenergo"),
    ("ivano-frankivsk", "Івано-Франківська область", "Прикарпаттяобленерго", "Prykarpattiaoblenerho"),
    ("rivne", "Рівненська область", "Рівнеобленерго", "Rivneoblenergo"),
    ("ternopil", "Тернопільська область", "Тернопільобленерго", "Ternopiloblenerho"),
    ("zakarpattia", "Закарпатська область", "Закарпаттяобленерго", "Zakarpattiaoblenerho"),
    ("zaporizhzhia", "Запорізька область", "Запоріжжяобленерго", "Zaporizhzhiaoblenergo"),
    ("zhytomyr", "Житомирська область", "Житомиробленерго", "Zhytomyroblenergo"),
];

/// Schedule-only eos_ua feeds. Mykolaiv keeps its native address provider.
#[rustfmt::skip]
pub const EOS_REGIONS: [(&str, &str, &str, &str); 6] = [
    ("vinnytsia", "Вінницька область", "Вінницяобленерго", "Vinnytsiaoblenerho"),
    ("volyn", "Волинська область", "Волиньобленерго", "Volynoblenerho"),
    ("kirovohrad", "Кіровоградська область", "Кіровоградобленерго", "Kirovohradoblenerho"),
    ("mykolaiv", "Миколаївська область (eos_ua)", "Миколаївобленерго", "Mykolaivoblenerho"),
    ("sumy", "Сумська область", "Сумиобленерго", "Sumyoblenerho"),
    ("chernivtsi", "Чернівецька область", "Чернівціобленерго", "Chernivtsioblenerho"),
];

const EOS_DATA: &str = "https://raw.githubusercontent.com/oldevnet/eos_ua/main/data";

/// Where the `oe-*` sources' data files are.
const OE_DATA: &str = "https://raw.githubusercontent.com/yaroslav2901/OE_OUTAGE_DATA/main/data";

/// `BUILTIN_SOURCES` (`sources.py:64`): DTEK, Mykolaiv (`fetcher="http"`) and the
/// OE_OUTAGE_DATA and eos_ua regions (`poll_interval=300`, `fetcher="http"`).
pub fn builtin_sources() -> Vec<Source> {
    let pages = PAGES
        .iter()
        .map(|&(id, n, url, a)| (id.to_string(), n, url.to_string(), a));
    let oe = OE_REGIONS.iter().map(|&(region, name, provider, file)| {
        let (id, url) = (format!("oe-{region}"), format!("{OE_DATA}/{file}.json"));
        (id, [name, provider, region], url, "oe_outage")
    });
    let eos = EOS_REGIONS.iter().map(|&(region, name, provider, file)| {
        let id = format!("eos-{region}");
        // Address clients are keyed by region. Only the native feed owns Mykolaiv addresses.
        let region = if region == "mykolaiv" {
            "mykolaiv_eos"
        } else {
            region
        };
        (
            id,
            [name, provider, region],
            format!("{EOS_DATA}/{file}.json"),
            "oe_outage",
        )
    });
    let source =
        |(id, [name, provider, region], url, adapter): (String, [&str; 3], String, &str)| Source {
            id,
            name: name.into(),
            provider: provider.into(),
            region: region.into(),
            url,
            adapter: adapter.into(),
            enabled: true,
            poll_interval: (adapter == "oe_outage").then_some(Interval::Int(PyInt::Small(300))),
            fetcher: (adapter != "dtek").then(|| "http".to_string()),
        };
    pages.chain(oe).chain(eos).map(source).collect()
}

/// `load_sources` (`sources.py:96`): the catalog file when `settings.sources_file` is set,
/// else every builtin source with the default one on `settings.source_url`.
pub fn load_sources(settings: &Settings) -> Result<IndexMap<String, Source>, PyError> {
    load_catalog(
        &settings.sources_file,
        &settings.source_url,
        &settings.default_source,
    )
}

/// [`load_sources`] on the three settings it reads.
pub fn load_catalog(
    sources_file: &str,
    source_url: &str,
    default_source: &str,
) -> Result<IndexMap<String, Source>, PyError> {
    let sources: Vec<Source> = if sources_file.is_empty() {
        let builtin = builtin_sources().into_iter();
        builtin
            .map(|s| {
                if s.id == DEFAULT_SOURCE {
                    s.with_url(source_url)
                } else {
                    Ok(s)
                }
            })
            .collect::<Result<_, _>>()?
    } else {
        let text = py_io::read_text(sources_file, py_io::Encoding::Utf8Sig)
            .map_err(|e| PyError::new(e.class, e.message))?;
        let data = py_value::loads(&text).map_err(|e| match e {
            py_value::DecodeError::Json(message) => PyError::new("JSONDecodeError", message),
            py_value::DecodeError::Other(e) => e,
        })?;
        let items = match data.into_list() {
            Ok(items) if !items.is_empty() => items,
            _ => {
                return Err(value_error(
                    "POWER_SOURCES_FILE має містити непорожній JSON-масив",
                ));
            }
        };
        let source = |item: PyValue| match item.into_dict() {
            Ok(fields) => Source::new(fields),
            Err(_) => Err(value_error("Кожне джерело має бути JSON-об’єктом")),
        };
        items.into_iter().map(source).collect::<Result<_, _>>()?
    };
    let count = sources.len();
    let catalog: IndexMap<String, Source> =
        sources.into_iter().map(|s| (s.id.clone(), s)).collect();
    if catalog.len() != count {
        return Err(value_error("id джерел мають бути унікальними"));
    }
    if !catalog.contains_key(default_source) {
        let repr = py_text::repr(default_source);
        return Err(value_error(format!(
            "Джерело за замовчуванням {repr} відсутнє в каталозі"
        )));
    }
    Ok(catalog)
}
