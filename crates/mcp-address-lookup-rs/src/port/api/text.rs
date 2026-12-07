//! The query and address text rules of `app/mcp_address_lookup.py`: words, house numbers,
//! settlements, street names, the conversational fillers and `difflib.SequenceMatcher.ratio`.

use super::Error;
use num_bigint::BigInt;
use py_re::{IGNORECASE as I, NOFLAG, Regex};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

/// A pattern of the original, compiled once (its text is CPython's, checked by tests/api.rs).
pub struct Pattern(LazyLock<Regex>, pub &'static str, pub bool);

macro_rules! pattern {
    ($name:ident, $flags:expr, $($text:expr),+) => {
        pub static $name: Pattern = Pattern(
            LazyLock::new(|| {
                // INFALLIBLE: the pattern texts are fixed and compiled by the tests.
                Regex::new(concat!($($text),+), $flags).expect("a valid pattern")
            }),
            concat!($($text),+),
            $flags.ignore_case,
        );
    };
}

impl std::ops::Deref for Pattern {
    type Target = Regex;
    fn deref(&self) -> &Regex {
        &self.0
    }
}

macro_rules! adj {
    () => {
        r"київськ[а-яіїєґ]*|киевск[а-яіїєґ]*|дніпропетровськ[а-яіїєґ]*|днепропетровск[а-яіїєґ]*|одеськ[а-яіїєґ]*|одесск[а-яіїєґ]*|донецьк[а-яіїєґ]*|донецк[а-яіїєґ]*|миколаївськ[а-яіїєґ]*|николаевск[а-яіїєґ]*"
    };
}
pattern!(
    OBLAST,
    I,
    r"\b(?P<adj>",
    adj!(),
    r")\s+обл(?:асть|\.)?(?!\w)|\bобл(?:асть|\.)?\s+(?P<adj2>",
    adj!(),
    r")\b"
);
pattern!(
    LEADING,
    I,
    r"^\s*(?:(?:покажи|покажіть|дай|дайте|додай|додайте|добавь|добавьте|перевір|перевірте|скажи|скажіть|який|яка|какой|де|коли)\b\s+)?",
    r"(?:(?:мені|нам|будь\s+ласка|пожалуйста)\b\s+)?",
    r"(?:(?:вчорашній|вчерашний|сьогоднішній|сегодняшний|завтрашній|завтрашний|тижневий|недельный|поточний|актуальний)\b\s+)?",
    r"(?:(?:графік|график|розклад|групу|группу|група|группа|чергу|очередь|черга|відключення|отключения|світло|свет|адресу|адрес|адреса)\b\s+)+",
    r"(?:(?:по\s+адресу|за\s+адресою|по\s+адресі|адреса|адрес|на|по|за|для|у|в)\b\s+)?"
);
pattern!(
    TRAILING,
    I,
    r"\s*(?:[-–—,:]+\s*|\s+)(?:покажи|покажіть|дай|дайте|який|какой|графік|график|розклад|будь\s+ласка|пожалуйста)\b",
    r"(?:\s+[а-яіїєґa-z0-9_.\-]+){0,4}\s*$"
);
pattern!(
    HOUSE,
    I,
    r"(?:^|[\s,]|(?<=[а-яіїєґa-z])-)(?:(?:буд(?:инок)?|д(?:ом)?)\.?\s*)?",
    r"(?P<house>\d+(?:\s*[а-яіїєґa-z])?",
    r"(?:\s*[/\-\\]\s*(?:\d+(?:\s*[а-яіїєґa-z])?|[а-яіїєґa-z])){0,4}",
    r"(?:\s*[/\-\\,]?\s*(?:корпус|корп|к)\.?\s*\d+(?:\s*[а-яіїєґa-z])?)?)",
    r"(?:\s*,\s*(?:(?:кв(?:артира)?|ап)\.?\s*)?\d+)?\s*$"
);
pattern!(PROSPECT, I, r"\bпр[-–]т\b");
pattern!(BOULEVARD, I, r"\bб[-–]р\b");
pattern!(VILLAGE, I, r"\bс[-–]ще\b");
pattern!(WORD, NOFLAG, r"[^\W_]+");
pattern!(SPACES, NOFLAG, r"\s+");
pattern!(
    SECTION,
    NOFLAG,
    r"(?<=[\dа-яіїєґa-z])[/\-\\,]?(?:корпус|корп|к)\.?(?=\d)"
);
pattern!(
    LETTER,
    NOFLAG,
    r"(?<=\d)[/\-\\](?=[а-яіїєґa-z](?:к\d+[а-яіїєґa-z]?)?$)"
);
pattern!(DIGITS, NOFLAG, r"\d+");
pattern!(
    DISTRICT,
    I,
    r"\b[^\W\d_]+(?:ський|цький|ский|ской)\s+(?:район|р-н)\b\.?"
);
pattern!(NAME_PARTS, NOFLAG, r"\s+(?:та|і)\s+");

/// Every pattern of the module, for the test that compares their texts with the original's.
pub fn patterns() -> [&'static Pattern; 14] {
    [
        &OBLAST,
        &LEADING,
        &TRAILING,
        &HOUSE,
        &PROSPECT,
        &BOULEVARD,
        &VILLAGE,
        &WORD,
        &SPACES,
        &SECTION,
        &LETTER,
        &DIGITS,
        &DISTRICT,
        &NAME_PARTS,
    ]
}

const TYPES_TEXT: &str = "вул:вулиця вулиця:вулиця ул:вулиця улица:вулиця ш:шосе шосе:шосе шоссе:шосе \
    пр:проспект просп:проспект проспект:проспект пров:провулок провулок:провулок пер:провулок \
    переулок:провулок бульв:бульвар бул:бульвар бульвар:бульвар пл:площа площа:площа площадь:площа \
    майдан:площа узвіз:узвіз набережна:набережна наб:набережна проїзд:проїзд тупик:тупик алея:алея";
const SETTLEMENT_TYPES: &str = "м місто г город с село смт селище ще";
const ALIASES_TEXT: &str = "киев:київ одесса:одеса днепр:дніпро николаев:миколаїв ирпень:ірпінь \
    борисполь:бориспіль бровары:бровари вышгород:вишгород вишневое:вишневе фастов:фастів \
    обухов:обухів белая:біла церковь:церква черноморск:чорноморськ измаил:ізмаїл подольск:подільськ \
    беляевка:біляївка каменское:кам кривой:кривий рог:ріг дніпропетровськ:дніпро днепропетровск:дніпро \
    краматорск:краматорськ славянск:слов покровск:покровськ доброполье:добропілля";
/// `_OBLAST_SOURCES` in the original's order.
const OBLAST_SOURCES: [(&str, &str); 10] = [
    ("київська", "dtek-kyiv-oblast"),
    ("киевская", "dtek-kyiv-oblast"),
    ("дніпропетровська", "dtek-dnipro"),
    ("днепропетровская", "dtek-dnipro"),
    ("одеська", "dtek-odesa"),
    ("одесская", "dtek-odesa"),
    ("донецька", "dtek-donetsk"),
    ("донецкая", "dtek-donetsk"),
    ("миколаївська", "mykolaiv"),
    ("николаевская", "mykolaiv"),
];
const GIVEN_NAMES: &str = "івана леоніда тараса богдана володимира олександра миколи петра павла \
    василя григорія михайла євгена андрія юрія симона сімона вікентія дмитра степана романа \
    ярослава костянтина валерія сергія віктора ігоря олега максима данила ничипора антона якова \
    федора олени лесі марії ольги ніни ганни наталії катерини софії";

fn pairs(text: &'static str) -> HashMap<&'static str, &'static str> {
    text.split_whitespace()
        .filter_map(|pair| pair.split_once(':'))
        .collect()
}

static TYPES: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| pairs(TYPES_TEXT));
static ALIASES: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| pairs(ALIASES_TEXT));

