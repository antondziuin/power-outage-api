//! The probes of stage O step O2 (rust/notes/stage-o-plan.md O2.2 items 4-6): what the core does
//! with floats in SQLite, with zone rules and with gzip, run on Windows x64 and on the aarch64
//! host, whose outputs must be equal.
//!
//! ```text
//! o2_probes float                       # JSON: the count and a SHA-256 of every result
//! o2_probes tz <zone> <from> <to>       # JSON: the zone's transitions and offsets, years from..=to
//! o2_probes gzip <in> <out>             # <out> = the core's gzip of <in> (level 5, mtime 0)
//! o2_probes sha256 <file>               # the probe's own SHA-256 of a file (its tests)
//! ```
//!
//! An example of rust/app, so it links the core's own crates with the core's features and
//! `Cargo.lock`: the bundled SQLite of `libsqlite3-sys` through `rusqlite`, `jiff` with
//! `tzdb-bundle-always` (no system zoneinfo), and `core_runtime::gzip::compress`, the function the
//! integration routes compress with. Examples are not part of the release binary, so the probe
//! cannot change it. deploy/o2_bundle.py builds it for both targets.

use std::fmt::Write as _;
use std::process::ExitCode;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rusqlite::Connection;

/// About 10^6 seeded doubles (the edge values below come first).
const FLOAT_COUNT: usize = 1_000_000;
const FLOAT_SEED: u64 = 0x4f32_5052_4f42_4553;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["float"] => float_probe(FLOAT_COUNT),
        ["tz", zone, from, to] => tz_probe(zone, from, to),
        ["gzip", input, output] => gzip_probe(input, output),
        ["sha256", input] => std::fs::read(input)
            .map(|data| {
                let mut hash = Sha256::new();
                hash.update(&data);
                hash.hex()
            })
            .map_err(|e| format!("{input}: {e}")),
        _ => Err(
            "usage: o2_probes float | tz <zone> <from-year> <to-year> | gzip <in> <out> | sha256 <file>"
                .into(),
        ),
    };
    match result {
        Ok(text) => {
            if !text.is_empty() {
                println!("{text}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("o2_probes: {error}");
            ExitCode::from(2)
        }
    }
}

// ---------- float: SQLite's own conversions ----------

/// splitmix64: the same sequence on every target.
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Values and texts that sit on the edges of SQLite's conversions.
fn edge_values() -> Vec<(f64, String)> {
    let mut out: Vec<(f64, String)> = [
        0.0,
        -0.0,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
        -f64::from_bits(1),
        f64::MAX,
        f64::MIN,
        0.1,
        0.2,
        0.3,
        0.1 + 0.2,
        1.0 / 3.0,
        4.35,
        2f64.powi(53),
        2f64.powi(53) + 2.0,
        1e15,
        1e16,
        1e17,
        1e22,
        1e23,
        123_456_789_012_345_680.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ]
    .iter()
    .map(|x| (*x, format!("{x:e}")))
    .collect();
    for text in [
        "1e-400",
        "1e400",
        "-0",
        " 12.5 ",
        "12.5abc",
        "0x10",
        ".5",
        "5.",
        "9007199254740993",
        "1.7976931348623159e308",
        "2.2250738585072011e-308",
        "2.4703282292062328e-324",
        "0.30000000000000004441",
        "123456789012345678901234567890",
        "4.35",
        "1e23",
    ] {
        out.push((text.trim().parse::<f64>().unwrap_or(0.0), text.to_string()));
    }
    out
}

/// One seeded value and a text for `CAST(text AS REAL)`: random bit patterns (finite), decimal
/// texts of 1-17 digits with an exponent, and data-like values with a few decimals.
fn seeded_value(rng: &mut Seeded, i: usize) -> (f64, String) {
    match i % 3 {
        0 => loop {
            let x = f64::from_bits(rng.next());
            if x.is_finite() {
                break (x, format!("{x:e}"));
            }
        },
        1 => {
            let digits = 1 + rng.below(17) as u32;
            let mantissa = rng.below(10u64.pow(digits));
            let exponent = rng.below(61) as i64 - 30;
            let sign = if rng.below(2) == 0 { "" } else { "-" };
            let point = rng.below(u64::from(digits) + 1) as usize;
            let mut text = format!("{mantissa:0width$}", width = digits as usize);
            text.insert(point, '.');
            let text = format!("{sign}{text}e{exponent}");
            (text.parse::<f64>().unwrap_or(0.0), text)
        }
        _ => {
            let scale = 10f64.powi(rng.below(7) as i32);
            let sign = if rng.below(4) == 0 { -1.0 } else { 1.0 };
            let x = sign * rng.below(10_000_000) as f64 / scale;
            (x, format!("{x}"))
        }
    }
}

fn float_probe(count: usize) -> Result<String, String> {
    let error = |e: rusqlite::Error| e.to_string();
    let mut db = Connection::open_in_memory().map_err(error)?;
    db.execute_batch("CREATE TABLE t(i INTEGER PRIMARY KEY, x REAL, s TEXT)")
        .map_err(error)?;
    let mut values = edge_values();
    let mut rng = Seeded(FLOAT_SEED);
    let mut i = 0;
    while values.len() < count {
        values.push(seeded_value(&mut rng, i));
        i += 1;
    }
    {
        let tx = db.transaction().map_err(error)?;
        {
            let mut insert = tx
                .prepare("INSERT INTO t(i, x, s) VALUES (?1, ?2, ?3)")
                .map_err(error)?;
            for (index, (x, s)) in values.iter().enumerate() {
                insert
                    .execute(rusqlite::params![index as i64, x, s])
                    .map_err(error)?;
            }
        }
        tx.commit().map_err(error)?;
    }
    let version: String = db
        .query_row("SELECT sqlite_version()", [], |row| row.get(0))
        .map_err(error)?;
    let mut statement = db
        .prepare(
            "SELECT x, CAST(x AS TEXT), printf('%.17g', x), CAST(CAST(x AS TEXT) AS REAL), \
             CAST(printf('%.17g', x) AS REAL), CAST(s AS REAL) FROM t ORDER BY i",
        )
        .map_err(error)?;
    let mut rows = statement.query([]).map_err(error)?;
    let mut hash = Sha256::new();
    let (mut rows_seen, mut cast_misses, mut printf_misses) = (0usize, 0usize, 0usize);
    while let Some(row) = rows.next().map_err(error)? {
        let x: Option<f64> = row.get(0).map_err(error)?;
        let cast: Option<String> = row.get(1).map_err(error)?;
        let printf: Option<String> = row.get(2).map_err(error)?;
        let reals: [Option<f64>; 3] = [
            row.get(3).map_err(error)?,
            row.get(4).map_err(error)?,
            row.get(5).map_err(error)?,
        ];
        for text in [&cast, &printf] {
            match text {
                Some(text) => {
                    hash.update(&[1]);
                    hash.update(text.as_bytes());
                    hash.update(&[0]);
                }
                None => hash.update(&[2]),
            }
        }
        for real in reals {
            match real {
                Some(real) => {
                    hash.update(&[3]);
                    hash.update(&real.to_bits().to_le_bytes());
                }
                None => hash.update(&[4]),
            }
        }
        let same = |a: Option<f64>| a.map(f64::to_bits) == x.map(f64::to_bits);
        cast_misses += usize::from(!same(reals[0]));
        printf_misses += usize::from(!same(reals[1]));
        rows_seen += 1;
    }
    Ok(format!(
        "{{\"probe\":\"float\",\"count\":{rows_seen},\"seed\":\"{FLOAT_SEED:#018x}\",\"sqlite\":\"{version}\",\
         \"sha256\":\"{}\",\"cast_text_roundtrip_misses\":{cast_misses},\"printf17_roundtrip_misses\":{printf_misses}}}",
        hash.hex()
    ))
}

// ---------- tz: jiff's bundled zone rules ----------

fn tz_probe(zone: &str, from: &str, to: &str) -> Result<String, String> {
    let from: i16 = from.parse().map_err(|_| format!("not a year: {from}"))?;
    let to: i16 = to.parse().map_err(|_| format!("not a year: {to}"))?;
    if !(1900..=2200).contains(&from) || to < from || to > 2200 {
        return Err(format!("years {from}..={to} are out of range"));
    }
    let tz = jiff::tz::db().get(zone).map_err(|e| e.to_string())?;
    let start = jiff::civil::date(from, 1, 1)
        .to_zoned(TimeZone::UTC)
        .map_err(|e| e.to_string())?
        .timestamp();
    let end = jiff::civil::date(to + 1, 1, 1)
        .to_zoned(TimeZone::UTC)
        .map_err(|e| e.to_string())?
        .timestamp();
    let mut out = String::new();
    let _ = write!(
        out,
        "{{\"probe\":\"tz\",\"zone\":\"{zone}\",\"from\":{from},\"to\":{to},\"transitions\":["
    );
    let before = Timestamp::from_second(start.as_second() - 1).map_err(|e| e.to_string())?;
    let mut first = true;
    for transition in tz.following(before) {
        let at = transition.timestamp();
        if at >= end {
            break;
        }
        let previous = Timestamp::from_second(at.as_second() - 1).map_err(|e| e.to_string())?;
        let _ = write!(
            out,
            "{}{{\"at\":{},\"utc\":\"{}\",\"offset\":{},\"before\":{},\"abbreviation\":\"{}\",\"dst\":{}}}",
            if first { "" } else { "," },
            at.as_second(),
            at,
            transition.offset().seconds(),
            tz.to_offset(previous).seconds(),
            transition.abbreviation(),
            transition.dst().is_dst()
        );
        first = false;
    }
    out.push_str("],\"instants\":[");
    let mut first = true;
    for year in from..=to {
        for month in 1..=12i8 {
            for (day, hour) in [(1i8, 0i8), (15, 12)] {
                let at = jiff::civil::date(year, month, day)
                    .at(hour, 0, 0, 0)
                    .to_zoned(TimeZone::UTC)
                    .map_err(|e| e.to_string())?
                    .timestamp();
                let _ = write!(
                    out,
                    "{}[{},{}]",
                    if first { "" } else { "," },
                    at.as_second(),
                    tz.to_offset(at).seconds()
                );
                first = false;
            }
        }
    }
    // The zone `TimeZone::system()` gives (the core's local time, logging.rs): `TZ`, else the
    // system's setting. Reported, not compared: it is the host's.
    let system = TimeZone::system();
    let _ = write!(
        out,
        "],\"system\":{{\"name\":\"{}\",\"equal_to_zone\":{}}}}}",
        system.iana_name().unwrap_or("").replace('"', ""),
        system.iana_name() == Some(zone)
    );
    Ok(out)
}

// ---------- gzip: the integration routes' compression ----------

fn gzip_probe(input: &str, output: &str) -> Result<String, String> {
    let data = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
    let packed = core_runtime::gzip::compress(&data, core_runtime::gzip::GZIP_LEVEL)
        .map_err(|e| e.to_string())?;
    std::fs::write(output, packed).map_err(|e| format!("{output}: {e}"))?;
    Ok(String::new())
}

// ---------- SHA-256 (FIPS 180-4), so the probe needs no crate beyond the core's ----------

struct Sha256 {
    state: [u32; 8],
    buffer: Vec<u8>,
    length: u64,
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    fn new() -> Self {
        Sha256 {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: Vec::with_capacity(128),
            length: 0,
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        self.buffer.extend_from_slice(data);
        let whole = self.buffer.len() / 64 * 64;
        let blocks: Vec<u8> = self.buffer.drain(..whole).collect();
        for block in blocks.as_chunks::<64>().0 {
            self.compress(block);
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (k, wi) in K.iter().zip(w) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(*k)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (state, value) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *state = state.wrapping_add(value);
        }
    }

    fn hex(mut self) -> String {
        let bits = self.length.wrapping_mul(8);
        let mut tail = vec![0x80u8];
        while (self.buffer.len() + tail.len()) % 64 != 56 {
            tail.push(0);
        }
        tail.extend_from_slice(&bits.to_be_bytes());
        let length = self.length;
        self.update(&tail);
        self.length = length;
        self.state
            .iter()
            .map(|word| format!("{word:08x}"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(data: &[u8]) -> String {
        let mut hash = Sha256::new();
        hash.update(data);
        hash.hex()
    }

    #[test]
    fn sha256_known_answers() {
        assert_eq!(
            digest(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            digest(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut split = Sha256::new();
        for chunk in vec![b'a'; 1_000_000].chunks(997) {
            split.update(chunk);
        }
        assert_eq!(
            split.hex(),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn splitmix64_is_the_published_sequence() {
        // splitmix64 seeded with 0 (Vigna's reference implementation).
        let mut rng = Seeded(0);
        assert_eq!(rng.next(), 0xe220_a839_7b1d_cdaf);
        assert_eq!(rng.next(), 0x6e78_9e6a_a1b9_65f4);
    }

    #[test]
    fn float_probe_is_repeatable_and_counts_every_value() {
        let first = float_probe(2_000).unwrap_or_default();
        assert_eq!(first, float_probe(2_000).unwrap_or_default());
        assert!(first.contains("\"count\":2000,"), "{first}");
        assert!(first.contains("\"sqlite\":\"3.50.2\""), "{first}");
        assert_ne!(first, float_probe(2_001).unwrap_or_default());
        // Every result is in the hash (Windows x64, x86_64 Linux and, by O2, aarch64 agree).
        assert!(
            first.contains(
                "\"sha256\":\"fe3817a4b23b4d30964a66efc9c6abfb87fac405631e5ec6e92905a569cfdeac\""
            ),
            "{first}"
        );
    }

    #[test]
    fn tz_probe_lists_the_kyiv_transitions_of_the_bundled_rules() {
        let text = tz_probe("Europe/Kyiv", "2025", "2028").unwrap_or_default();
        assert_eq!(text.matches("\"abbreviation\":").count(), 8, "{text}");
        assert!(text.contains(
            "{\"at\":1743296400,\"utc\":\"2025-03-30T01:00:00Z\",\"offset\":10800,\"before\":7200,\
             \"abbreviation\":\"EEST\",\"dst\":true}"
        ));
        assert!(
            text.contains("\"at\":1856394000,\"utc\":\"2028-10-29T01:00:00Z\",\"offset\":7200")
        );
        // Two instants a month, each `[second,offset]`.
        let instants = text.split("\"instants\":[").nth(1).unwrap_or_default();
        assert_eq!(instants.split("],[").count(), 96);
        assert!(instants.starts_with("[1735689600,7200],[1736942400,7200],"));
        assert!(
            instants.contains("[1751328000,10800]"),
            "2025-07-01T00:00:00Z is summer time"
        );
        assert!(tz_probe("Europe/Kyiv", "2028", "2025").is_err());
        assert!(tz_probe("Nowhere/Nothing", "2025", "2028").is_err());
    }

    #[test]
    fn gzip_probe_writes_the_core_compression() {
        let folder = std::env::temp_dir().join(format!("o2-probes-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&folder);
        let (input, output) = (folder.join("in.json"), folder.join("out.gz"));
        let mut rng = Seeded(7);
        let body: String = (0..4000)
            .map(|i| {
                format!(
                    "{{\"id\":{i},\"group\":\"{}.{}\"}},",
                    rng.below(6),
                    rng.below(2)
                )
            })
            .collect();
        let written = std::fs::write(&input, &body);
        assert!(written.is_ok());
        let answer = gzip_probe(
            input.to_str().unwrap_or_default(),
            output.to_str().unwrap_or_default(),
        );
        let packed = std::fs::read(&output).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(answer, Ok(String::new()));
        assert_eq!(&packed[..10], &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255]);
        let expected = core_runtime::gzip::compress(body.as_bytes(), 5).unwrap_or_default();
        assert_eq!(packed, expected);
    }
}
