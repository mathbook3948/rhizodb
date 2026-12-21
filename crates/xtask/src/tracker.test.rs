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
            .map(|(number, (open, closed_at, text))| {
                let state = if *open { "OPEN" } else { "CLOSED" };
                Issue::parse(*number, &format!("{state} {closed_at}\n{text}")).unwrap()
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
                Action::Comment { number, body } => self.issues.get_mut(number).unwrap().2 += body,
                Action::Reopen { number, body } => {
                    let issue = self.issues.get_mut(number).unwrap();
                    issue.0 = true;
                    issue.2 += body;
                }
                Action::Close { number, body } => {
                    let issue = self.issues.get_mut(number).unwrap();
                    issue.0 = false;
                    issue.1 = closes_at;
                    issue.2 += body;
                }
            }
        }
        actions
    }

    fn open(&self, number: u64) -> bool {
        self.issues[&number].0
    }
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
            Action::Comment { .. } => "comment",
            Action::Reopen { .. } => "reopen",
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

    assert_eq!(kinds(&actions), ["comment"]);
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

    assert_eq!(kinds(&actions), ["close"]);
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
    let Action::Comment { body, .. } = &first[0] else {
        panic!("{first:?}");
    };
    assert!(body.contains("still fails in `random-macos-latest`"));
    assert!(tracker.open(1));

    let second = tracker.run("c3", 30, &[whole("random-macos-latest", PASSING)]);
    assert_eq!(kinds(&second), ["close"]);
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

    let Action::Comment { body, .. } = &actions[0] else {
        panic!("{actions:?}");
    };
    assert!(body.contains("stays closed"));
    assert!(!tracker.open(1));
    assert_eq!(tracker.issues.len(), 1);
}

#[test]
fn a_failure_after_the_pass_that_closed_it_reopens_the_same_issue() {
    let mut tracker = Tracker::default();
    tracker.run("c1", 0, &[job("random-ubuntu-latest", FAILING)]);
    tracker.run("c2", 20, &[whole("random-ubuntu-latest", PASSING)]);

    let actions = tracker.run("c2", 0, &[job("random-ubuntu-latest", FAILING)]);

    assert_eq!(kinds(&actions), ["reopen"]);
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
    assert_eq!(kinds(&newer), ["reopen"]);
}

#[test]
fn a_job_that_passes_whole_closes_a_failure_its_log_no_longer_names() {
    let mut tracker = Tracker::default();
    tracker.run("c1", 0, &[job("random-ubuntu-latest", FAILING)]);

    let actions = tracker.run("c2", 20, &[whole("random-ubuntu-latest", "")]);

    assert_eq!(kinds(&actions), ["close"]);
}

#[test]
fn a_failed_job_without_a_named_test_closes_once_the_job_passes() {
    let mut tracker = Tracker::default();
    tracker.run("c1", 0, &[job("fuzz", "error: crash in parse\n")]);

    let still = tracker.run("c2", 0, &[job("fuzz", "error: crash in parse\n")]);
    assert_eq!(kinds(&still), ["comment"]);

    let actions = tracker.run("c3", 30, &[whole("fuzz", "done\n")]);
    assert_eq!(kinds(&actions), ["close"]);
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
    assert_eq!(kinds(&partly), ["create", "comment"]);
    assert!(tracker.open(1));

    let all = tracker.run("c3", 30, &[whole("random-macos-latest", &passing)]);
    assert_eq!(kinds(&all), ["close", "close"]);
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
