//! Test-only support for the differential (equivalence) suites that compare
//! the helpers with PR #46's implementations: a seeded generator, the run
//! settings, panic capture and a shrinker.
//!
//! `ARTEMIS_TEST_DIFF_SEED` (default [`DEFAULT_SEED`]) and
//! `ARTEMIS_TEST_DIFF_CASES` (default [`DEFAULT_CASES`]) select the random
//! runs; each suite derives its own stream from the seed, and a mismatch
//! prints the seed, the case number and a shrunk input.

use std::panic::{AssertUnwindSafe, catch_unwind};

/// The CI seed.
pub(crate) const DEFAULT_SEED: u64 = 0x5EED_A27E_0000_0038;
/// The CI case count per random suite.
pub(crate) const DEFAULT_CASES: u64 = 2_000;

fn env_u64(name: &str) -> Option<u64> {
    let raw = std::env::var(name).ok()?;
    let raw = raw.trim();
    match raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(&hex.replace('_', ""), 16).ok(),
        None => raw.replace('_', "").parse().ok(),
    }
}

/// The run's seed and case count.
pub(crate) fn settings() -> (u64, u64) {
    (
        env_u64("ARTEMIS_TEST_DIFF_SEED").unwrap_or(DEFAULT_SEED),
        env_u64("ARTEMIS_TEST_DIFF_CASES").unwrap_or(DEFAULT_CASES),
    )
}

/// xorshift64, seeded through splitmix64 so neighbouring seeds give
/// unrelated streams.
#[derive(Debug, Clone)]
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        Self((z ^ (z >> 31)) | 1)
    }

    /// The generator for case `case` of the suite named `suite`.
    pub(crate) fn for_case(seed: u64, suite: &str, case: u64) -> Self {
        let mut h = seed;
        for b in suite.bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01B3);
        }
        Self::new(h ^ case.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    pub(crate) fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    pub(crate) fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % (n.max(1) as u64)).unwrap_or(0)
    }

    pub(crate) fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    pub(crate) fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// Run `f`, returning its value or its panic message.
pub(crate) fn outcome<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|payload| {
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_else(|| "<non-string panic>".to_owned())
    })
}

/// Silence the default panic hook while `f` runs (the suites catch
/// thousands of expected panics).
pub(crate) fn quietly<T>(f: impl FnOnce() -> T) -> T {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = outcome(f);
    std::panic::set_hook(hook);
    // A failure inside is re-raised with the hook back (so it is printed).
    result.unwrap_or_else(|message| panic!("{message}"))
}

/// Shrink `input` (a sequence of units) while `fails` holds: remove
/// chunks, halving their size, until no single unit can go.
pub(crate) fn shrink<T: Clone>(input: &[T], mut fails: impl FnMut(&[T]) -> bool) -> Vec<T> {
    let mut current = input.to_vec();
    let mut chunk = current.len().div_ceil(2).max(1);
    loop {
        let mut progressed = false;
        let mut start = 0;
        while start < current.len() {
            let end = (start + chunk).min(current.len());
            let mut candidate = current[..start].to_vec();
            candidate.extend_from_slice(&current[end..]);
            if fails(&candidate) {
                current = candidate;
                progressed = true;
            } else {
                start += chunk;
            }
        }
        if !progressed {
            if chunk == 1 {
                return current;
            }
            chunk = chunk.div_ceil(2);
        }
    }
}

// ---------------------------------------------------------------------------
// Random JSON text.

/// A random JSON string literal (valid unless `rng` says otherwise below).
pub(crate) fn gen_string(rng: &mut Rng) -> String {
    let pieces = [
        "a",
        "Z",
        "next",
        " ",
        "é",
        "😀",
        "\\\"",
        "\\\\",
        "\\/",
        "\\b",
        "\\f",
        "\\n",
        "\\r",
        "\\t",
        "\\u0000",
        "\\u001F",
        "\\u00e9",
        "\\uD83D\\uDE00",
        "\\ud800\\udfff",
        "\\uFFFF",
        "\u{7f}",
        "\u{feff}",
    ];
    let mut s = String::from("\"");
    for _ in 0..rng.below(5) {
        s.push_str(rng.pick::<&str>(&pieces));
    }
    s.push('"');
    s
}

