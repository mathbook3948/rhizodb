use super::*;

const FAILING: &str =
    "     Running tests/dump_round_trips.rs (target/debug/deps/dump_round_trips-1a2b)
test round_trip ... FAILED

failures:

---- round_trip stdout ----
seed 7 (replay with RHIZODB_TEST_SEED=7) exports other bytes

failures:
    round_trip

test result: FAILED. 0 passed; 1 failed
";

const PASSING: &str =
    "     Running tests/dump_round_trips.rs (target/debug/deps/dump_round_trips-1a2b)
test round_trip ... ok

test result: ok. 1 passed; 0 failed
";

struct Line;

impl History for Line {
    fn contains(&self, commit: &str, ancestor: &str) -> Result<bool, Box<dyn Error>> {
        Ok(self.time(ancestor)? <= self.time(commit)?)
    }

    fn time(&self, commit: &str) -> Result<u64, Box<dyn Error>> {
        Ok(commit.trim_start_matches('c').parse()?)
    }
}

#[derive(Default)]
struct Tracker {
    issues: BTreeMap<u64, (bool, u64, String)>,
}

impl Tracker {
    fn issues(&self) -> Vec<Issue> {
        self.issues
            .iter()
            .map(|(number, (open, closed_at, body))| {
                let state = if *open { "open" } else { "closed" };
                Issue::parse(*number, &format!("{state} {closed_at}\n{body}")).unwrap()
            })
            .collect()
    }

    fn run(&mut self, commit: &str, closes_at: u64, jobs: &[Job]) -> Vec<Action> {
        let run = Run {
            workflow: "random",
            commit,
            url: "https://example.com/run",
        };
        let actions = plan(&run, jobs, &self.issues(), &Line).unwrap();
        for action in &actions {
            match action {
                Action::Create { body, .. } => {
                    let number = self.issues.len() as u64 + 1;
                    self.issues.insert(number, (true, 0, body.clone()));
                }
                Action::Reopen { number } => self.issues.get_mut(number).unwrap().0 = true,
                Action::Body { number, body } => {
                    self.issues.get_mut(number).unwrap().2 = body.clone()
                }
                Action::Comment { .. } => {}
                Action::Close { number } => {
                    let issue = self.issues.get_mut(number).unwrap();
                    issue.0 = false;
                    issue.1 = closes_at;
                }
            }
        }
        actions
    }

    fn open(&self, number: u64) -> bool {
        self.issues[&number].0
    }
}

fn comment(actions: &[Action]) -> &str {
    actions
        .iter()
        .find_map(|action| match action {
            Action::Comment { body, .. } => Some(body.as_str()),
            _ => None,
        })
        .unwrap()
}

fn job(name: &str, log: &str) -> Job {
    Job {
        name: name.to_owned(),
        log: log.to_owned(),
        passed: false,
    }
}

fn whole(name: &str, log: &str) -> Job {
    Job {
        passed: true,
        ..job(name, log)
    }
}

fn kinds(actions: &[Action]) -> Vec<&'static str> {
    actions
        .iter()
        .map(|action| match action {
            Action::Create { .. } => "create",
            Action::Reopen { .. } => "reopen",
            Action::Body { .. } => "body",
            Action::Comment { .. } => "comment",
            Action::Close { .. } => "close",
        })
        .collect()
}

#[test]
fn a_new_failure_opens_one_issue_that_names_its_test() {
    let mut tracker = Tracker::default();

    let actions = tracker.run("c1", 0, &[job("random-ubuntu-latest", FAILING)]);

    let Action::Create { title, body } = &actions[0] else {
        panic!("{actions:?}");
    };
    assert_eq!(title, "dump_round_trips: round_trip fails on main");
    assert!(body.contains("RHIZODB_TEST_SEED=7"));
    assert!(body.contains("Commit: c1"));
    let issue = &tracker.issues()[0];
    assert_eq!(issue.keys.len(), 1);
    assert_eq!(issue.records.len(), 1);
}

#[test]
fn the_same_failure_again_comments_on_its_open_issue() {
    let mut tracker = Tracker::default();
    tracker.run("c1", 0, &[job("random-ubuntu-latest", FAILING)]);

    let actions = tracker.run("c2", 0, &[job("random-windows-latest", FAILING)]);

    assert_eq!(kinds(&actions), ["body", "comment"]);
    assert_eq!(tracker.issues()[0].records.len(), 2);
    assert_eq!(tracker.issues.len(), 1);
}

#[test]
fn a_later_run_that_passes_in_every_failing_job_closes_the_issue() {
    let mut tracker = Tracker::default();
    tracker.run(
        "c1",
        0,
        &[
            job("random-ubuntu-latest", FAILING),
            job("random-windows-latest", FAILING),
        ],
    );

    let actions = tracker.run(
        "c2",
        20,
        &[
            whole("random-ubuntu-latest", PASSING),
            whole("random-windows-latest", PASSING),
        ],
    );

    assert_eq!(kinds(&actions), ["body", "comment", "close"]);
    assert!(!tracker.open(1));
}

