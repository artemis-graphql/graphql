#![allow(missing_docs)]

//! Deterministic allocation counts and peak live heap of generation
//! (`Generator::render`) for the benchmark corpora, with the output size.
//!
//! Run with: `cargo bench -p artemis-codegenerator --bench generate_allocs`

mod corpus;

use std::hint::black_box;

use artemis_bench::alloc::{AllocReport, CountingAllocator, measure_allocs, print_alloc_table};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

/// Count approximate Rust lexical tokens in `code` (a deterministic proxy
/// for rustc parse/typecheck work, ignoring comments and whitespace).
fn approx_tokens(code: &str) -> usize {
    let bytes = code.as_bytes();
    let mut i = 0;
    let mut tokens = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'"' {
            tokens += 1;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
        } else if b == b'r' && i + 1 < bytes.len() && (bytes[i + 1] == b'"' || bytes[i + 1] == b'#')
        {
            tokens += 1;
            i += 1;
            let mut hashes = 0;
            while i < bytes.len() && bytes[i] == b'#' {
                hashes += 1;
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'"'
                        && i + hashes < bytes.len()
                        && bytes[i + 1..=i + hashes].iter().all(|&c| c == b'#')
                    {
                        i += 1 + hashes;
                        break;
                    }
                    i += 1;
                }
            }
        } else if b.is_ascii_alphanumeric() || b == b'_' {
            tokens += 1;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
        } else {
            tokens += 1;
            i += 1;
        }
    }
    tokens
}

fn main() {
    let mut rows: Vec<(String, u64, AllocReport)> = Vec::new();
    let mut sizes = Vec::new();
    for (name, generator) in corpus::all() {
        // Warm up lazily initialised state outside the measurement.
        black_box(generator.render().unwrap());
        let (code, report) = measure_allocs(|| black_box(generator.render().unwrap()));
        let impls = code
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                t.starts_with("impl ") || t.starts_with("impl<")
            })
            .count();
        let closures = code.matches("move |").count();
        sizes.push((
            name,
            code.len(),
            code.lines().count(),
            approx_tokens(&code),
            impls,
            closures,
        ));
        rows.push((name.to_owned(), 1, report));
    }
    println!("\n=== artemis-codegenerator generation allocation report ===");
    let table: Vec<(&str, u64, AllocReport)> =
        rows.iter().map(|(n, o, r)| (n.as_str(), *o, *r)).collect();
    print_alloc_table(&table);
    println!(
        "\n{:<12} {:>12} {:>10} {:>12} {:>8} {:>10}",
        "Corpus", "Output bytes", "Lines", "Tokens", "Impls", "Closures"
    );
    for (name, bytes, lines, tokens, impls, closures) in sizes {
        println!("{name:<12} {bytes:>12} {lines:>10} {tokens:>12} {impls:>8} {closures:>10}");
    }
}
