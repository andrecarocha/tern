//! Cost of `Matches::find` on a ~10 MB document. Run in release:
//!
//! cargo test --release -p tern_core --test search_bench -- --ignored --nocapture --test-threads=1

use std::hint::black_box;
use std::time::{Duration, Instant};

use tern_core::Buffer;
use tern_core::search::Matches;

const RUNS: usize = 15;

fn doc(line: &str) -> Buffer {
    let mut text = String::new();
    let mut i = 0;
    while text.len() < 10_000_000 {
        text.push_str(&format!("{line} {i}\n"));
        i += 1;
    }
    Buffer::from(text.as_str())
}

fn median(buffer: &Buffer, query: &str) -> (Duration, usize) {
    let mut times = Vec::with_capacity(RUNS);
    let mut count = 0;
    for _ in 0..RUNS {
        let start = Instant::now();
        count = black_box(Matches::find(black_box(buffer), black_box(query))).len();
        times.push(start.elapsed());
    }
    times.sort();
    (times[RUNS / 2], count)
}

#[test]
#[ignore]
fn find_in_ten_megabytes() {
    let ascii = doc("Some **bold** text with a [link](https://example.com) and `code`.");
    let accented = doc("Ein Straße mit Café, naïve Größe und ΟΔΟΣ, über Ärger.");
    for (name, buffer, query) in [
        ("ascii, rare word", &ascii, "example.org"),
        ("ascii, common word", &ascii, "text"),
        ("ascii, one letter", &ascii, "e"),
        ("accented, common word", &accented, "größe"),
        ("accented, one letter", &accented, "é"),
    ] {
        let (time, count) = median(buffer, query);
        println!(
            "{name:24} {:>5.1} MB  {count:>9} matches  median {time:?}",
            buffer.len() as f64 / 1e6
        );
    }
}