/// `_SETTLEMENT_ALIASES.get(word, word)`.
pub fn alias(word: &str) -> &str {
    ALIASES.get(word).copied().unwrap_or(word)
}

fn settlement_type(word: &str) -> bool {
    SETTLEMENT_TYPES.split(' ').any(|t| t == word)
}

/// `_words(value)`: NFKC, casefolded words of letters and digits, with the hyphenated
/// abbreviations of a prospect, boulevard and village spelt out.
pub fn words(value: &str) -> Vec<String> {
    let value = PROSPECT.sub(value, "проспект");
    let value = BOULEVARD.sub(&value, "бульвар");
    let value = VILLAGE.sub(&value, "селище");
    WORD.findall(&py_case::casefold(&py_unicodedata::nfkc(&value)))
}

/// `normalized_building(value)`: 61/А == 61А, 27/к.2 == 27 к2 == 27 корп. 2, but 61/1 != 611.
pub fn normalized_building(value: &str) -> String {
    let value = SPACES.sub(&py_case::casefold(&py_unicodedata::nfkc(value)), "");
    let value = SECTION.sub(&value, "к");
    LETTER.sub(&value, "")
}

/// `int(number[0])` of `re.match(r"\d+", text)`, with `int()`'s `ValueError` past 4300 digits.
fn int_of(found: &py_re::Match) -> Result<BigInt, Error> {
    let number = py_value::int_from_str(found.as_str())?;
    // INFALLIBLE: an int's decimal text parses.
    Ok(number.to_string().parse().unwrap_or_default())
}

