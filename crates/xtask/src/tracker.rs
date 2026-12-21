use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Command;

use crate::failures;
use crate::failures::Failed;
use crate::failures::Job;
use crate::failures::Key;

const SEPARATE_ISSUES: usize = 5;
pub const MAX_BODY: usize = 60_000;
const KEY_MARK: &str = "<!-- ci-key ";
const FAILED_MARK: &str = "<!-- ci-failed ";
const PASSED_MARK: &str = "<!-- ci-passed ";
const MARK_END: &str = " -->";

#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    pub job: String,
    pub commit: String,
    pub key: Key,
    pub passed: bool,
}

#[derive(Debug, PartialEq)]
pub struct Issue {
    pub number: u64,
    pub open: bool,
    pub closed_at: u64,
    pub keys: BTreeSet<Key>,
    pub records: Vec<Record>,
}

pub struct Run<'a> {
    pub workflow: &'a str,
    pub commit: &'a str,
    pub url: &'a str,
}

pub trait History {
    fn contains(&self, commit: &str, ancestor: &str) -> Result<bool, Box<dyn Error>>;
    fn time(&self, commit: &str) -> Result<u64, Box<dyn Error>>;
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Create { title: String, body: String },
    Comment { number: u64, body: String },
    Reopen { number: u64, body: String },
    Close { number: u64, body: String },
}

impl Issue {
    pub fn parse(number: u64, text: &str) -> Option<Issue> {
        let mut lines = text.lines();
        let (state, closed_at) = lines.next()?.split_once(' ')?;
        let mut issue = Issue {
            number,
            open: state == "OPEN",
            closed_at: closed_at.trim().parse().ok()?,
            keys: BTreeSet::new(),
            records: Vec::new(),
        };
        for line in lines {
            let Some(mark) = line.trim_end_matches('\r').strip_suffix(MARK_END) else {
                continue;
            };
            if let Some(key) = mark.strip_prefix(KEY_MARK).and_then(Key::parse) {
                issue.keys.insert(key);
            } else if let Some(record) = mark.strip_prefix(FAILED_MARK).and_then(record) {
                issue.records.push(record);
            } else if let Some(record) = mark.strip_prefix(PASSED_MARK).and_then(record) {
                issue.records.push(Record {
                    passed: true,
                    ..record
                });
            }
        }
        Some(issue)
    }

    fn failing(&self) -> Vec<&Record> {
        let mut last: BTreeMap<(&str, &Key), &Record> = BTreeMap::new();
        for record in &self.records {
            last.insert((&record.job, &record.key), record);
        }
        last.into_values().filter(|record| !record.passed).collect()
    }
}

fn record(fields: &str) -> Option<Record> {
    let (job, rest) = fields.strip_prefix("job=")?.split_once(' ')?;
    let (commit, key) = rest.strip_prefix("commit=")?.split_once(' ')?;
    Some(Record {
        job: job.to_owned(),
        commit: commit.to_owned(),
        key: Key::parse(key.strip_prefix("key=")?)?,
        passed: false,
    })
}

fn marks(keys: &BTreeSet<&Key>, records: &[Record]) -> String {
    let mut marks: String = keys
        .iter()
        .map(|key| format!("{KEY_MARK}{key}{MARK_END}\n"))
        .collect();
    for record in records {
        let mark = if record.passed {
            PASSED_MARK
        } else {
            FAILED_MARK
        };
        marks.push_str(&format!(
            "{mark}job={} commit={} key={}{MARK_END}\n",
            record.job, record.commit, record.key
        ));
    }
    marks
}

fn tracking<'a>(issues: &'a [Issue], key: &Key) -> Option<&'a Issue> {
    let carrying = issues.iter().filter(|issue| issue.keys.contains(key));
    let open = carrying
        .clone()
        .filter(|issue| issue.open)
        .max_by_key(|issue| issue.number);
    open.or_else(|| carrying.max_by_key(|issue| issue.number))
}

