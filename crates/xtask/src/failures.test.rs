use super::*;

const LOG: &str =
    "     Running unittests src/lib.rs (target/debug/build/rhizodb/1a2b/out/rhizodb-1a2b)
random_queries_in_memory_match_the_reference runs with RHIZODB_TEST_SEED=99
test engine::tests::fine ... ok
test engine::tests::breaks ... FAILED

failures:

---- engine::tests::breaks stdout ----
engine::tests::breaks runs with RHIZODB_TEST_SEED=7
     Running a captured line that looks like a header

thread 'engine::tests::breaks' panicked at src/engine.test.rs:3:5:
seed 7 (replay with RHIZODB_TEST_SEED=7) lost a commit

failures:
    engine::tests::breaks

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
     Running tests/query_oracle.rs (target\\debug\\deps\\query_oracle-3c4d.exe)\r
random_queries_in_memory_match_the_reference runs with RHIZODB_TEST_SEED=42\r
test random_queries_in_memory_match_the_reference ... FAILED\r
\r
failures:\r
\r
---- random_queries_in_memory_match_the_reference stdout ----\r
thread 'random_queries_in_memory_match_the_reference' panicked at tests/query_oracle.rs:9:9:\r
rows differ\r
\r
failures:\r
    random_queries_in_memory_match_the_reference\r
";

const CRASH: &str = "     Running tests/resource_limits.rs (target/debug/deps/resource_limits-5e6f)
a_deep_query runs with RHIZODB_TEST_SEED=11

thread 'a_deep_query' has overflowed its stack
fatal runtime error: stack overflow, aborting
error: test failed, to rerun pass `-p rhizodb --test resource_limits`
";

fn failure<'a>(failures: &'a [Failure], test: &str) -> &'a Failure {
    failures
        .iter()
        .find(|failure| failure.test.as_deref() == Some(test))
        .unwrap()
}

#[test]
fn finds_each_failing_test_with_its_binary_seed_and_output() {
    let failures = parse(LOG);

    assert_eq!(failures.len(), 2);
    let breaks = failure(&failures, "engine::tests::breaks");
    assert_eq!(breaks.binary, "rhizodb");
    assert_eq!(breaks.seeds, vec!["7"]);
    assert!(
        breaks
            .output
            .iter()
            .any(|line| line.ends_with("lost a commit"))
    );
    let oracle = failure(&failures, "random_queries_in_memory_match_the_reference");
    assert_eq!(oracle.binary, "query_oracle");
    assert_eq!(oracle.seeds, vec!["42", "99"]);
    assert!(oracle.output.iter().all(|line| !line.ends_with('\r')));
}

#[test]
fn a_captured_line_that_looks_like_a_header_stays_in_the_output() {
    let failures = parse(LOG);

    let breaks = failure(&failures, "engine::tests::breaks");
    assert!(
        breaks
            .output
            .iter()
            .any(|line| line.contains("captured line that looks like a header"))
    );
}

#[test]
fn a_failing_doctest_names_the_doctests_of_its_crate() {
    let log = "   Doc-tests rhizodb\ntest src/lib.rs - guide (line 10) ... FAILED\n";

    let failures = parse(log);

    assert_eq!(failures[0].binary, "rhizodb doctests");
}

#[test]
fn a_binary_that_dies_without_a_failed_test_is_reported_with_the_lines_before_it() {
    let log = format!("{LOG}{CRASH}");

    let failures = parse(&log);

    assert_eq!(failures.len(), 3);
    let crashed = failures
        .iter()
        .find(|failure| failure.binary == "resource_limits")
        .unwrap();
    assert_eq!(crashed.test, None);
    assert_eq!(crashed.seeds, vec!["11"]);
    assert!(
        crashed
            .output
            .iter()
            .any(|line| line.contains("stack overflow"))
    );
}

#[test]
fn a_binary_whose_failed_tests_are_named_is_not_reported_again() {
    let log = format!("{LOG}error: test failed, to rerun pass `-p rhizodb --test query_oracle`\n");

    assert_eq!(parse(&log).len(), 2);
}

#[test]
fn a_passing_log_has_no_failures() {
    assert!(parse("test a ... ok\n\ntest result: ok. 1 passed\n").is_empty());
}

