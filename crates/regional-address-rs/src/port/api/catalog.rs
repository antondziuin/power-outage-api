//! `CatalogBuilder` (the settlements -> streets catalog with homonyms told apart) and
//! `HouseCollector` (a street's houses in the shape of DTEK's `getHomeNum` answer).

use indexmap::IndexMap;
use py_value::PyValue;

use super::text::{clean, py_str};
use super::{Error, catalog_error};

/// `CatalogBuilder`.
#[derive(Clone, Debug, Default)]
pub struct CatalogBuilder {
    settlements: IndexMap<String, (String, String)>,
    streets: IndexMap<String, IndexMap<String, Vec<String>>>,
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

fn list(items: impl IntoIterator<Item = String>) -> PyValue {
    PyValue::List(items.into_iter().map(PyValue::Str).collect())
}

impl CatalogBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// `settlement(key, name, qualifier)`: `str(key)`, `clean(name)`, `clean(qualifier)`.
    pub fn settlement(
        &mut self,
        key: &PyValue,
        name: Option<&PyValue>,
        qualifier: Option<&PyValue>,
    ) {
        let name = clean(name);
        if !name.is_empty() {
            let key = py_str(key);
            self.settlements
                .insert(key.clone(), (name, clean(qualifier)));
            self.streets.entry(key).or_default();
        }
    }

    /// `street(key, name, ref)`: the cleaned street name, or `None` for an unknown settlement
    /// or an empty name. `ref` (`str()`ed) is kept once per street.
    pub fn street(
        &mut self,
        key: &PyValue,
        name: Option<&PyValue>,
        r#ref: Option<&PyValue>,
    ) -> Option<String> {
        let key = py_str(key);
        let name = clean(name);
        if !self.settlements.contains_key(&key) || name.is_empty() {
            return None;
        }
        let refs = self
            .streets
            .entry(key)
            .or_default()
            .entry(name.clone())
            .or_default();
        if let Some(r) = r#ref.filter(|r| !matches!(r, PyValue::Null)) {
            let r = py_str(r);
            if !refs.contains(&r) {
                refs.push(r);
            }
        }
        Some(name)
    }

    /// `labels()`: a display name per settlement that has streets; homonyms get their
    /// qualifier, and a name still taken gets ` [key]`.
    pub fn labels(&self) -> IndexMap<String, String> {
        let listed: Vec<(&String, &(String, String))> = self
            .settlements
            .iter()
            .filter(|(key, _)| self.streets.get(*key).is_some_and(|s| !s.is_empty()))
            .collect();
        let count = |name: &str| listed.iter().filter(|(_, (n, _))| n == name).count();
        let mut sorted = listed.clone();
        sorted.sort_by(|a, b| (a.1, a.0).cmp(&(b.1, b.0)));
        let mut labels = IndexMap::new();
        let mut used: Vec<String> = Vec::new();
        for (key, (name, qualifier)) in sorted {
            let mut label = if count(name) > 1 && !qualifier.is_empty() {
                format!("{name} ({qualifier})")
            } else {
                name.clone()
            };
            if used.contains(&label) {
                label = format!("{label} [{key}]");
            }
            used.push(label.clone());
            labels.insert(key.clone(), label);
        }
        labels
    }

    /// `build()`: `{"streets", "address_catalog", "address_refs"?}`, or `AddressCatalogError`
    /// for an empty catalog.
    pub fn build(&self) -> Result<PyValue, Error> {
        let labels = self.labels();
        let mut catalog: IndexMap<String, PyValue> = IndexMap::new();
        let mut refs: IndexMap<String, PyValue> = IndexMap::new();
        let mut streets_text = Vec::new();
        for (key, streets) in &self.streets {
            if streets.is_empty() {
                continue;
            }
            let Some(label) = labels.get(key) else {
                return Err(Error::new("KeyError", py_text::repr(key)));
            };
            let mut names: Vec<&String> = streets.keys().collect();
            names.sort();
            catalog.insert(label.clone(), list(names.iter().map(|n| (*n).clone())));
            let with_refs: IndexMap<String, PyValue> = streets
                .iter()
                .filter(|(_, v)| !v.is_empty())
                .map(|(k, v)| (k.clone(), list(v.iter().cloned())))
                .collect();
            if !with_refs.is_empty() {
                refs.insert(label.clone(), PyValue::Dict(with_refs));
            }
        }
        if catalog.is_empty() {
            return Err(catalog_error(
                "Постачальник повернув порожній довідник адрес",
            ));
        }
        for (label, names) in &catalog {
            if let PyValue::List(items) = names {
                for street in items {
                    streets_text.push(format!("{label}, {}", street.py_str()));
                }
            }
        }
        let mut result = IndexMap::new();
        result.insert("streets".to_string(), list(streets_text));
        result.insert("address_catalog".to_string(), PyValue::Dict(catalog));
        if !refs.is_empty() {
            result.insert("address_refs".to_string(), PyValue::Dict(refs));
        }
        Ok(PyValue::Dict(result))
    }
}