fn stale(issue: &Issue, run: &Run, history: &impl History) -> Result<bool, Box<dyn Error>> {
    let mut passes = issue
        .records
        .iter()
        .filter(|record| record.passed)
        .peekable();
    if passes.peek().is_none() {
        return Ok(history.time(run.commit)? < issue.closed_at);
    }
    for pass in passes {
        if pass.commit != run.commit && history.contains(&pass.commit, run.commit)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn fit(header: String, sections: &[String], room: usize) -> String {
    let mut body = header;
    let mut left_out = 0;
    for section in sections {
        if body.len() + section.len() + 200 <= room {
            body.push_str(section);
        } else {
            left_out += 1;
        }
    }
    if left_out > 0 {
        body.push_str(&format!(
            "\n{left_out} more sections were left out to fit one issue, and the run's logs hold them.\n"
        ));
    }
    body
}

fn report(run: &Run, keys: &[&Key], failed: &BTreeMap<Key, Failed>, note: &str) -> String {
    let records: Vec<Record> = keys
        .iter()
        .flat_map(|key| {
            failed[*key].jobs.iter().map(|job| Record {
                job: job.clone(),
                commit: run.commit.to_owned(),
                key: (*key).clone(),
                passed: false,
            })
        })
        .collect();
    let keyset: BTreeSet<&Key> = keys.iter().copied().collect();
    let tail = format!(
        "{note}\nRun: {}\nCommit: {}\n\n{}",
        run.url,
        run.commit,
        marks(&keyset, &records)
    );
    let room = MAX_BODY - tail.len();
    let body = match keys {
        [key] => fit(failed[*key].header.clone(), &failed[*key].sections, room),
        _ => {
            let sections: Vec<String> = keys
                .iter()
                .map(|key| {
                    let failed = &failed[*key];
                    format!(
                        "\n## {}\n\n{}{}",
                        key.name(),
                        failed.header,
                        failed.sections.concat()
                    )
                })
                .collect();
            fit(
                format!("{} tests failed in {}.\n", keys.len(), run.workflow),
                &sections,
                room,
            )
        }
    };
    body + &tail
}

fn listed(jobs: &BTreeSet<&str>) -> String {
    jobs.iter()
        .map(|job| format!("`{job}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn plan(
    run: &Run,
    jobs: &[Job],
    issues: &[Issue],
    history: &impl History,
) -> Result<Vec<Action>, Box<dyn Error>> {
    let failed = failures::failed(run.workflow, jobs);
    let mut actions = Vec::new();
    let mut targets: BTreeMap<u64, (&Issue, Vec<&Key>)> = BTreeMap::new();
    let mut new = Vec::new();
    for key in failed.keys() {
        match tracking(issues, key) {
            Some(issue) => targets
                .entry(issue.number)
                .or_insert((issue, Vec::new()))
                .1
                .push(key),
            None => new.push(key),
        }
    }
    for (number, (issue, keys)) in &targets {
        let number = *number;
        if issue.open {
            let body = report(run, keys, &failed, "");
            actions.push(Action::Comment { number, body });
        } else if stale(issue, run, history)? {
            let note = format!(
                "\nThis run tested commit {}, which comes before the commit this last passed at or before the issue closed, so the issue stays closed.\n",
                run.commit
            );
            let body = report(run, keys, &failed, &note);
            actions.push(Action::Comment { number, body });
        } else {
            let body = report(run, keys, &failed, "");
            actions.push(Action::Reopen { number, body });
        }
    }
    if new.len() <= SEPARATE_ISSUES {
        for key in new {
            let body = report(run, &[key], &failed, "");
            actions.push(Action::Create {
                title: failed[key].title.clone(),
                body,
            });
        }
    } else {
        let body = report(run, &new, &failed, "");
        actions.push(Action::Create {
            title: format!("{}: several tests fail on main", run.workflow),
            body,
        });
    }
    let passed: Vec<BTreeSet<Key>> = jobs.iter().map(|job| failures::passed(&job.log)).collect();
    for issue in issues {
        if !issue.open || targets.contains_key(&issue.number) {
            continue;
        }
        let failing = issue.failing();
        let mut passes = Vec::new();
        for record in &failing {
            let Some(index) = jobs.iter().position(|job| job.name == record.job) else {
                continue;
            };
            if record.key.passes_in(&jobs[index], &passed[index])
                && history.contains(run.commit, &record.commit)?
            {
                passes.push(Record {
                    commit: run.commit.to_owned(),
                    passed: true,
                    ..(*record).clone()
                });
            }
        }
        if passes.is_empty() {
            continue;
        }
        let passing: BTreeSet<&str> = passes.iter().map(|pass| pass.job.as_str()).collect();
        let still: BTreeSet<&str> = failing
            .iter()
            .filter(|record| {
                !passes
                    .iter()
                    .any(|pass| pass.job == record.job && pass.key == record.key)
            })
            .map(|record| record.job.as_str())
            .collect();
        let tail = format!("\nRun: {}\n\n{}", run.url, marks(&BTreeSet::new(), &passes));
        let number = issue.number;
        if still.is_empty() {
            let body = format!(
                "Passes at commit {} in {}, every job it last failed in, so this closes.\n{tail}",
                run.commit,
                listed(&passing)
            );
            actions.push(Action::Close { number, body });
        } else {
            let body = format!(
                "Passes at commit {} in {}. It still fails in {} as last reported.\n{tail}",
                run.commit,
                listed(&passing),
                listed(&still)
            );
            actions.push(Action::Comment { number, body });
        }
    }
    Ok(actions)
}

struct Git;

impl History for Git {
    fn contains(&self, commit: &str, ancestor: &str) -> Result<bool, Box<dyn Error>> {
        let status = Command::new("git")
            .args(["merge-base", "--is-ancestor", ancestor, commit])
            .status()?;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(format!("git cannot tell whether {commit} holds {ancestor}").into()),
        }
    }

    fn time(&self, commit: &str) -> Result<u64, Box<dyn Error>> {
        let output = Command::new("git")
            .args(["show", "--no-patch", "--format=%ct", commit])
            .output()?;
        if !output.status.success() {
            return Err(format!("git cannot show commit {commit}").into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().parse()?)
    }
}

fn read_jobs(logs: &Path) -> Result<Vec<Job>, Box<dyn Error>> {
    let mut jobs = Vec::new();
    if !logs.is_dir() {
        return Ok(jobs);
    }
    let mut dirs: Vec<_> = fs::read_dir(logs)?.collect::<Result<_, _>>()?;
    dirs.sort_by_key(|entry| entry.file_name());
    for dir in dirs {
        let name = dir.file_name().to_string_lossy().into_owned();
        let mut job = Job {
            name: name.strip_prefix("log-").unwrap_or(&name).to_owned(),
            log: String::new(),
            passed: false,
        };
        let mut files: Vec<_> = fs::read_dir(dir.path())?.collect::<Result<_, _>>()?;
        files.sort_by_key(|entry| entry.file_name());
        for file in files {
            if file.file_name() == "passed" {
                job.passed = true;
            } else {
                job.log
                    .push_str(&String::from_utf8_lossy(&fs::read(file.path())?));
            }
        }
        jobs.push(job);
    }
    Ok(jobs)
}

fn read_issues(dir: &Path) -> Result<Vec<Issue>, Box<dyn Error>> {
    let mut issues = Vec::new();
    for file in fs::read_dir(dir)? {
        let file = file?;
        let name = file.file_name().to_string_lossy().into_owned();
        let number = name.parse()?;
        let text = fs::read_to_string(file.path())?;
        issues.push(
            Issue::parse(number, &text)
                .ok_or_else(|| format!("issue file {name} has no state line"))?,
        );
    }
    Ok(issues)
}

pub fn run(args: &[&str]) -> Result<Vec<String>, Box<dyn Error>> {
    let [logs, issues, out, workflow, commit, url] = args else {
        return Err(
            "usage: xtask failures <logs directory> <issues directory> <actions directory> <workflow> <commit> <run url>"
                .into(),
        );
    };
    let run = Run {
        workflow,
        commit,
        url,
    };
    let jobs = read_jobs(Path::new(logs))?;
    let issues = read_issues(Path::new(issues))?;
    fs::create_dir_all(out)?;
    for (index, action) in plan(&run, &jobs, &issues, &Git)?.into_iter().enumerate() {
        let (name, text) = match action {
            Action::Create { title, body } => {
                (format!("{index:03}-create"), format!("{title}\n{body}"))
            }
            Action::Comment { number, body } => (format!("{index:03}-comment-{number}"), body),
            Action::Reopen { number, body } => (format!("{index:03}-reopen-{number}"), body),
            Action::Close { number, body } => (format!("{index:03}-close-{number}"), body),
        };
        fs::write(Path::new(out).join(format!("{name}.md")), text)?;
    }
    Ok(Vec::new())
}

#[cfg(test)]
#[path = "tracker.test.rs"]
mod tests;
