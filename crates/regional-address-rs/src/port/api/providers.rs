//! The providers' catalogs and street answers (`_catalog`, `_street`, `_rows` of each client
//! class), with the original's dynamic typing on the providers' JSON: `x[key]`, `x.get(key)`,
//! `int(x)`, iteration, and the exceptions they raise.

use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use indexmap::IndexMap;
use py_value::{PyInt, PyValue};

use super::catalog::{CatalogBuilder, House, HouseCollector, hydra_members};
use super::sheets::{csv_rows, html_rows, select_options, utf8_sig, xlsx_rows};
use super::text::{self, clean, clean_text, gpv_code, gpv_code_of, iri_id, py_str, split_houses};
use super::{
    Error, Params, Provider, RegionalAddressClient, TableRow, catalog_error, dumps, fetch_error,
    is_fetch_error, py,
};

#[rustfmt::skip]
const POLTAVA_BRANCHES: [(i64, &str); 28] = [
    (102, "Великокохнівська дільниця"), (103, "Гадяцька дільниця"), (104, "Глобинська дільниця"),
    (105, "Гребінківська дільниця"), (106, "Диканська дільниця"), (108, "Зінківська дільниця"),
    (109, "Карлівська дільниця"), (110, "Кобеляцька дільниця"), (111, "Козельщинська дільниця"),
    (112, "Горішньоплавнівська дільниця"), (113, "Котелевська дільниця"), (114, "Красногорівська дільниця"),
    (115, "Кременчуцька об'єднана філія"), (116, "Лохвицька дільниця"), (117, "Лубенська об'єднана філія"),
    (118, "Машівська дільниця"), (119, "Миргородська об'єднана філія"), (120, "Новосанжарська дільниця"),
    (121, "Оржицька дільниця"), (122, "Пирятинська дільниця"), (123, "Полтавська об'єднана філія"),
    (124, "Решетилівська дільниця"), (125, "Семенівська дільниця"), (126, "Хорольська дільниця"),
    (127, "Чорнухинська дільниця"), (128, "Чутівська дільниця"), (129, "Шишацька дільниця"),
    (131, "Полтавська дільниця районних електромереж"),
];
const ZAPORIZHZHIA_PAGES: [&str; 2] = [
    "https://www.zoe.com.ua/перелік-адрес-для-кожної-з-черг-з-підч/",
    "https://www.zoe.com.ua/перелік-адрес-для-кожної-з-черг-з-підче/",
];
const KHMELNYTSKYI_PAGE: &str = "page/pogodinni-vidkljuchennja";

fn item<'a>(value: &'a PyValue, key: &str) -> Result<&'a PyValue, Error> {
    py_ops::item(value, key).map_err(py)
}

fn get<'a>(value: &'a PyValue, key: &str) -> Result<Option<&'a PyValue>, Error> {
    py_ops::get(value, key).map_err(py)
}

/// `(value or {}).get(key)`.
fn or_get<'a>(value: Option<&'a PyValue>, key: &str) -> Result<Option<&'a PyValue>, Error> {
    Ok(py_ops::or_dict(value, "get").map_err(py)?.get(key))
}

/// `for x in value`.
fn iterate(value: &PyValue) -> Result<Vec<PyValue>, Error> {
    value.iter_items().map_err(py)
}

/// `int(value)`.
fn int(value: &PyValue) -> Result<PyInt, Error> {
    value.py_int().map_err(py)
}

fn s(text: impl Into<String>) -> PyValue {
    PyValue::Str(text.into())
}

