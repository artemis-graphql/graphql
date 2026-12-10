//! D-3 / S-1 (`spec/Diagnostics.tla` `WorkBoundedByStored`,
//! `spec/StringScan.tla` `OneErrorBuilt`): an error that will be dropped must
//! not be built. Before the fix every dropped lexical error (past `max_errors`,
//! or after the first bad escape in a string) still built a `ParseError`, whose
//! `SourceLocation` scans the source from the start, so 100 KB of `'` took ~5 s.
//!
//! Building an error allocates (the `Box` and its message), so the
//! deterministic signal is that allocations do not grow with the number of
//! dropped errors. This file holds one test because the counters are global.

use artemis_bench::alloc::{CountingAllocator, measure_allocs};
use artemis_parser::{ParseOptions, parse, parse_with_options};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

/// A named family of error-heavy documents, by size.
type Case = (&'static str, fn(usize) -> String, ParseOptions);

fn allocs(src: &str, options: ParseOptions) -> u64 {
    let (out, report) = measure_allocs(|| parse_with_options(src, options));
    assert!(!out.is_ok());
    report.allocs
}

#[test]
fn dropped_errors_are_not_built() {
    let defaults = ParseOptions::default();
    let few = ParseOptions {
        max_errors: 3,
        ..defaults
    };
    let cases: [Case; 4] = [
        ("bad characters", |n| "'".repeat(n), defaults),
        (
            "bad numbers",
            |n| "{ a(x: [".to_owned() + &"01 ".repeat(n) + "]) }",
            few,
        ),
        (
            "bad escapes in one string",
            |n| format!("{{ a(x: \"{}\") }}", "\\q".repeat(n)),
            defaults,
        ),
        (
            "bad unicode escapes",
            |n| format!("{{ a(x: \"{}\") }}", "\\u{110000}".repeat(n)),
            defaults,
        ),
    ];
    for (name, make, options) in cases {
        let small = allocs(&make(200), options);
        let large = allocs(&make(2_000), options);
        assert_eq!(small, large, "{name}: allocations grow with dropped errors");
    }
    // Still linear end to end: 200 KB of errors parses quickly.
    let src = "'".repeat(200_000);
    let started = std::time::Instant::now();
    assert_eq!(parse(&src).errors.len(), 100);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}