/// The first element of `_building_order`: the house number, or `float("inf")` without one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Number {
    Int(BigInt),
    Inf,
}

/// `_building_order(building)`: natural house order (1, 2, 10, 100/А).
pub fn building_order(building: &str) -> Result<(Number, String, String), Error> {
    let normalized = normalized_building(building);
    let number = match DIGITS.match_start(&normalized) {
        Some(found) => Number::Int(int_of(&found)?),
        None => Number::Inf,
    };
    Ok((number, normalized, building.to_string()))
}

/// `_house_rank(wanted, building)`: `(tier, distance, -similarity)` of a cached house near the
/// wanted one, `None` when it is not offered.
pub fn house_rank(wanted: &str, building: &str) -> Result<Option<(i64, i64, f64)>, Error> {
    let actual = normalized_building(building);
    if actual == wanted {
        return Ok(Some((0, 0, 0.0)));
    }
    let (wanted_number, actual_number) = (DIGITS.match_start(wanted), DIGITS.match_start(&actual));
    let (Some(a), Some(b)) = (wanted_number, actual_number) else {
        return Ok(None);
    };
    let distance = (int_of(&a)? - int_of(&b)?).magnitude().clone();
    if distance > super::MAX_SUGGESTED_HOUSE_DISTANCE.into() {
        return Ok(None);
    }
    let distance = i64::try_from(&distance).unwrap_or(i64::MAX);
    let tier = if distance == 0 { 1 } else { 2 };
    Ok(Some((tier, distance, -ratio(wanted, &actual))))
}

/// `_partial_street(query_name, street)`: a street named without a first name or title.
pub fn partial_street(query_name: &[String], street: &str) -> bool {
    let ordered: Vec<String> = (words(street).into_iter())
        .filter(|w| !TYPES.contains_key(w.as_str()))
        .collect();
    let query: HashSet<&str> = query_name.iter().map(String::as_str).collect();
    let given = |w: &String| GIVEN_NAMES.split_whitespace().any(|g| g == w);
    let head = match ordered.as_slice() {
        [first, second, ..] if given(first) => Some(second),
        [first, ..] => Some(first),
        [] => None,
    };
    let all: HashSet<&str> = ordered.iter().map(String::as_str).collect();
    query_name.len() < ordered.len()
        && head.is_some_and(|h| query_name.contains(h))
        && query.is_subset(&all)
        && query_name.iter().all(|w| w.chars().count() >= 3)
        && (all.difference(&query)).all(|w| py_unicodedata::str_is_alpha(w))
}

/// `_settlement(value)`: the words of a settlement without its type, Russian names in Ukrainian.
pub fn settlement(value: &str) -> Vec<String> {
    (words(value).iter())
        .filter(|w| !settlement_type(w))
        .map(|w| alias(w).to_string())
        .collect()
}

/// `_strip_oblasts(value)`: the text without named oblasts, and the sources they select.
pub fn strip_oblasts(value: &str) -> (String, BTreeSet<&'static str>) {
    let mut sources = BTreeSet::new();
    let cleaned = OBLAST.replace_all(value, |found| {
        let adj = found.name("adj").filter(|a| !a.is_empty());
        let adj = py_case::casefold(adj.or(found.name("adj2")).unwrap_or(""));
        let head = |s: &str| s.chars().take(6).collect::<String>();
        for (prefix, source_id) in OBLAST_SOURCES {
            if head(&adj) == head(prefix) {
                sources.insert(source_id);
            }
        }
        " ".to_string()
    });
    (cleaned, sources)
}

