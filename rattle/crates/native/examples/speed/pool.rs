//! What it costs to hand work to a helper thread.

use native::pool::Pool;
use native::sha256::{Digest, sha256};
use std::time::{Duration, Instant};

pub fn measure(threads: usize) {
    let mut echo: Pool<Vec<u8>, Vec<u8>> = Pool::new(threads, |bytes| bytes);
    let there_and_back = crate::time(|| {
        let ticket = echo.submit(Vec::new());
        echo.wait(ticket);
    });
    println!("one empty job, there and back: {there_and_back:.0} ns");

    println!("pause us  submit ns  until result ns  collect ns   (one empty job after each pause)");
    for pause in [1, 20, 100, 1000] {
        let [submit, whole, collect] = after_pauses(&mut echo, pause);
        println!("{pause:8} {submit:10.0} {whole:16.0} {collect:11.0}");
    }

    let mut pool: Pool<Vec<u8>, Digest> = Pool::new(threads, |bytes| sha256(&bytes));
    println!("  bytes  jobs  submit ns/job  all ns/job  alone ns/job");
    for (size, jobs) in [(64, 10_000), (1500, 10_000), (8192, 5_000), (65536, 1_000)] {
        let mut best = (f64::MAX, f64::MAX, f64::MAX);
        for _ in 0..7 {
            let inputs: Vec<Vec<u8>> = (0..jobs).map(|i| vec![i as u8; size]).collect();
            let start = Instant::now();
            for input in &inputs {
                std::hint::black_box(sha256(input));
            }
            let alone = start.elapsed();
            let start = Instant::now();
            let tickets: Vec<_> = inputs.into_iter().map(|input| pool.submit(input)).collect();
            let submitted = start.elapsed();
            for ticket in tickets {
                std::hint::black_box(pool.wait(ticket));
            }
            let each = |time: Duration| time.as_nanos() as f64 / jobs as f64;
            best.0 = best.0.min(each(submitted));
            best.1 = best.1.min(each(start.elapsed()));
            best.2 = best.2.min(each(alone));
        }
        println!("{size:7} {jobs:5} {:14.0} {:11.0} {:13.0}", best.0, best.1, best.2);
    }
}

/// The medians of 1,000 jobs: to submit, until the result, and to collect one that is ready.
/// A helper that got no job for some microseconds sleeps, and then the kernel has to wake it.
fn after_pauses(pool: &mut Pool<Vec<u8>, Vec<u8>>, micros: u64) -> [f64; 3] {
    let pause = || {
        let start = Instant::now();
        while start.elapsed() < Duration::from_micros(micros) {}
        Instant::now()
    };
    let mut times = [const { Vec::new() }; 3];
    for _ in 0..1000 {
        let start = pause();
        let ticket = pool.submit(Vec::new());
        times[0].push(start.elapsed());
        pool.wait(ticket);
        times[1].push(start.elapsed());

        let ticket = pool.submit(Vec::new());
        let start = pause();
        pool.wait(ticket);
        times[2].push(start.elapsed());
    }
    times.map(|mut times| {
        times.sort();
        times[times.len() / 2].as_nanos() as f64
    })
}