#[test]
fn a_pass_in_one_job_keeps_the_issue_open_until_the_other_job_passes() {
    let mut tracker = Tracker::default();
    tracker.run(
        "c1",
        0,
        &[
            job("random-ubuntu-latest", FAILING),
            job("random-macos-latest", FAILING),
        ],
    );

    let first = tracker.run("c2", 0, &[whole("random-ubuntu-latest", PASSING)]);
    assert!(comment(&first).contains("still fails in `random-macos-latest`"));
    assert!(tracker.open(1));

    let second = tracker.run("c3", 30, &[whole("random-macos-latest", PASSING)]);
    assert_eq!(kinds(&second), ["body", "comment", "close"]);
}

#[test]
fn a_run_of_a_commit_before_the_failure_does_not_close_it() {
    let mut tracker = Tracker::default();
    tracker.run("c5", 0, &[job("random-ubuntu-latest", FAILING)]);

    let actions = tracker.run("c4", 0, &[whole("random-ubuntu-latest", PASSING)]);

    assert!(actions.is_empty());
    assert!(tracker.open(1));
}

#[test]
fn a_failure_from_a_commit_before_the_pass_that_closed_it_comments_and_stays_closed() {
    let mut tracker = Tracker::default();
    tracker.run("c1", 0, &[job("random-ubuntu-latest", FAILING)]);
    tracker.run("c3", 30, &[whole("random-ubuntu-latest", PASSING)]);

    let actions = tracker.run("c2", 0, &[job("random-windows-latest", FAILING)]);

    assert_eq!(kinds(&actions), ["comment"]);
    assert!(comment(&actions).contains("stays closed"));
    assert!(!tracker.open(1));
    assert_eq!(tracker.issues.len(), 1);
}

#[test]
fn a_failure_after_the_pass_that_closed_it_reopens_the_same_issue() {
    let mut tracker = Tracker::default();
    tracker.run("c1", 0, &[job("random-ubuntu-latest", FAILING)]);
    tracker.run("c2", 20, &[whole("random-ubuntu-latest", PASSING)]);

    let actions = tracker.run("c2", 0, &[job("random-ubuntu-latest", FAILING)]);

    assert_eq!(kinds(&actions), ["reopen", "body", "comment"]);
    assert!(tracker.open(1));
    assert_eq!(tracker.issues.len(), 1);
}

#[test]
fn an_issue_closed_by_hand_takes_failures_of_older_commits_as_comments() {
    let mut tracker = Tracker::default();
    tracker.run("c1", 0, &[job("random-ubuntu-latest", FAILING)]);
    let issue = tracker.issues.get_mut(&1).unwrap();
    issue.0 = false;
    issue.1 = 5;

    let older = tracker.run("c4", 0, &[job("random-ubuntu-latest", FAILING)]);
    assert_eq!(kinds(&older), ["comment"]);
    assert!(!tracker.open(1));

    let newer = tracker.run("c6", 0, &[job("random-ubuntu-latest", FAILING)]);
    assert_eq!(kinds(&newer), ["reopen", "body", "comment"]);
}

#[test]
fn a_job_that_passes_whole_closes_a_failure_its_log_no_longer_names() {
    let mut tracker = Tracker::default();
    tracker.run("c1", 0, &[job("random-ubuntu-latest", FAILING)]);

    let actions = tracker.run("c2", 20, &[whole("random-ubuntu-latest", "")]);

    assert_eq!(kinds(&actions), ["body", "comment", "close"]);
}

#[test]
fn a_failed_job_without_a_named_test_closes_once_the_job_passes() {
    let mut tracker = Tracker::default();
    tracker.run("c1", 0, &[job("fuzz", "error: crash in parse\n")]);

    let still = tracker.run("c2", 0, &[job("fuzz", "error: crash in parse\n")]);
    assert_eq!(kinds(&still), ["body", "comment"]);

    let actions = tracker.run("c3", 30, &[whole("fuzz", "done\n")]);
    assert_eq!(kinds(&actions), ["body", "comment", "close"]);
}

#[test]
fn many_new_failures_share_one_issue_that_closes_when_all_pass() {
    let mut tracker = Tracker::default();
    let failing: String = (0..6).map(|n| format!("test t{n} ... FAILED\n")).collect();
    let passing: String = (0..6).map(|n| format!("test t{n} ... ok\n")).collect();

    let actions = tracker.run("c1", 0, &[job("random-macos-latest", &failing)]);
    let Action::Create { title, body } = &actions[0] else {
        panic!("{actions:?}");
    };
    assert_eq!(actions.len(), 1);
    assert_eq!(title, "random: several tests fail on main");
    assert!(body.contains("## t5"));

    let some: String = (0..3)
        .map(|n| format!("test t{n} ... ok\n"))
        .chain(["test other ... FAILED\n".to_owned()])
        .collect();
    let partly = tracker.run("c2", 0, &[job("random-macos-latest", &some)]);
    assert_eq!(kinds(&partly), ["body", "comment", "create"]);
    assert!(tracker.open(1));

    let all = tracker.run("c3", 30, &[whole("random-macos-latest", &passing)]);
    assert_eq!(
        kinds(&all),
        ["body", "comment", "close", "body", "comment", "close"]
    );
}

