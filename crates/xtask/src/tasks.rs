use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::Path;

const MISE: &str = "mise.toml";
const WORKFLOWS: &str = ".github/workflows";

/// Tasks that measure the engine or rewrite files in the repository, so a person runs them and
/// reads or commits what they produce. Every other task checks the code and must run from a
/// workflow.
pub const ON_DEMAND: &[&str] = &[
    "docs",
    "bench",
    "bench-servers",
    "bench-engines",
    "size-report",
    "bench-readme",
];

#[derive(Debug, PartialEq, Eq)]
pub struct Task<'a> {
    pub name: &'a str,
    pub command: Option<&'a str>,
    pub calls: Vec<&'a str>,
}

fn quoted(text: &str) -> Vec<&str> {
    text.split('"').skip(1).step_by(2).collect()
}

pub fn tasks(mise: &str) -> Vec<Task<'_>> {
    let mut tasks: Vec<Task> = Vec::new();
    let mut in_task = false;
    let mut in_depends = false;
    for line in mise.lines() {
        if let Some(name) = line
            .strip_prefix("[tasks.")
            .and_then(|rest| rest.strip_suffix(']'))
        {
            tasks.push(Task {
                name,
                command: None,
                calls: Vec::new(),
            });
            in_task = true;
            continue;
        }
        if line.starts_with('[') {
            in_task = false;
        }
        let Some(task) = tasks.last_mut().filter(|_| in_task) else {
            continue;
        };
        let line = line.trim();
        if in_depends {
            task.calls.extend(quoted(line));
            in_depends = !line.contains(']');
        } else if let Some(depends) = line.strip_prefix("depends = ") {
            task.calls.extend(quoted(depends));
            in_depends = !depends.contains(']');
        } else if let Some(called) = line.strip_prefix("{ task = ") {
            task.calls.extend(quoted(called).first());
        } else if let Some(run) = line.strip_prefix("run = \"") {
            task.command = run.strip_suffix('"');
        }
    }
    tasks
}

fn run_lines(workflow: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut block: Option<usize> = None;
    for line in workflow.lines() {
        let indent = line.len() - line.trim_start().len();
        let text = line.trim();
        if let Some(run_indent) = block {
            if text.is_empty() {
                continue;
            }
            if indent > run_indent {
                if !text.starts_with('#') {
                    lines.push(text);
                }
                continue;
            }
            block = None;
        }
        let Some(value) = text.strip_prefix("- ").unwrap_or(text).strip_prefix("run:") else {
            continue;
        };
        let value = value.trim();
        if value.starts_with(['|', '>']) {
            block = Some(indent);
        } else {
            lines.push(value);
        }
    }
    lines
}

fn runs_command(step: &str, command: &str) -> bool {
    step.strip_prefix(command)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

fn named_by_mise_run(step: &str) -> impl Iterator<Item = &str> {
    step.split("mise run ").skip(1).filter_map(|rest| {
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(rest.len());
        (end > 0).then(|| &rest[..end])
    })
}

pub fn run_by_workflows<'a>(tasks: &[Task<'a>], workflows: &[&str]) -> BTreeSet<&'a str> {
    let steps: Vec<&str> = workflows
        .iter()
        .flat_map(|workflow| run_lines(workflow))
        .collect();
    let mut reached: BTreeSet<&str> = tasks
        .iter()
        .filter(|task| {
            steps.iter().any(|step| {
                named_by_mise_run(step).any(|name| name == task.name)
                    || task
                        .command
                        .is_some_and(|command| runs_command(step, command))
            })
        })
        .map(|task| task.name)
        .collect();
    let mut pending: Vec<&str> = reached.iter().copied().collect();
    while let Some(name) = pending.pop() {
        let Some(task) = tasks.iter().find(|task| task.name == name) else {
            continue;
        };
        for &called in &task.calls {
            if reached.insert(called) {
                pending.push(called);
            }
        }
    }
    reached
}

pub fn problems(tasks: &[Task], workflows: &[&str], on_demand: &[&str]) -> Vec<String> {
    let reached = run_by_workflows(tasks, workflows);
    let mut problems = Vec::new();
    for task in tasks {
        let listed = on_demand.contains(&task.name);
        let run = reached.contains(task.name);
        if !listed && !run {
            problems.push(format!(
                "`mise run {}` checks the code, but no workflow in {WORKFLOWS} runs it, so it runs only when someone remembers it",
                task.name
            ));
        }
        if listed && run {
            problems.push(format!(
                "`mise run {}` is listed as run on demand in crates/xtask/src/tasks.rs, but a workflow runs it",
                task.name
            ));
        }
    }
    for &name in on_demand {
        if !tasks.iter().any(|task| task.name == name) {
            problems.push(format!(
                "crates/xtask/src/tasks.rs lists `{name}` as run on demand, but {MISE} has no such task"
            ));
        }
    }
    problems
}

pub fn check(workspace_root: &Path) -> Result<Vec<String>, Box<dyn Error>> {
    let mise = fs::read_to_string(workspace_root.join(MISE))?;
    let mut workflows = Vec::new();
    for entry in fs::read_dir(workspace_root.join(WORKFLOWS))? {
        workflows.push(fs::read_to_string(entry?.path())?);
    }
    let workflows: Vec<&str> = workflows.iter().map(String::as_str).collect();
    Ok(problems(&tasks(&mise), &workflows, ON_DEMAND))
}

#[cfg(test)]
#[path = "tasks.test.rs"]
mod tests;
