//! Costs of the Formatted view on ~2 MB documents. Run in release, one test
//! at a time (parallel runs share cores and skew the medians):
//!
//! cargo test --release -p tern_core --test live_bench -- --ignored --nocapture --test-threads=1

use std::hash::{DefaultHasher, Hash, Hasher};
use std::hint::black_box;
use std::time::{Duration, Instant};

use tern_core::Buffer;
use tern_core::live::Live;
use tern_core::markdown::analyze;

#[allow(dead_code)]
#[path = "head/markdown.rs"]
mod head;

const RUNS: usize = 15;

fn section(i: usize) -> String {
    format!(
        "## Section {i}\n\n\
         Some **bold** text with a [link](https://example.com/{i}) and `code` é ⌘.\n\
         Another line of *prose* that wraps around for a while to look real.\n\n\
         - item one\n- [ ] task {i}\n- [x] done {i}\n  1. nested ordered\n\n\
         > quoted **text** {i}\n> second quote line\n\n\
         ```rust\nfn f{i}() -> u32 {{\n    {i}\n}}\n```\n\n\
         | a | b | c |\n|---|:-:|--:|\n| {i} | **x** | y |\n| 1 | 2 | 3 |\n\n\
         ---\n\n"
    )
}

fn mixed_doc() -> String {
    let mut text = String::new();
    let mut i = 0;
    while text.len() < 2_000_000 {
        text.push_str(&section(i));
        i += 1;
    }
    text
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Per-edit parse cost: the initial commit's `highlight` (Source only, one
/// parse) against `analyze` (spans plus Structure, one parse), and separately
/// the lazy plans for one screen of lines.
#[test]
#[ignore]
fn analyze_vs_head_highlight() {
    let text = mixed_doc();
    let buffer = Buffer::from(text.as_str());
    let lines = buffer.line_count();
    const VISIBLE: usize = 60;

    let (mut baseline, mut parse, mut plans) = (Vec::new(), Vec::new(), Vec::new());
    for run in 0..RUNS {
        let t = Instant::now();
        let old = head::highlight(&text);
        baseline.push(t.elapsed());

        let t = Instant::now();
        let (spans, structure) = analyze(&text);
        parse.push(t.elapsed());

        let live = Live::new(&buffer, &spans, &structure);
        let t = Instant::now();
        let first = (run * 997) % (lines - VISIBLE);
        let active = live.active_lines(first..=first);
        let shown = (first..first + VISIBLE)
            .filter(|&ix| live.line(ix, &active).is_some())
            .count();
        plans.push(t.elapsed());
        assert!(shown > 0 && !old.is_empty() && !spans.is_empty());
    }
    let (b, p) = (median(baseline), median(parse));
    println!(
        "doc {} bytes, {lines} lines: HEAD highlight {:.2} ms, analyze {:.2} ms ({:+.1}%), \
         {VISIBLE} line plans {:.1} us",
        text.len(),
        ms(b),
        ms(p),
        (p.as_secs_f64() / b.as_secs_f64() - 1.) * 100.,
        median(plans).as_secs_f64() * 1e6
    );
}

/// Link reference definitions take a second pass over the event ranges.
/// One definition must not cost the whole document much, and definitions
/// interleaved with paragraphs must not cost a block insert each.
#[test]
#[ignore]
fn reference_definitions() {
    let mixed = mixed_doc();
    let mut interleaved = String::new();
    let mut i = 0;
    while interleaved.len() < 2_000_000 {
        interleaved.push_str(&format!(
            "Para [x][d{i}]\n\n[d{i}]: https://example.com/{i}\n\n"
        ));
        i += 1;
    }
    let docs = [
        ("mixed", mixed.clone()),
        ("mixed + 1 definition", format!("{mixed}\n[d]: /u\n")),
        ("interleaved definitions", interleaved),
    ];
    for (label, text) in docs {
        let (mut baseline, mut parse) = (Vec::new(), Vec::new());
        for _ in 0..RUNS {
            let t = Instant::now();
            black_box(head::highlight(&text));
            baseline.push(t.elapsed());
            let t = Instant::now();
            black_box(analyze(&text));
            parse.push(t.elapsed());
        }
        println!(
            "{label}: {} bytes, HEAD highlight {:.2} ms, analyze {:.2} ms",
            text.len(),
            ms(median(baseline)),
            ms(median(parse)),
        );
    }
}

/// Email-style deep quoting, ~500 KB per depth. Each quote collects the
/// `>` markers of its lines; nested quotes must not rescan their enclosing
/// quote's lines, or the cost grows with depth squared.
#[test]
#[ignore]
fn deep_quoting() {
    for depth in [1, 5, 20, 50] {
        let prefix = "> ".repeat(depth);
        let mut text = String::new();
        while text.len() < 500_000 {
            text.push_str(&prefix);
            text.push_str("some quoted email text here\n");
        }
        let (mut baseline, mut parse) = (Vec::new(), Vec::new());
        for _ in 0..RUNS {
            let t = Instant::now();
            black_box(head::highlight(&text));
            baseline.push(t.elapsed());
            let t = Instant::now();
            black_box(analyze(&text));
            parse.push(t.elapsed());
        }
        println!(
            "depth {depth}: {} bytes, HEAD highlight {:.2} ms, analyze {:.2} ms",
            text.len(),
            ms(median(baseline)),
            ms(median(parse)),
        );
    }
}

/// Cost of the editor's per-frame table cache key. Before `Table::content_hash`
/// every visible grid row copied the whole table out of the rope and hashed
/// it. Now the hash is computed once inside `analyze` and read per row.
#[test]
#[ignore]
fn table_cache_key_cost() {
    let mut text = String::from("| name | value | note |\n|---|:-:|--:|\n");
    let mut i = 0;
    while text.len() < 2_000_000 {
        text.push_str(&format!("| row {i} | **{i}** | some note {i} |\n"));
        i += 1;
    }
    let buffer = Buffer::from(text.as_str());
    let (_, structure) = analyze(&text);
    let table = &structure.tables[0];
    assert_eq!(table.rows.len(), i);
    const VISIBLE_ROWS: usize = 30;

    let (mut per_row_rehash, mut stored, mut once) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..RUNS {
        let t = Instant::now();
        for _ in 0..VISIBLE_ROWS {
            let mut hasher = DefaultHasher::new();
            buffer.slice(table.range.clone()).hash(&mut hasher);
            black_box(hasher.finish());
        }
        per_row_rehash.push(t.elapsed());

        let t = Instant::now();
        for _ in 0..VISIBLE_ROWS {
            black_box(black_box(table).content_hash);
        }
        stored.push(t.elapsed());

        let t = Instant::now();
        let mut hasher = DefaultHasher::new();
        for row in std::iter::once(&table.head).chain(&table.rows) {
            row.len().hash(&mut hasher);
            for cell in row {
                cell.content.hash(&mut hasher);
            }
        }
        black_box(hasher.finish());
        once.push(t.elapsed());
    }
    println!(
        "table {} bytes, {i} rows, {VISIBLE_ROWS} visible rows per frame: \
         before {:.2} ms/frame, after {:.3} us/frame; one hash per analyze {:.2} ms",
        table.range.len(),
        ms(median(per_row_rehash)),
        median(stored).as_secs_f64() * 1e6,
        ms(median(once)),
    );
}
