use super::*;

const MISE: &str = r#"[tools]
rust = { version = "1.100.0" }

[tasks.check-fast]
run = [
  "cargo fmt --all --check",
]

[tasks.check]
depends = ["check-fast"]
run = [
  "cargo test",
]

[tasks.deep]
run = [
  "cargo test --release",
  { task = "deep-parallel" },
]

[tasks.deep-parallel]
depends = [
  "extensions",
]
run = "cargo test --release --tests"

[tasks.fuzz]
run = "sh fuzz/run.sh"

[tasks.models]
run = "cargo test --release -- models"

[tasks.bench]
run = "cargo run --release"
[tasks.extensions]
run = "bash extensions.sh"

[hooks]
postinstall = "git config core.hooksPath .githooks"
"#;

const CHECK: &str = "jobs:\n  check:\n    steps:\n      - run: mise run check\n";
const NIGHTLY: &str = "jobs:\n  deep:\n    steps:\n      - shell: bash\n        run: |\n          mise run deep 2>&1 | tee deep.log\n  fuzz:\n    steps:\n      - run: sh fuzz/run.sh 600 2>&1 | tee fuzz.log\n";

fn names<'a>(tasks: &[Task<'a>]) -> Vec<&'a str> {
    tasks.iter().map(|task| task.name).collect()
}

#[test]
fn reads_every_task_and_nothing_after_another_table() {
    let tasks = tasks(MISE);

    assert_eq!(
        names(&tasks),
        vec![
            "check-fast",
            "check",
            "deep",
            "deep-parallel",
            "fuzz",
            "models",
            "bench",
            "extensions"
        ]
    );
    assert_eq!(tasks[1].calls, vec!["check-fast"]);
    assert_eq!(tasks[2].calls, vec!["deep-parallel"]);
    assert_eq!(tasks[3].calls, vec!["extensions"]);
    assert_eq!(tasks[4].command, Some("sh fuzz/run.sh"));
    assert_eq!(tasks[7].command, Some("bash extensions.sh"));
    assert!(tasks[0].command.is_none());
}

#[test]
fn follows_dependencies_and_called_tasks_from_what_a_workflow_runs() {
    let tasks = tasks(MISE);

    let reached = run_by_workflows(&tasks, &[CHECK, NIGHTLY]);

    assert_eq!(
        reached.into_iter().collect::<Vec<_>>(),
        vec![
            "check",
            "check-fast",
            "deep",
            "deep-parallel",
            "extensions",
            "fuzz"
        ]
    );
}

#[test]
fn counts_a_step_that_runs_the_task_command_itself() {
    let tasks = tasks(MISE);
    let workflow = "steps:\n  - run: sh fuzz/run.sh.bak\n  - run: |+\n      bash extensions.sh\n";

    let reached = run_by_workflows(&tasks, &[workflow]);

    assert_eq!(reached.into_iter().collect::<Vec<_>>(), vec!["extensions"]);
}

#[test]
fn counts_only_run_values_and_the_lines_of_run_blocks() {
    let tasks = tasks(MISE);
    let workflow = "jobs:\n  a:\n    steps:\n      - name: mise run models\n        env:\n          NOTE: mise run models\n        run: |\n          # mise run models\n          echo start\n\n          mise run check\n      - run: echo done\n      - name: mise run bench\n";

    let reached = run_by_workflows(&tasks, &[workflow]);

    assert_eq!(
        reached.into_iter().collect::<Vec<_>>(),
        vec!["check", "check-fast"]
    );
}

#[test]
fn does_not_count_a_task_whose_name_only_starts_another() {
    let tasks = tasks(MISE);

    let reached = run_by_workflows(&tasks, &["- run: mise run check-fast\n"]);

    assert!(!reached.contains("check"));
}

#[test]
fn reports_a_checking_task_that_no_workflow_runs() {
    let tasks = tasks(MISE);

    let problems = problems(&tasks, &[CHECK, NIGHTLY], &["bench"]);

    assert_eq!(problems.len(), 1);
    assert!(problems[0].starts_with("`mise run models` checks the code"));
}

#[test]
fn reports_an_on_demand_task_that_a_workflow_runs_or_that_is_gone() {
    let tasks = tasks(MISE);
    let workflow = "- run: mise run models\n- run: mise run bench\n";

    let problems = problems(&tasks, &[CHECK, NIGHTLY, workflow], &["bench", "removed"]);

    assert_eq!(problems.len(), 2);
    assert!(problems[0].starts_with("`mise run bench` is listed as run on demand"));
    assert!(problems[1].contains("lists `removed` as run on demand"));
}