/// A house of `HouseCollector.add`: a value, or `STREET_SCOPE` (the whole street, key `"-"`).
#[derive(Clone, Copy, Debug)]
pub enum House<'a> {
    Value(Option<&'a PyValue>),
    Street,
}

/// `HouseCollector`: `data` is the `getHomeNum` answer's `data`.
#[derive(Clone, Debug, Default)]
pub struct HouseCollector {
    pub data: IndexMap<String, PyValue>,
}

fn entry_mut<'a>(
    entry: &'a mut PyValue,
    key: &str,
    empty: impl FnOnce() -> PyValue,
) -> &'a mut PyValue {
    match entry {
        PyValue::Dict(map) => map.entry(key.to_string()).or_insert_with(empty),
        // INFALLIBLE: entries are dicts made by `add`.
        other => other,
    }
}

fn push_new(list: &mut PyValue, text: &str) {
    if let PyValue::List(items) = list
        && !items
            .iter()
            .any(|i| matches!(i, PyValue::Str(t) if t == text))
    {
        items.push(s(text));
    }
}

impl HouseCollector {
    pub fn new() -> Self {
        Self::default()
    }

    /// `_key(house)`.
    fn key(house: House<'_>) -> Option<String> {
        match house {
            House::Street => Some("-".into()),
            House::Value(value) => {
                let house = clean(value);
                (!house.is_empty() && house != "-" && house != "—" && house.chars().count() <= 120)
                    .then_some(house)
            }
        }
    }

    /// `add(house, code, note=note, queues=queues)`.
    pub fn add(
        &mut self,
        house: House<'_>,
        code: Option<&str>,
        note: Option<&PyValue>,
        queues: Option<&IndexMap<String, PyValue>>,
    ) {
        let Some(house) = Self::key(house) else {
            return;
        };
        let fresh = match self.data.get(&house) {
            None => true,
            Some(PyValue::Dict(map)) => map.contains_key("error"),
            Some(_) => true,
        };
        if fresh {
            let mut entry = IndexMap::new();
            entry.insert("sub_type_reason".to_string(), PyValue::List(Vec::new()));
            for k in ["sub_type", "start_date", "end_date"] {
                entry.insert(k.to_string(), s(""));
            }
            self.data.insert(house.clone(), PyValue::Dict(entry));
        }
        let Some(entry) = self.data.get_mut(&house) else {
            return;
        };
        if let Some(code) = code.filter(|c| !c.is_empty()) {
            push_new(
                entry_mut(entry, "sub_type_reason", || PyValue::List(Vec::new())),
                code,
            );
        }
        let note = clean(note);
        if !note.is_empty() {
            push_new(
                entry_mut(entry, "notes", || PyValue::List(Vec::new())),
                &note,
            );
        }
        for (name, value) in queues.into_iter().flatten() {
            let value = clean(Some(value));
            if !value.is_empty() {
                let queues = entry_mut(entry, "queues", || PyValue::Dict(IndexMap::new()));
                push_new(
                    entry_mut(queues, name, || PyValue::List(Vec::new())),
                    &value,
                );
            }
        }
    }

    /// `fail(house, error)`: a house listed without its queue (`error[:300]`).
    pub fn fail(&mut self, house: House<'_>, error: &str) {
        if let Some(house) = Self::key(house)
            && !self.data.contains_key(&house)
        {
            let mut entry = IndexMap::new();
            entry.insert(
                "error".to_string(),
                s(&error.chars().take(300).collect::<String>()),
            );
            self.data.insert(house, PyValue::Dict(entry));
        }
    }

    /// `raw(provider, requested)`.
    pub fn raw(&self, provider: &str, requested: Option<&[String]>) -> PyValue {
        let mut out = IndexMap::new();
        out.insert("result".to_string(), PyValue::Bool(true));
        out.insert("provider".to_string(), s(provider));
        out.insert("data".to_string(), PyValue::Dict(self.data.clone()));
        if let Some(requested) = requested {
            let mut sorted = requested.to_vec();
            sorted.sort();
            out.insert("requested_buildings".to_string(), list(sorted));
        }
        PyValue::Dict(out)
    }
}

/// `hydra_members(value)`: the `hydra:member` (else `member`) list of a dict, or the list
/// itself; every item a dict.
pub fn hydra_members(value: PyValue) -> Result<Vec<PyValue>, Error> {
    let value = match value.into_dict() {
        Ok(mut map) => match map.swap_remove("hydra:member") {
            Some(v) => v,
            None => map.swap_remove("member").unwrap_or(PyValue::Null),
        },
        Err(other) => other,
    };
    match value.into_list() {
        Ok(items) if items.iter().all(|i| matches!(i, PyValue::Dict(_))) => Ok(items),
        _ => Err(catalog_error("Постачальник повернув некоректний перелік")),
    }
}
