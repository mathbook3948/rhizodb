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
const NAMED_TESTS: usize = 50;
pub const MAX_BODY: usize = 65_000;
const STATE_MARK: &str = "<!-- ci-state -->";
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
    pub report: String,
    pub records: Vec<Record>,
    pub keys: BTreeSet<Key>,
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
    Reopen { number: u64 },
    Body { number: u64, body: String },
    Comment { number: u64, body: String },
    Close { number: u64 },
}

impl Issue {
    pub fn parse(number: u64, text: &str) -> Option<Issue> {
        let (state, body) = text.split_once('\n').unwrap_or((text, ""));
        let (state, closed_at) = state.split_once(' ')?;
        let (report, marks) = body.split_once(STATE_MARK).unwrap_or((body, ""));
        let mut keys: BTreeMap<&str, Key> = BTreeMap::new();
        let mut records = Vec::new();
        for line in marks.lines() {
            let Some(mark) = line.trim_end_matches('\r').strip_suffix(MARK_END) else {
                continue;
            };
            if let Some((index, key)) = mark
                .strip_prefix(KEY_MARK)
                .and_then(|rest| rest.split_once(' '))
            {
                if let Some(key) = Key::parse(key) {
                    keys.insert(index, key);
                }
            } else if let Some(fields) = mark.strip_prefix(FAILED_MARK) {
                records.extend(parse_records(fields, &keys, false)?);
            } else if let Some(fields) = mark.strip_prefix(PASSED_MARK) {
                records.extend(parse_records(fields, &keys, true)?);
            }
        }
        Some(Issue {
            number,
            open: state == "open",
            closed_at: closed_at.trim().parse().ok()?,
            report: report.trim_end().to_owned(),
            records,
            keys: keys.into_values().collect(),
        })
    }

    fn failing(&self) -> Vec<&Record> {
        self.records
            .iter()
            .filter(|record| !record.passed)
            .collect()
    }

    fn with(&self, keys: &[&Key], new: Vec<Record>) -> String {
        let mut latest: BTreeMap<(String, Key), Record> = BTreeMap::new();
        for record in self.records.iter().cloned().chain(new) {
            latest.insert((record.job.clone(), record.key.clone()), record);
        }
        let mut all: BTreeSet<&Key> = self.keys.iter().collect();
        all.extend(keys.iter().copied());
        let records: Vec<Record> = latest.into_values().collect();
        body(&self.report, &all, &records)
    }
}

fn parse_records(fields: &str, keys: &BTreeMap<&str, Key>, passed: bool) -> Option<Vec<Record>> {
    let (job, rest) = fields.strip_prefix("job=")?.split_once(' ')?;
    let (commit, indexes) = rest.strip_prefix("commit=")?.split_once(' ')?;
    indexes
        .strip_prefix("keys=")?
        .split(',')
        .map(|index| {
            Some(Record {
                job: job.to_owned(),
                commit: commit.to_owned(),
                key: keys.get(index)?.clone(),
                passed,
            })
        })
        .collect()
}

fn marks(keys: &BTreeSet<&Key>, records: &[Record]) -> String {
    let index: BTreeMap<&Key, usize> = keys.iter().copied().zip(0..).collect();
    let mut marks = format!("{STATE_MARK}\n");
    for (key, number) in &index {
        marks.push_str(&format!("{KEY_MARK}{number} {key}{MARK_END}\n"));
    }
    let mut grouped: BTreeMap<(bool, &str, &str), Vec<usize>> = BTreeMap::new();
    for record in records {
        grouped
            .entry((record.passed, &record.job, &record.commit))
            .or_default()
            .push(index[&record.key]);
    }
    for ((passed, job, commit), numbers) in grouped {
        let mark = if passed { PASSED_MARK } else { FAILED_MARK };
        let numbers: Vec<String> = numbers.iter().map(usize::to_string).collect();
        marks.push_str(&format!(
            "{mark}job={job} commit={commit} keys={}{MARK_END}\n",
            numbers.join(",")
        ));
    }
    marks
}

fn body(report: &str, keys: &BTreeSet<&Key>, records: &[Record]) -> String {
    let marks = marks(keys, records);
    if report.len() + marks.len() + 2 <= MAX_BODY {
        return format!("{report}\n\n{marks}");
    }
    let first = report.lines().next().unwrap_or_default();
    format!(
        "{first}\n\nThe report was cut to make room for the failure record, and the run's logs hold it.\n\n{marks}"
    )
}

fn tracking<'a>(issues: &'a [Issue], key: &Key) -> Option<&'a Issue> {
    let carrying = issues.iter().filter(|issue| issue.keys.contains(key));
    let open = carrying
        .clone()
        .filter(|issue| issue.open)
        .max_by_key(|issue| issue.number);
    open.or_else(|| carrying.max_by_key(|issue| issue.number))
        .or_else(|| {
            let coarse = key.coarse();
            issues
                .iter()
                .filter(|issue| issue.open && coarse != *key && issue.keys.contains(&coarse))
                .max_by_key(|issue| issue.number)
        })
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

fn failures_of(run: &Run, keys: &[&Key], failed: &BTreeMap<Key, Failed>) -> Vec<Record> {
    keys.iter()
        .flat_map(|key| {
            let jobs = &failed[*key].jobs;
            let jobs: Vec<&str> = if jobs.is_empty() {
                vec![run.workflow]
            } else {
                jobs.iter().map(String::as_str).collect()
            };
            jobs.into_iter().map(|job| Record {
                job: job.to_owned(),
                commit: run.commit.to_owned(),
                key: (*key).clone(),
                passed: false,
            })
        })
        .collect()
}