/// `_clean_query(value)`: the address without oblasts, districts and conversational words.
pub fn clean_query(value: &str) -> (String, BTreeSet<&'static str>) {
    let (cleaned, sources) = strip_oblasts(value);
    let mut cleaned = DISTRICT.sub(&cleaned, " ");
    let without_trailing = TRAILING.sub(&cleaned, "");
    if !py_text::strip(&without_trailing).is_empty() {
        cleaned = without_trailing;
    }
    let without_leading = LEADING.sub(&cleaned, "");
    if !py_text::strip(&without_leading).is_empty()
        && without_leading.chars().any(py_unicodedata::is_alpha)
    {
        cleaned = without_leading;
    }
    (cleaned, sources)
}

/// `_street(value)`: the sorted name words and the set of street types.
pub fn street(value: &str) -> (Vec<String>, BTreeSet<&'static str>) {
    let words = words(value);
    let mut names: Vec<String> = (words.iter())
        .filter(|w| !TYPES.contains_key(w.as_str()))
        .cloned()
        .collect();
    names.sort();
    let types = words.iter().filter_map(|w| TYPES.get(w.as_str()).copied());
    (names, types.collect())
}

/// `SequenceMatcher(None, a, b).ratio()` (autojunk on: popular characters of a `b` of 200 or
/// more are left out of the index, but not treated as junk).
pub fn ratio(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
    for (j, c) in b.iter().enumerate() {
        b2j.entry(*c).or_default().push(j);
    }
    if b.len() >= 200 {
        let ntest = b.len() / 100 + 1;
        b2j.retain(|_, indices| indices.len() <= ntest);
    }
    let matches = matching(&a, &b, &b2j, (0, a.len(), 0, b.len()));
    match a.len() + b.len() {
        0 => 1.0,
        length => 2.0 * matches as f64 / length as f64,
    }
}

/// The total size of `get_matching_blocks()` within the given ranges.
fn matching(
    a: &[char],
    b: &[char],
    b2j: &HashMap<char, Vec<usize>>,
    (alo, ahi, blo, bhi): (usize, usize, usize, usize),
) -> usize {
    let (i, j, k) = longest_match(a, b, b2j, alo, ahi, blo, bhi);
    if k == 0 {
        return 0;
    }
    let mut total = k;
    if alo < i && blo < j {
        total += matching(a, b, b2j, (alo, i, blo, j));
    }
    if i + k < ahi && j + k < bhi {
        total += matching(a, b, b2j, (i + k, ahi, j + k, bhi));
    }
    total
}

/// `find_longest_match` without junk.
fn longest_match(
    a: &[char],
    b: &[char],
    b2j: &HashMap<char, Vec<usize>>,
    alo: usize,
    ahi: usize,
    blo: usize,
    bhi: usize,
) -> (usize, usize, usize) {
    let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0);
    let mut j2len: HashMap<usize, usize> = HashMap::new();
    for (i, c) in a.iter().enumerate().take(ahi).skip(alo) {
        let mut next = HashMap::new();
        for &j in b2j.get(c).map_or(&[][..], Vec::as_slice) {
            if j < blo {
                continue;
            }
            if j >= bhi {
                break;
            }
            let k = j
                .checked_sub(1)
                .and_then(|p| j2len.get(&p))
                .copied()
                .unwrap_or(0)
                + 1;
            next.insert(j, k);
            if k > bestsize {
                (besti, bestj, bestsize) = (i + 1 - k, j + 1 - k, k);
            }
        }
        j2len = next;
    }
    while besti > alo && bestj > blo && a[besti - 1] == b[bestj - 1] {
        (besti, bestj, bestsize) = (besti - 1, bestj - 1, bestsize + 1);
    }
    while besti + bestsize < ahi
        && bestj + bestsize < bhi
        && a[besti + bestsize] == b[bestj + bestsize]
    {
        bestsize += 1;
    }
    (besti, bestj, bestsize)
}