fn job(name: &str, log: &str, passed: bool) -> Job {
    Job {
        name: name.to_owned(),
        log: log.to_owned(),
        passed,
    }
}

fn breaks() -> Key {
    Key::Test {
        binary: "rhizodb".to_owned(),
        test: "engine::tests::breaks".to_owned(),
    }
}

#[test]
fn one_failure_holds_every_job_a_test_failed_in_and_names_its_binary() {
    let jobs = [
        job("random-ubuntu-latest", LOG, false),
        job("random-windows-latest", LOG, false),
    ];

    let failed = failed("random", &jobs);

    assert_eq!(failed.len(), 2);
    let breaks = &failed[&breaks()];
    assert_eq!(breaks.title, "rhizodb: engine::tests::breaks fails on main");
    let sections = breaks.sections.concat();
    assert!(sections.contains("### random-ubuntu-latest"));
    assert!(sections.contains("### random-windows-latest"));
    assert!(sections.contains("`RHIZODB_TEST_SEED=7`"));
    assert_eq!(breaks.jobs.len(), 2);
}

#[test]
fn a_binary_that_dies_gets_a_title_of_its_own() {
    let failed = failed("random", &[job("random-ubuntu-latest", CRASH, false)]);

    let crash = Key::Crash {
        binary: "resource_limits".to_owned(),
    };
    assert_eq!(
        failed[&crash].title,
        "resource_limits dies without a test result on main"
    );
}

#[test]
fn a_failed_log_without_a_failing_test_reports_the_job_with_its_tail() {
    let failed = failed(
        "nightly",
        &[job("fuzz", "building\nerror: crash in parse\n", false)],
    );

    let fuzz = &failed[&Key::Job {
        job: "fuzz".to_owned(),
    }];
    assert_eq!(fuzz.title, "job fuzz fails on main");
    assert!(fuzz.sections.concat().contains("error: crash in parse"));
}

#[test]
fn a_passed_job_reports_nothing() {
    let log = "test a ... ok\n\ntest result: ok. 1 passed\n";

    assert!(failed("random", &[job("random-ubuntu-latest", log, true)]).is_empty());
}

#[test]
fn a_run_without_logs_reports_the_workflow() {
    let failed = failed("random", &[]);

    let run = Key::Run {
        workflow: "random".to_owned(),
    };
    assert_eq!(failed[&run].title, "random fails on main");
}

#[test]
fn passing_tests_and_binaries_that_finish_are_named() {
    let named = passed(LOG);

    assert!(named.contains(&Key::Test {
        binary: "rhizodb".to_owned(),
        test: "engine::tests::fine".to_owned(),
    }));
    assert!(!named.contains(&breaks()));
    assert!(!named.contains(&Key::Crash {
        binary: "rhizodb".to_owned(),
    }));
    let finished =
        passed("     Running tests/a.rs (target/debug/deps/a-1f)\ntest result: ok. 3 passed\n");
    assert!(finished.contains(&Key::Crash {
        binary: "a".to_owned(),
    }));
}

#[test]
fn every_key_reads_back_from_its_text() {
    let keys = [
        breaks(),
        Key::Test {
            binary: "rhizodb doctests".to_owned(),
            test: "src/lib.rs - guide (line 10)".to_owned(),
        },
        Key::Crash {
            binary: "resource_limits".to_owned(),
        },
        Key::Job {
            job: "fuzz".to_owned(),
        },
        Key::Run {
            workflow: "random".to_owned(),
        },
    ];

    for key in keys {
        assert_eq!(Key::parse(&key.to_string()), Some(key));
    }
}

#[test]
fn a_long_output_is_cut_and_says_how_much() {
    let mut log = String::from("---- huge stdout ----\n");
    for line in 0..5000 {
        log.push_str(&format!("output line {line} {}\n", "x".repeat(100)));
    }

    let failed = failed("random", &[job("random-ubuntu-latest", &log, false)]);

    let section = failed.values().next().unwrap().sections.concat();
    assert!(section.len() <= OUTPUT_BYTES + 1_000);
    assert!(section.contains("more lines of output were cut"));
}