pub(crate) fn gen_number(rng: &mut Rng) -> String {
    let mut s = String::new();
    if rng.chance(30) {
        s.push('-');
    }
    if rng.chance(20) {
        s.push('0');
    } else {
        s.push(char::from(b'1' + u8::try_from(rng.below(9)).unwrap_or(0)));
        let digits = if rng.chance(3) {
            300 + rng.below(20)
        } else {
            rng.below(22)
        };
        for _ in 0..digits {
            s.push(char::from(b'0' + u8::try_from(rng.below(10)).unwrap_or(0)));
        }
    }
    if rng.chance(30) {
        s.push('.');
        for _ in 0..=rng.below(4) {
            s.push(char::from(b'0' + u8::try_from(rng.below(10)).unwrap_or(0)));
        }
    }
    if rng.chance(25) {
        s.push(*rng.pick(&['e', 'E']));
        if rng.chance(50) {
            s.push(*rng.pick(&['+', '-']));
        }
        let bound = if rng.chance(10) { 1000 } else { 30 };
        s.push_str(&rng.below(bound).to_string());
    }
    s
}

pub(crate) fn gen_ws(rng: &mut Rng) -> &'static str {
    if rng.chance(70) {
        ""
    } else {
        rng.pick::<&str>(&[" ", "\n", "\t", "\r\n", "  "])
    }
}

pub(crate) fn gen_value(rng: &mut Rng, depth: usize) -> String {
    let leaf = depth == 0 || rng.chance(45);
    if leaf {
        return match rng.below(6) {
            0 => gen_string(rng),
            1 | 2 => gen_number(rng),
            3 => "true".to_owned(),
            4 => "false".to_owned(),
            _ => "null".to_owned(),
        };
    }
    if rng.chance(50) {
        let items: Vec<String> = (0..rng.below(4))
            .map(|_| {
                format!(
                    "{}{}{}",
                    gen_ws(rng),
                    gen_value(rng, depth - 1),
                    gen_ws(rng)
                )
            })
            .collect();
        format!("[{}]", items.join(","))
    } else {
        let keys = ["a", "data", "errors", "type", "id", "payload", "x\\n", "é"];
        let members: Vec<String> = (0..rng.below(4))
            .map(|_| {
                format!(
                    "{}\"{}\"{}:{}{}",
                    gen_ws(rng),
                    rng.pick(&keys),
                    gen_ws(rng),
                    gen_value(rng, depth - 1),
                    gen_ws(rng)
                )
            })
            .collect();
        format!("{{{}}}", members.join(","))
    }
}

/// A byte-level mutation (kept as text: the result is made valid UTF-8).
pub(crate) fn mutate(rng: &mut Rng, doc: &str) -> String {
    let mut bytes = doc.as_bytes().to_vec();
    let tokens: &[&[u8]] = &[
        b"\"",
        b"\\",
        b",",
        b":",
        b"{",
        b"}",
        b"[",
        b"]",
        b" ",
        b"0",
        b"1",
        b"-",
        b"+",
        b".",
        b"e",
        b"E",
        b"u",
        b"n",
        b"t",
        b"\x00",
        b"\x01",
        b"\x1e",
        b"\x1f",
        b"\n",
        b"\x7f",
        b"\\u",
        b"\\ud800",
        b"null",
        b",]",
        b",}",
        b"\xc3\xa9",
    ];
    for _ in 0..=rng.below(3) {
        if bytes.is_empty() {
            bytes.extend_from_slice(rng.pick::<&[u8]>(tokens));
            continue;
        }
        let at = rng.below(bytes.len() + 1);
        match rng.below(5) {
            0 => {
                let end = (at + 1 + rng.below(3)).min(bytes.len());
                if at < end {
                    bytes.drain(at..end);
                }
            }
            1 => {
                let t = rng.pick(tokens);
                bytes.splice(at..at, t.iter().copied());
            }
            2 if at < bytes.len() => {
                let t = rng.pick(tokens);
                bytes.splice(at..=at, t.iter().copied());
            }
            3 => bytes.truncate(at),
            _ => {
                let from = rng.below(bytes.len());
                let to = (from + 1 + rng.below(8)).min(bytes.len());
                let copy = bytes[from..to].to_vec();
                bytes.splice(at..at, copy);
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}