fn report(run: &Run, keys: &[&Key], failed: &BTreeMap<Key, Failed>, room: usize) -> String {
    let tail = format!("\nRun: {}\nCommit: {}\n", run.url, run.commit);
    let room = room.saturating_sub(tail.len());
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

fn create(run: &Run, keys: &[&Key], failed: &BTreeMap<Key, Failed>, title: String) -> Action {
    let records = failures_of(run, keys, failed);
    let keyset: BTreeSet<&Key> = keys.iter().copied().collect();
    let room = MAX_BODY.saturating_sub(marks(&keyset, &records).len() + 2);
    let report = report(run, keys, failed, room);
    Action::Create {
        title,
        body: body(report.trim_end(), &keyset, &records),
    }
}

fn passes(
    run: &Run,
    issue: &Issue,
    jobs: &[Job],
    passed: &[BTreeSet<Key>],
    history: &impl History,
) -> Result<Vec<Record>, Box<dyn Error>> {
    let mut passes = Vec::new();
    for record in issue.failing() {
        let Some(index) = jobs.iter().position(|job| job.name == record.job) else {
            continue;
        };
        if record.key.passes_in(&jobs[index], &passed[index])
            && history.contains(run.commit, &record.commit)?
        {
            passes.push(Record {
                commit: run.commit.to_owned(),
                passed: true,
                ..record.clone()
            });
        }
    }
    Ok(passes)
}

pub fn plan(
    run: &Run,
    jobs: &[Job],
    issues: &[Issue],
    history: &impl History,
) -> Result<Vec<Action>, Box<dyn Error>> {
    let mut failed = failures::failed(run.workflow, jobs);
    let untracked: Vec<Key> = failed
        .keys()
        .filter(|key| tracking(issues, key).is_none())
        .cloned()
        .collect();
    if untracked.len() > NAMED_TESTS {
        for key in untracked {
            let coarse = key.coarse();
            if coarse != key {
                let detail = failed
                    .remove(&key)
                    .expect("an untracked key is a failed key");
                let shared = failed.entry(coarse.clone()).or_insert_with(|| Failed {
                    title: failures::title(&coarse),
                    header: format!("Tests in `{}` failed in {}.\n", coarse.name(), run.workflow),
                    sections: Vec::new(),
                    jobs: BTreeSet::new(),
                });
                shared.sections.extend(detail.sections);
                shared.jobs.extend(detail.jobs);
            }
        }
    }
    let passed: Vec<BTreeSet<Key>> = jobs.iter().map(|job| failures::passed(&job.log)).collect();
    let mut actions = Vec::new();
    let mut targets: BTreeMap<u64, Vec<&Key>> = BTreeMap::new();
    let mut new = Vec::new();
    for key in failed.keys() {
        match tracking(issues, key) {
            Some(issue) => targets.entry(issue.number).or_default().push(key),
            None => new.push(key),
        }
    }
    for issue in issues {
        let number = issue.number;
        if let Some(keys) = targets.get(&number) {
            let report = report(run, keys, &failed, MAX_BODY);
            if !issue.open && stale(issue, run, history)? {
                let note = format!(
                    "This run tested commit {}, which comes before the commit this last passed at or before the issue closed, so the issue stays closed.\n\n",
                    run.commit
                );
                actions.push(Action::Comment {
                    number,
                    body: note + &report,
                });
                continue;
            }
            if !issue.open {
                actions.push(Action::Reopen { number });
            }
            let body = issue.with(keys, failures_of(run, keys, &failed));
            actions.push(Action::Body { number, body });
            actions.push(Action::Comment {
                number,
                body: report,
            });
            continue;
        }
        if !issue.open {
            continue;
        }
        let passes = passes(run, issue, jobs, &passed, history)?;
        let still: BTreeSet<&str> = issue
            .failing()
            .into_iter()
            .filter(|record| {
                !passes
                    .iter()
                    .any(|pass| pass.job == record.job && pass.key == record.key)
            })
            .map(|record| record.job.as_str())
            .collect();
        if !passes.is_empty() {
            let passing: BTreeSet<&str> = passes.iter().map(|pass| pass.job.as_str()).collect();
            let what = if still.is_empty() {
                "every job it last failed in, so this closes".to_owned()
            } else {
                format!("but it still fails in {} as last reported", listed(&still))
            };
            let comment = format!(
                "Passes at commit {} in {}, {what}.\n\nRun: {}\n",
                run.commit,
                listed(&passing),
                run.url
            );
            actions.push(Action::Body {
                number,
                body: issue.with(&[], passes),
            });
            actions.push(Action::Comment {
                number,
                body: comment,
            });
        }
        if still.is_empty() && !issue.records.is_empty() {
            actions.push(Action::Close { number });
        }
    }
    if new.len() <= SEPARATE_ISSUES {
        for key in new {
            actions.push(create(run, &[key], &failed, failed[key].title.clone()));
        }
    } else {
        let title = format!("{}: several tests fail on main", run.workflow);
        actions.push(create(run, &new, &failed, title));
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
            Action::Reopen { number } => (format!("{index:03}-reopen-{number}"), String::new()),
            Action::Body { number, body } => (format!("{index:03}-body-{number}"), body),
            Action::Comment { number, body } => (format!("{index:03}-comment-{number}"), body),
            Action::Close { number } => (format!("{index:03}-close-{number}"), String::new()),
        };
        fs::write(Path::new(out).join(format!("{name}.md")), text)?;
    }
    Ok(Vec::new())
}

#[cfg(test)]
#[path = "tracker.test.rs"]
mod tests;