#[test]
fn every_body_fits_an_issue_however_many_tests_fail() {
    let mut log = String::new();
    for test in 0..40 {
        log.push_str(&format!("---- t{test} stdout ----\n"));
        for line in 0..2000 {
            log.push_str(&format!("t{test} line {line} {}\n", "y".repeat(200)));
        }
        log.push_str("failures:\n");
    }
    let jobs: Vec<Job> = ["ubuntu", "macos", "windows"]
        .iter()
        .map(|os| job(&format!("random-{os}-latest"), &log))
        .collect();
    let mut tracker = Tracker::default();

    let actions = tracker.run("c1", 0, &jobs);

    let Action::Create { body, .. } = &actions[0] else {
        panic!("{actions:?}");
    };
    assert!(body.len() <= MAX_BODY);
    assert!(body.contains("left out to fit one issue"));
    assert_eq!(tracker.issues()[0].keys.len(), 40);
}

#[test]
fn an_open_issue_whose_record_shows_every_job_passing_closes_on_the_next_run() {
    let mut tracker = Tracker::default();
    tracker.run("c1", 0, &[job("random-ubuntu-latest", FAILING)]);
    tracker.run("c2", 20, &[whole("random-ubuntu-latest", PASSING)]);
    tracker.issues.get_mut(&1).unwrap().0 = true;

    let actions = tracker.run("c3", 30, &[whole("random-windows-latest", PASSING)]);

    assert_eq!(kinds(&actions), ["close"]);
}

#[test]
fn an_issue_closed_by_hand_stays_closed_while_nothing_fails() {
    let mut tracker = Tracker::default();
    tracker.run("c1", 0, &[job("random-ubuntu-latest", FAILING)]);
    tracker.issues.get_mut(&1).unwrap().0 = false;

    let actions = tracker.run("c2", 0, &[job("random-ubuntu-latest", "error: other\n")]);

    assert_eq!(kinds(&actions), ["create"]);
    assert!(!tracker.open(1));
}

#[test]
fn the_record_keeps_only_the_last_result_of_each_job_however_often_it_fails() {
    let mut tracker = Tracker::default();
    tracker.run("c1", 0, &[job("random-ubuntu-latest", FAILING)]);
    let first = tracker.issues[&1].2.len();

    for commit in 2..50 {
        tracker.run(
            &format!("c{commit}"),
            0,
            &[job("random-ubuntu-latest", FAILING)],
        );
    }

    assert!(tracker.issues[&1].2.len() <= first + 2);
    assert_eq!(tracker.issues()[0].records.len(), 1);
}

#[test]
fn a_thousand_failing_tests_share_one_issue_kept_by_binary() {
    let log: String = (0..10)
        .flat_map(|binary| {
            std::iter::once(format!(
                "     Running tests/b{binary}.rs (target/debug/deps/b{binary}-1f)\n"
            ))
            .chain((0..100).map(move |test| {
                format!(
                    "test a_rather_long_test_name_that_fills_the_marks_{binary}_{test} ... FAILED\n"
                )
            }))
        })
        .collect();
    let jobs: Vec<Job> = ["ubuntu", "macos", "windows"]
        .iter()
        .map(|os| job(&format!("random-{os}-latest"), &log))
        .collect();
    let mut tracker = Tracker::default();

    let actions = tracker.run("c1", 0, &jobs);

    let Action::Create { title, body } = &actions[0] else {
        panic!("{actions:?}");
    };
    assert_eq!(actions.len(), 1);
    assert_eq!(title, "random: several tests fail on main");
    assert!(body.len() <= MAX_BODY);
    assert_eq!(tracker.issues()[0].keys.len(), 10);

    let again = tracker.run("c2", 0, &jobs);
    assert_eq!(kinds(&again), ["body", "comment"]);

    let fewer = "     Running tests/b3.rs (target/debug/deps/b3-1f)\ntest a_rather_long_test_name_that_fills_the_marks_3_7 ... FAILED\n";
    let shrunk = tracker.run("c2", 0, &[job("random-ubuntu-latest", fewer)]);
    assert_eq!(kinds(&shrunk), ["body", "comment"]);
    assert_eq!(tracker.issues.len(), 1);

    let passing: Vec<Job> = ["ubuntu", "macos", "windows"]
        .iter()
        .map(|os| whole(&format!("random-{os}-latest"), ""))
        .collect();
    let closed = tracker.run("c3", 30, &passing);
    assert_eq!(kinds(&closed), ["body", "comment", "close"]);
}