fn params(pairs: Vec<(&str, PyValue)>) -> Params {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The classes `_houses` keeps as one house's failure (`FetchError`, `ValueError`, `KeyError`,
/// `TypeError`, `AttributeError` and their subclasses).
fn house_failure(error: &Error) -> bool {
    is_fetch_error(error)
        || error.is_a("ValueError")
        || matches!(
            error.class.as_str(),
            "ValueError" | "KeyError" | "TypeError" | "AttributeError"
        )
}

/// `x.index(name)` of a list of `str`.
fn index_of(row: &[String], name: &str) -> Result<usize, Error> {
    row.iter().position(|c| c == name).ok_or_else(|| {
        Error::new(
            "ValueError",
            format!("{} is not in list", py_text::repr(name)),
        )
    })
}

/// `HydraAddressClient._build_catalog(cities, streets)`.
pub fn hydra_catalog(cities: &[PyValue], streets: &[PyValue]) -> Result<PyValue, Error> {
    let mut builder = CatalogBuilder::new();
    for city in cities {
        let mut otg = clean(or_get(get(city, "otg")?, "name")?);
        if !otg.is_empty() && !text::names_community(&otg) {
            otg.push_str(" громада");
        }
        let name = get(city, "name")?;
        builder.settlement(item(city, "id")?, name, Some(&s(otg)));
    }
    for street in streets {
        let Some(city_id) = iri_id(get(street, "city")?.unwrap_or(&PyValue::Null)) else {
            continue;
        };
        let name = get(street, "name")?;
        let id = int(item(street, "id")?)?;
        builder.street(
            &s(city_id.clone()),
            name,
            Some(&s(format!("{city_id}:{}", PyValue::Int(id).py_str()))),
        );
    }
    builder.build()
}

/// `HydraAddressClient._rows(collector, rows)`.
pub fn hydra_rows(collector: &mut HouseCollector, rows: &[PyValue]) -> Result<(), Error> {
    const FIELDS: [(&str, &str); 4] = [
        ("ГАВ", "chergGav"),
        ("СГАВ", "chergSgav"),
        ("АЧР", "chergAchr"),
        ("ГВСП", "chergGvsp"),
    ];
    for row in rows {
        let mut extra = IndexMap::new();
        for (name, field) in FIELDS {
            let value = get(row, field)?;
            let text = clean(value);
            if !text.is_empty() && text != "Не входить" {
                extra.insert(name.to_string(), value.cloned().unwrap_or(PyValue::Null));
            }
        }
        let houses: Vec<PyValue> = match row {
            PyValue::Dict(map) if map.contains_key("buildingName") => {
                vec![get(row, "buildingName")?.cloned().unwrap_or(PyValue::Null)]
            }
            _ => split_houses(&text::or_empty(get(row, "buildingNames")?), ",")?
                .into_iter()
                .map(PyValue::Str)
                .collect(),
        };
        let code = gpv_code_of(get(row, "chergGpv")?, None);
        for house in &houses {
            collector.add(
                House::Value(Some(house)),
                code.as_deref(),
                None,
                Some(&extra),
            );
        }
    }
    Ok(())
}

/// `KhmelnytskyiAddressClient._parse_sheet(content, link)`.
pub fn parse_sheet(content: &[u8], link: &str) -> Result<Vec<TableRow>, Error> {
    let rows = xlsx_rows(content)?;
    let title = rows
        .iter()
        .take(3)
        .flatten()
        .map(|c| clean_text(c))
        .find(|c| !c.is_empty())
        .unwrap_or_default();
    let header = rows.iter().take(10).position(|row| {
        row.first()
            .is_some_and(|c| py_case::casefold(&clean_text(c)).starts_with("населений"))
    });
    let Some(header) = header else {
        return Err(catalog_error(&format!(
            "Хмельницькобленерго: невідомий формат таблиці {}",
            text::unquote(link)
        )));
    };
    let district = py_text::strip(&text::strip_consumer_kind(&title)).to_string();
    let mut out = Vec::new();
    for row in &rows[header + 1..] {
        let cell = |i: usize| row.get(i).map_or("", String::as_str);
        let (settlement, street) = (clean_text(cell(0)), clean_text(cell(1)));
        if settlement.is_empty() || street.is_empty() {
            continue;
        }
        let code = gpv_code(cell(3), None);
        let note = code.is_none().then(|| clean_text(cell(3)));
        out.push((
            format!("{district}:{settlement}"),
            settlement,
            district.clone(),
            street,
            split_houses(cell(2), ",")?,
            code,
            note,
        ));
    }
    Ok(out)
}

/// `ZaporizhzhiaAddressClient._parse_sheets(sheets)`.
pub fn parse_sheets(sheets: &[Vec<Vec<String>>]) -> Result<Vec<TableRow>, Error> {
    const CITY: &str = "Запорізька ТГ";
    let mut out = Vec::new();
    for rows in sheets {
        if rows.len() < 2 {
            continue;
        }
        let header: Vec<String> = rows[1].iter().map(|c| clean_text(c)).collect();
        if header.iter().any(|h| h == "Громада") {
            let mut columns = Vec::new();
            for name in ["Громада", "Населений пункт", "Вулиця", "Будинки"]
            {
                columns.push(index_of(&header, name)?);
            }
            let queue = header
                .iter()
                .position(|n| n.starts_with("Черга ГПВ (фактична"))
                .or_else(|| header.iter().position(|n| n.starts_with("Черга ГПВ")))
                .filter(|q| q + 1 < header.len())
                .ok_or_else(|| {
                    catalog_error("Запоріжжяобленерго: невідомий формат таблиці черг")
                })?;
            for row in &rows[2..] {
                let mut row = row.clone();
                while row.len() < header.len() {
                    row.push(String::new());
                }
                let cell = |i: usize| {
                    row.get(i)
                        .ok_or_else(|| Error::new("IndexError", "list index out of range"))
                };
                let (settlement, street) =
                    (clean_text(cell(columns[1])?), clean_text(cell(columns[2])?));
                if settlement.is_empty() || street.is_empty() {
                    continue;
                }
                let community = clean_text(cell(columns[0])?);
                let houses = split_houses(cell(columns[3])?, "|\n")?;
                let code = gpv_code(cell(queue)?, Some(cell(queue + 1)?));
                out.push((
                    format!("{community}:{settlement}"),
                    settlement,
                    community,
                    street,
                    houses,
                    code,
                    None,
                ));
            }
        } else if header.len() >= 2 && header[..2] == ["Вулиця", "Будинок"] {
            let code =
                gpv_code(rows[0].first().map_or("", String::as_str), None).ok_or_else(|| {
                    catalog_error("Запоріжжяобленерго: у таблиці міста не вказано черги")
                })?;
            for row in &rows[2..] {
                if row.len() >= 2 && !clean_text(&row[0]).is_empty() {
                    out.push((
                        format!("{CITY}:м. Запоріжжя"),
                        "м. Запоріжжя".into(),
                        CITY.into(),
                        clean_text(&row[0]),
                        split_houses(&row[1], "|\n")?,
                        Some(code.clone()),
                        None,
                    ));
                }
            }
        } else {
            return Err(catalog_error(
                "Запоріжжяобленерго: невідомий формат таблиці черг",
            ));
        }
    }
    Ok(out)
}

impl RegionalAddressClient {
    /// `_catalog()` of the provider.
    pub(super) async fn collect_catalog(&self) -> Result<PyValue, Error> {
        match self.provider {
            Provider::Mykolaiv => self.mykolaiv_catalog().await,
            Provider::Cherkasy => self.cherkasy_catalog().await,
            Provider::Poltava => self.poltava_catalog().await,
            Provider::Zhytomyr => self.zhytomyr_catalog().await,
            Provider::Khmelnytskyi | Provider::Zaporizhzhia => {
                Ok(self.load(true).await?.catalog.clone())
            }
            Provider::Lviv | Provider::Ternopil | Provider::Zakarpattia => {
                let cities = self.hydra_list("pw_cities", Vec::new()).await?;
                let streets = self.hydra_list("pw_streets", Vec::new()).await?;
                self.blocking(move || hydra_catalog(&cities, &streets))
                    .await
            }
        }
    }

    /// `_street(settlement, street, refs, wanted)` of the provider.
    pub(super) async fn street(
        &self,
        settlement: &str,
        street: &str,
        refs: &[String],
        wanted: Option<&[String]>,
    ) -> Result<PyValue, Error> {
        if self.provider.is_table() {
            let table = self.load(false).await?;
            let key = (settlement.to_string(), street.to_string());
            return Ok(match table.houses.get(&key) {
                Some(collector) => collector.raw(self.provider.name(), wanted),
                None => self.missing(),
            });
        }
        if refs.is_empty() {
            return Ok(self.missing());
        }
        match self.provider {
            Provider::Mykolaiv => self.mykolaiv_street(refs, wanted).await,
            Provider::Cherkasy => self.cherkasy_street(refs, wanted).await,
            Provider::Poltava => self.poltava_street(refs, wanted).await,
            Provider::Zhytomyr => self.zhytomyr_street(refs, wanted).await,
            _ => self.hydra_street(refs, wanted).await,
        }
    }

    /// `_houses(collector, houses, worker, wanted)`: one request per house; a failed house is
    /// kept as `{"error": ...}`, and only all houses failing fails the street.
    async fn houses<H, F, Fut>(
        &self,
        collector: &Mutex<HouseCollector>,
        houses: Vec<(H, String)>,
        worker: F,
        wanted: Option<&[String]>,
    ) -> Result<(), Error>
    where
        F: Fn((H, String)) -> Fut,
        Fut: Future<Output = Result<(), Error>> + Send,
    {
        let houses: Vec<(H, String)> = match wanted {
            Some(wanted) => houses
                .into_iter()
                .filter(|(_, name)| wanted.contains(&clean_text(name)))
                .collect(),
            None => houses,
        };
        let total = houses.len();
        let failures = AtomicUsize::new(0);
        let name = self.provider.name();
        self.map(houses, |house| {
            let label = house.1.clone();
            let run = worker(house);
            let failures = &failures;
            async move {
                match run.await {
                    Err(e) if house_failure(&e) => {
                        failures.fetch_add(1, Ordering::SeqCst);
                        let message = if is_fetch_error(&e) {
                            e.message
                        } else {
                            format!("{name}: некоректна відповідь будинку")
                        };
                        lock(collector).fail(House::Value(Some(&s(label))), &message);
                        Ok(())
                    }
                    other => other,
                }
            }
        })
        .await?;
        if total > 0 && failures.load(Ordering::SeqCst) == total {
            return Err(fetch_error(format!(
                "{name}: не вдалося отримати черги жодного будинку вулиці"
            )));
        }
        Ok(())
    }

    async fn build(&self, builder: Mutex<CatalogBuilder>) -> Result<PyValue, Error> {
        let builder = builder
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.blocking(move || builder.build()).await
    }

    async fn get_json(&self, url: &str) -> Result<PyValue, Error> {
        self.json("GET", url, &Vec::new(), None).await
    }

    async fn mykolaiv_catalog(&self) -> Result<PyValue, Error> {
        let builder = Mutex::new(CatalogBuilder::new());
        let branches = match self.get_json("filii").await?.into_list() {
            Ok(items) if !items.is_empty() => items,
            _ => {
                return Err(catalog_error(
                    "Миколаївобленерго: порожній перелік дільниць",
                ));
            }
        };
        let found = self
            .map(branches, |branch| async move {
                let id = int(item(&branch, "idfilial")?)?;
                let rows = self
                    .get_json(&format!("filii/{}/ns", PyValue::Int(id).py_str()))
                    .await?;
                Ok(iterate(&rows)?
                    .into_iter()
                    .map(|row| (branch.clone(), row))
                    .collect::<Vec<_>>())
            })
            .await?;
        let found: Vec<(PyValue, PyValue)> = found.into_iter().flatten().collect();
        for (branch, row) in &found {
            let key = item(row, "idnaspunkt")?;
            let name = item(row, "naznaspunkt")?;
            lock(&builder).settlement(key, Some(name), get(branch, "fullname")?);
        }
        let builder_ref = &builder;
        self.map(found, |(_, row)| async move {
            let id = int(item(&row, "idnaspunkt")?)?;
            for street in iterate(
                &self
                    .get_json(&format!("ns/{}/street", PyValue::Int(id).py_str()))
                    .await?,
            )? {
                let key = item(&row, "idnaspunkt")?;
                let name = item(&street, "nazstreet")?;
                let r = int(item(&street, "idstreet")?)?;
                lock(builder_ref).street(key, Some(name), Some(&PyValue::Int(r)));
            }
            Ok(())
        })
        .await?;
        self.build(builder).await
    }

    async fn mykolaiv_street(
        &self,
        refs: &[String],
        wanted: Option<&[String]>,
    ) -> Result<PyValue, Error> {
        let collector = Mutex::new(HouseCollector::new());
        let mut houses = Vec::new();
        for r in refs {
            let id = PyValue::Int(int(&s(r.clone()))?).py_str();
            for row in iterate(&self.get_json(&format!("street/{id}/dom")).await?)? {
                let house = PyValue::Int(int(item(&row, "iddom")?)?).py_str();
                houses.push((house, clean(Some(item(&row, "nazdom")?))));
            }
        }
        let collector_ref = &collector;
        self.houses(
            &collector,
            houses,
            |(house, name)| async move {
                let mut gpv: Option<String> = None;
                let mut extra = IndexMap::new();
                for row in iterate(&self.get_json(&format!("dom/{house}/outage-queue")).await?)? {
                    let kind = clean(or_get(get(&row, "outageType")?, "name")?);
                    let value = clean(or_get(get(&row, "outage")?, "name")?);
                    if kind == "ГПВ" {
                        gpv = gpv_code(&value, None).or(gpv);
                    } else if !kind.is_empty() && !value.is_empty() {
                        extra.insert(kind, s(value));
                    }
                }
                lock(collector_ref).add(
                    House::Value(Some(&s(name))),
                    gpv.as_deref(),
                    None,
                    Some(&extra),
                );
                Ok(())
            },
            wanted,
        )
        .await?;
        let raw = lock(&collector).raw(self.provider.name(), wanted);
        Ok(raw)
    }

    /// `CherkasyAddressClient._api(**params)`: a list or dict.
    async fn cherkasy_api(&self, params: Params) -> Result<PyValue, Error> {
        match self.json("GET", "", &params, None).await? {
            result @ (PyValue::List(_) | PyValue::Dict(_)) => Ok(result),
            _ => Err(fetch_error("Черкасиобленерго: некоректна відповідь")),
        }
    }

    /// `CherkasyAddressClient._rows_of(**params)`: a list of dicts.
    async fn cherkasy_rows(&self, params: Params) -> Result<Vec<PyValue>, Error> {
        match self.cherkasy_api(params).await?.into_list() {
            Ok(items) if items.iter().all(|i| matches!(i, PyValue::Dict(_))) => Ok(items),
            _ => Err(fetch_error("Черкасиобленерго: некоректний перелік")),
        }
    }

    async fn cherkasy_catalog(&self) -> Result<PyValue, Error> {
        let builder = Mutex::new(CatalogBuilder::new());
        let departments = self
            .cherkasy_rows(params(vec![("op", s("department_list"))]))
            .await?;
        let found = self
            .map(departments, |department| async move {
                let id = item(&department, "ID")?.clone();
                let cities = self
                    .cherkasy_rows(params(vec![("op", s("city_list")), ("dept_id", id)]))
                    .await?;
                Ok(cities
                    .into_iter()
                    .map(|city| (department.clone(), city))
                    .collect::<Vec<_>>())
            })
            .await?;
        let found: Vec<(PyValue, PyValue)> = found.into_iter().flatten().collect();
        for (department, city) in &found {
            let (key, name) = (item(city, "ID")?, item(city, "NAME")?);
            lock(&builder).settlement(key, Some(name), get(department, "NAME")?);
        }
        let builder_ref = &builder;
        self.map(found, |(_, city)| async move {
            let id = item(&city, "ID")?.clone();
            let streets = self
                .cherkasy_rows(params(vec![
                    ("op", s("street_list")),
                    ("city_id", id),
                    ("search_name", s("")),
                ]))
                .await?;
            for street in streets {
                if !clean(get(&street, "NAME")?).starts_with('*') {
                    let (key, name, r) = (
                        item(&city, "ID")?,
                        item(&street, "NAME")?,
                        item(&street, "ID")?,
                    );
                    lock(builder_ref).street(key, Some(name), Some(r));
                }
            }
            Ok(())
        })
        .await?;
        self.build(builder).await
    }

    async fn cherkasy_street(
        &self,
        refs: &[String],
        wanted: Option<&[String]>,
    ) -> Result<PyValue, Error> {
        let collector = Mutex::new(HouseCollector::new());
        let mut houses = Vec::new();
        for r in refs {
            let rows = self
                .cherkasy_rows(params(vec![
                    ("op", s("house_list")),
                    ("street_id", s(r.clone())),
                    ("search_name", s("")),
                ]))
                .await?;
            for row in rows {
                let house = get(&row, "HOUSE")?;
                houses.push((
                    (r.clone(), house.map_or_else(|| "None".to_string(), py_str)),
                    clean(house),
                ));
            }
        }
        let today = (self.env.now)()
            .to_zoned(scraper_rs::port::api::source_tz().clone())
            .date();
        let today = format!(
            "{:02}.{:02}.{:04}",
            today.day(),
            today.month(),
            today.year()
        );
        let collector_ref = &collector;
        let today = &today;
        self.houses(
            &collector,
            houses,
            |((street_id, raw_name), name)| async move {
                let accounts = self
                    .cherkasy_rows(params(vec![
                        ("op", s("ls_list_by_addr")),
                        ("street_id", s(street_id)),
                        ("house", s(raw_name)),
                    ]))
                    .await?;
                let (mut codes, mut notes) = (Vec::new(), Vec::new());
                for account in accounts.iter().take(2) {
                    let ls = item(account, "LS")?.clone();
                    let answer = self
                        .cherkasy_api(params(vec![
                            ("op", s("disconn_by_ls")),
                            ("disconn_selector", PyValue::Int(PyInt::Small(2))),
                            ("n_date", s(today.clone())),
                            ("k_date", s(today.clone())),
                            ("abon_ls", ls),
                        ]))
                        .await?;
                    let items = match &answer {
                        PyValue::Dict(_) => py_ops::iterate_or(get(&answer, "DISCONN_QUEUQ")?)
                            .map_err(py)?
                            .into_iter()
                            .map(|c| c.into_owned())
                            .collect(),
                        _ => Vec::new(),
                    };
                    for queue in items {
                        let info = clean(get(&queue, "QUEUE_INFO")?);
                        if py_case::casefold(&info).contains("погодинн") {
                            match gpv_code(&info, None) {
                                Some(code) => codes.push(code),
                                None if !info.is_empty() => notes.push(info),
                                None => {}
                            }
                        }
                    }
                    if !codes.is_empty() {
                        break;
                    }
                }
                let mut collector = lock(collector_ref);
                let house = s(name);
                if accounts.is_empty() {
                    collector.add(
                        House::Value(Some(&house)),
                        None,
                        Some(&s("Постачальник не має особових рахунків за цією адресою")),
                        None,
                    );
                }
                if codes.is_empty() {
                    collector.add(House::Value(Some(&house)), None, None, None);
                    for note in notes {
                        collector.add(House::Value(Some(&house)), None, Some(&s(note)), None);
                    }
                } else {
                    for code in &codes {
                        collector.add(House::Value(Some(&house)), Some(code), None, None);
                    }
                }
                Ok(())
            },
            wanted,
        )
        .await?;
        let raw = lock(&collector).raw(self.provider.name(), wanted);
        Ok(raw)
    }

    /// `HydraAddressClient._list(path, **params)`.
    async fn hydra_list(&self, path: &str, extra: Params) -> Result<Vec<PyValue>, Error> {
        let mut all = params(vec![("pagination", s("false"))]);
        all.extend(extra);
        hydra_members(self.json("GET", path, &all, None).await?)
    }

    async fn hydra_street(
        &self,
        refs: &[String],
        wanted: Option<&[String]>,
    ) -> Result<PyValue, Error> {
        let endpoint = self.provider.hydra_endpoint().unwrap_or("pw_accounts");
        let mut collector = HouseCollector::new();
        for r in refs {
            let Some((city_id, street_id)) = r.split_once(':') else {
                return Err(Error::new(
                    "ValueError",
                    "not enough values to unpack (expected 2, got 1)",
                ));
            };
            let rows = self
                .hydra_list(
                    endpoint,
                    params(vec![("city.id", s(city_id)), ("street.id", s(street_id))]),
                )
                .await?;
            let mut current = std::mem::take(&mut collector);
            collector = self
                .blocking(move || {
                    hydra_rows(&mut current, &rows)?;
                    Ok(current)
                })
                .await?;
        }
        Ok(collector.raw(self.provider.name(), wanted))
    }

    /// `PoltavaAddressClient._search(**payload)`: a list.
    async fn poltava_search(&self, payload: Vec<(&str, PyValue)>) -> Result<Vec<PyValue>, Error> {
        let payload = PyValue::Dict(
            payload
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        );
        let form = params(vec![("disconn", s(dumps(&payload)))]);
        match self
            .json(
                "POST",
                "search-disconnection-cabinet.php",
                &Vec::new(),
                Some(&form),
            )
            .await?
            .into_list()
        {
            Ok(items) => Ok(items),
            Err(_) => Err(fetch_error("Полтаваобленерго: некоректний перелік")),
        }
    }

    async fn poltava_catalog(&self) -> Result<PyValue, Error> {
        let builder = Mutex::new(CatalogBuilder::new());
        let branches: Vec<i64> = POLTAVA_BRANCHES.iter().map(|(b, _)| *b).collect();
        let found = self
            .map(branches, |branch| async move {
                let cities = self
                    .poltava_search(vec![
                        ("operation_type", s("city")),
                        ("filial_id", PyValue::Int(PyInt::Small(branch))),
                    ])
                    .await?;
                Ok(cities
                    .into_iter()
                    .map(|city| (branch, city))
                    .collect::<Vec<_>>())
            })
            .await?;
        let found: Vec<(i64, PyValue)> = found.into_iter().flatten().collect();
        for (branch, city) in &found {
            let name = clean(get(city, "instance_name")?);
            if name.ends_with(" _") || name == "_" {
                continue;
            }
            let key = format!("{branch}:{}", py_str(item(city, "instance_id")?));
            let qualifier = POLTAVA_BRANCHES
                .iter()
                .find(|(b, _)| b == branch)
                .map_or("", |(_, q)| q);
            lock(&builder).settlement(&s(key), Some(&s(name)), Some(&s(qualifier)));
        }
        let builder_ref = &builder;
        self.map(found, |(branch, city)| async move {
            let key = format!("{branch}:{}", py_str(item(&city, "instance_id")?));
            let city_id = item(&city, "instance_id")?.clone();
            let streets = self
                .poltava_search(vec![
                    ("operation_type", s("street")),
                    ("filial_id", PyValue::Int(PyInt::Small(branch))),
                    ("city_id", city_id),
                ])
                .await?;
            for street in streets {
                let name = get(&street, "instance_name")?;
                let r = format!(
                    "{key}:{}",
                    PyValue::Int(int(item(&street, "instance_id")?)?).py_str()
                );
                lock(builder_ref).street(&s(key.clone()), name, Some(&s(r)));
            }
            Ok(())
        })
        .await?;
        self.build(builder).await
    }

    async fn poltava_street(
        &self,
        refs: &[String],
        wanted: Option<&[String]>,
    ) -> Result<PyValue, Error> {
        let collector = Mutex::new(HouseCollector::new());
        let mut houses = Vec::new();
        for r in refs {
            let mut parts = Vec::new();
            for part in r.split(':') {
                if parts.len() == 3 {
                    int(&s(part))?;
                    return Err(Error::new(
                        "ValueError",
                        "too many values to unpack (expected 3)",
                    ));
                }
                parts.push(PyValue::Int(int(&s(part))?));
            }
            let [branch, city, street_id] = <[PyValue; 3]>::try_from(parts).map_err(|p| {
                Error::new(
                    "ValueError",
                    format!("not enough values to unpack (expected 3, got {})", p.len()),
                )
            })?;
            let rows = self
                .poltava_search(vec![
                    ("operation_type", s("building")),
                    ("filial_id", branch),
                    ("city_id", city.clone()),
                    ("street_id", street_id.clone()),
                ])
                .await?;
            for row in rows {
                let raw = get(&row, "instance_name")?;
                let name = clean(raw);
                let raw = raw.map_or_else(|| "None".to_string(), py_str);
                houses.push(((city.clone(), street_id.clone(), raw), name));
            }
        }
        let collector_ref = &collector;
        self.houses(
            &collector,
            houses,
            |((city, street_id, raw), name)| async move {
                let payload = PyValue::Dict(
                    [("cityid", city), ("streerid", street_id), ("house", s(raw))]
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v))
                        .collect(),
                );
                let form = params(vec![("disconn", s(dumps(&payload)))]);
                let rows = self
                    .json(
                        "POST",
                        "disconnectinforesult-cabinet.php",
                        &Vec::new(),
                        Some(&form),
                    )
                    .await?;
                let row = match &rows {
                    PyValue::List(items) => match items.first() {
                        Some(row @ PyValue::Dict(_)) => row,
                        _ => {
                            return Err(fetch_error(
                                "Полтаваобленерго: некоректна відповідь будинку",
                            ));
                        }
                    },
                    _ => {
                        return Err(fetch_error(
                            "Полтаваобленерго: некоректна відповідь будинку",
                        ));
                    }
                };
                let code = gpv_code_of(get(row, "gp_qnum_1")?, get(row, "gp_qnum_2")?);
                let note = (code.is_none()
                    && clean(get(row, "fn_accident_message")?).contains("декілька підключень"))
                .then(|| s("За адресою кілька підключень; постачальник не називає спільної черги"));
                lock(collector_ref).add(
                    House::Value(Some(&s(name))),
                    code.as_deref(),
                    note.as_ref(),
                    None,
                );
                Ok(())
            },
            wanted,
        )
        .await?;
        let raw = lock(&collector).raw(self.provider.name(), wanted);
        Ok(raw)
    }

    /// `ZhytomyrAddressClient._page(**form)`: the page as cp1251 text.
    async fn zhytomyr_page(&self, form: Params) -> Result<String, Error> {
        let page = if form.is_empty() {
            self.request("GET", "", &Vec::new(), None).await?
        } else {
            self.request("POST", "", &Vec::new(), Some(&form)).await?
        };
        Ok(super::sheets::cp1251(&page.content))
    }

    async fn zhytomyr_catalog(&self) -> Result<PyValue, Error> {
        let builder = Mutex::new(CatalogBuilder::new());
        let districts = select_options(&self.zhytomyr_page(Vec::new()).await?, "rem_id")?;
        if districts.is_empty() {
            return Err(catalog_error("Житомиробленерго: перелік РЕМ не знайдено"));
        }
        let found = self
            .map(districts.clone(), |(district, _)| async move {
                let page = self
                    .zhytomyr_page(params(vec![("rem_id", s(district.clone()))]))
                    .await?;
                Ok(select_options(&page, "naspunkt_id")?
                    .into_iter()
                    .map(|(value, label)| (district.clone(), value, label))
                    .collect::<Vec<_>>())
            })
            .await?;
        let found: Vec<(String, String, String)> = found.into_iter().flatten().collect();
        for (district, value, label) in &found {
            let rem = districts
                .iter()
                .rev()
                .find(|(d, _)| d == district)
                .map_or("", |(_, r)| r.as_str());
            let qualifier = if rem.contains("РЕМ") {
                rem.to_string()
            } else {
                format!("{rem} РЕМ")
            };
            lock(&builder).settlement(
                &s(format!("{district}:{value}")),
                Some(&s(label.clone())),
                Some(&s(qualifier)),
            );
        }
        let builder_ref = &builder;
        self.map(found, |(district, value, _)| async move {
            let page = self
                .zhytomyr_page(params(vec![
                    ("rem_id", s(district.clone())),
                    ("naspunkt_id", s(value.clone())),
                ]))
                .await?;
            for (street_id, label) in select_options(&page, "vulica_id")? {
                lock(builder_ref).street(
                    &s(format!("{district}:{value}")),
                    Some(&s(label)),
                    Some(&s(format!("{district}:{value}:{street_id}"))),
                );
            }
            Ok(())
        })
        .await?;
        self.build(builder).await
    }

    async fn zhytomyr_street(
        &self,
        refs: &[String],
        wanted: Option<&[String]>,
    ) -> Result<PyValue, Error> {
        let mut collector = HouseCollector::new();
        for r in refs {
            let parts: Vec<&str> = r.split(':').collect();
            let [district, place, street_id] = parts[..] else {
                return Err(Error::new(
                    "ValueError",
                    match parts.len() {
                        n if n < 3 => format!("not enough values to unpack (expected 3, got {n})"),
                        _ => "too many values to unpack (expected 3)".to_string(),
                    },
                ));
            };
            let form = params(vec![
                ("rem_id", s(district)),
                ("naspunkt_id", s(place)),
                ("vulica_id", s(street_id)),
            ]);
            let page = self.zhytomyr_page(form).await?;
            let html = page.clone();
            let rows = self.blocking(move || html_rows(&html)).await?;
            let Some(header) = rows.iter().position(|row| {
                row.iter().any(|c| c == "Будинки") && row.iter().any(|c| c == "Черга")
            }) else {
                if text::no_records(&page) {
                    continue;
                }
                return Err(fetch_error("Житомиробленерго: таблицю черг не знайдено"));
            };
            let head = &rows[header];
            let (houses, queue, sub) = (
                index_of(head, "Будинки")?,
                index_of(head, "Черга")?,
                index_of(head, "Підчерга")?,
            );
            let note_column = head.iter().position(|c| c == "Примітка");
            for row in &rows[header + 1..] {
                if row.len() != head.len() {
                    break;
                }
                let code = gpv_code(&row[queue], Some(&row[sub]));
                let note = code.is_none().then(|| s(row[queue].clone()));
                let kind = note_column.map_or("", |i| row[i].as_str());
                let queues: Option<IndexMap<String, PyValue>> = (!kind.is_empty())
                    .then(|| [("Категорія".to_string(), s(kind))].into_iter().collect());
                for house in split_houses(&row[houses], ",")? {
                    collector.add(
                        House::Value(Some(&s(house))),
                        code.as_deref(),
                        note.as_ref(),
                        queues.as_ref(),
                    );
                }
            }
        }
        Ok(collector.raw(self.provider.name(), wanted))
    }

    /// `TableAddressClient._rows()` of the provider.
    pub(super) async fn table_rows(&self) -> Result<Vec<TableRow>, Error> {
        if self.provider == Provider::Khmelnytskyi {
            let page = self
                .request("GET", KHMELNYTSKYI_PAGE, &Vec::new(), None)
                .await?
                .text();
            let mut links: Vec<String> = Vec::new();
            // A link that `html.unescape`, `urljoin` or `urlsplit` refuses (`ValueError`) is
            // skipped: it cannot lead to the provider's table.
            for link in text::xlsx_links(&page) {
                let Ok(link) = py_html::unescape(&link) else {
                    continue;
                };
                if py_net::urlsplit::urlsplit(&link).is_err() {
                    continue;
                }
                let url = proxy_rs::port::api::urljoin(self.provider.base_url(), &link);
                let Ok(parts) = py_net::urlsplit::urlsplit(&url) else {
                    continue;
                };
                if parts.scheme == "https"
                    && matches!(
                        parts.hostname().as_deref(),
                        Some("hoe.com.ua" | "www.hoe.com.ua")
                    )
                    && !links.contains(&url)
                {
                    links.push(url);
                }
            }
            links.sort();
            if links.is_empty() {
                return Err(catalog_error(
                    "Хмельницькобленерго: таблиці черг на сторінці не знайдено",
                ));
            }
            if links.len() > 32 {
                return Err(catalog_error("Таблиця черг завелика"));
            }
            let mut out = Vec::new();
            for link in links {
                let content = self.request("GET", &link, &Vec::new(), None).await?.content;
                out.extend(self.blocking(move || parse_sheet(&content, &link)).await?);
                if out.len() > 500_000 {
                    return Err(catalog_error("Таблиця черг завелика"));
                }
            }
            return Ok(out);
        }
        let mut ids: Vec<String> = Vec::new();
        for page in ZAPORIZHZHIA_PAGES {
            let page = self.request("GET", page, &Vec::new(), None).await?.text();
            for id in text::sheet_ids(&page) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        if ids.is_empty() {
            return Err(catalog_error(
                "Запоріжжяобленерго: таблиці черг на сторінках не знайдено",
            ));
        }
        if ids.len() > 32 {
            return Err(catalog_error("Таблиця черг завелика"));
        }
        let sheets = self
            .map(ids, |id| async move {
                let url = format!("https://docs.google.com/spreadsheets/d/{id}/gviz/tq");
                let page = self
                    .request("GET", &url, &params(vec![("tqx", s("out:csv"))]), None)
                    .await?;
                self.blocking(move || csv_rows(&utf8_sig(&page.content)?))
                    .await
            })
            .await?;
        self.blocking(move || parse_sheets(&sheets)).await
    }
}
