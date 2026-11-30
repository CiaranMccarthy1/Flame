// Fixture for the end-to-end test: ~75% of CPU time in hot_math, ~25% in warm_sort.
// Built by the test WITHOUT frame pointers to prove CFI unwinding works.
use std::hint::black_box;
use std::time::{Duration, Instant};

#[inline(never)]
fn hot_math(n: u64) -> u64 {
    let mut x = 1u64;
    for i in 0..n {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(i ^ (x >> 7));
    }
    black_box(x)
}

#[inline(never)]
fn warm_sort(n: u64) -> u64 {
    let mut v: Vec<u64> = (0..n).map(|i| i.wrapping_mul(2654435761) % 1000003).collect();
    v.sort();
    black_box(v[v.len() / 2])
}

#[inline(never)]
fn run_batch() {
    for _ in 0..3 {
        black_box(hot_math(2_000_000));
    }
    black_box(warm_sort(120_000));
}

fn main() {
    let end = Instant::now() + Duration::from_secs(6);
    while Instant::now() < end {
        run_batch();
    }
}
