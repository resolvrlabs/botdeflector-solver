//! Compares the two solvers: cargo run --release --example speed -- [threads] [seconds]

use botdeflector_pow::{fast, solve, Error, Options, Params, PowSolution};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

type Solver = fn(&[String], &Params, &Options) -> Result<PowSolution, Error>;

fn main() {
    let mut arguments = std::env::args().skip(1).map(|value| value.parse::<u64>());
    let mut next_or = |default| {
        arguments
            .next()
            .map_or(default, |value| value.expect("a number"))
    };
    let threads = next_or(1);
    let duration = Duration::from_secs(next_or(5));

    for (name, solver) in [("original", solve as Solver), ("fast", fast::solve)] {
        let next_seed = AtomicU64::new(0);
        let started = Instant::now();

        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    while started.elapsed() < duration {
                        // The size Ticketmaster uses
                        let seed = next_seed.fetch_add(1, Ordering::Relaxed);
                        let params = Params {
                            nodes_bits: 17,
                            edges_bits: 19,
                            cycle_length: 9,
                            graph_seed: Some(format!("{seed:036}")),
                        };
                        let challenges: Vec<String> =
                            (0..20).map(|n| format!("{seed:016x}{n:02x}")).collect();

                        solver(&challenges, &params, &Options::default()).expect("a solution");
                    }
                });
            }
        });

        let solved = next_seed.load(Ordering::Relaxed) as f64;
        let per_second = solved / started.elapsed().as_secs_f64();
        println!("{name:8} {threads} threads: {per_second:.0} solves per second");
    }
}
