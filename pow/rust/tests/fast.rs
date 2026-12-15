use botdeflector_pow::{fast, solve, Error, Options, Params};
use std::time::Duration;

fn assert_same_answer(params: &Params, challenges: &[String]) {
    let options = Options::default();
    let expected = solve(challenges, params, &options).map(|solved| solved.solutions);
    let found = fast::solve(challenges, params, &options).map(|solved| solved.solutions);

    assert_eq!(found, expected, "{params:?}");
}

#[test]
fn gives_the_same_answers_as_the_original() {
    // (nodes, edges, cycle length), from tiny graphs without a cycle to the ones Ticketmaster uses
    for (nodes_bits, edges_bits, cycle_length) in [
        (4, 3, 4),
        (6, 6, 3),
        (8, 9, 5),
        (10, 11, 1),
        (10, 11, 2),
        (12, 13, 6),
        (14, 16, 8),
        (17, 19, 9),
    ] {
        for seed in 0..6 {
            let params = Params {
                nodes_bits,
                edges_bits,
                cycle_length,
                graph_seed: Some(format!("seed-{seed}")),
            };
            let challenges: Vec<String> = (0..5).map(|n| format!("{seed:02x}{n:02x}")).collect();

            assert_same_answer(&params, &challenges);
        }
    }
}

#[test]
fn works_with_a_missing_or_a_long_seed() {
    for graph_seed in [None, Some("long".repeat(20))] {
        let params = Params {
            graph_seed,
            ..Params::default()
        };

        assert_same_answer(&params, &["ab".to_owned()]);
    }
}

#[test]
fn still_works_after_running_out_of_time() {
    let params = Params::default();
    let no_time = Options {
        timeout: Some(Duration::ZERO),
        ..Options::default()
    };

    let error = fast::solve(&["ab".to_owned()], &params, &no_time).unwrap_err();

    assert_eq!(error, Error::Deadline);
    assert_same_answer(&params, &["ab".to_owned()]);
}
