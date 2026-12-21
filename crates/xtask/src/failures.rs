use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;

const OUTPUT_LINES: usize = 60;
const OUTPUT_BYTES: usize = 6_000;
const TAIL_LINES: usize = 40;
const SEED_KEY: &str = "RHIZODB_TEST_SEED=";

#[derive(Debug, PartialEq)]
pub struct Failure {
    pub binary: String,
    pub test: Option<String>,
    pub seeds: Vec<String>,
    pub output: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    Test { binary: String, test: String },
    Crash { binary: String },
    Job { job: String },
    Run { workflow: String },
}

pub struct Job {
    pub name: String,
    pub log: String,
    pub passed: bool,
}

pub struct Failed {
    pub title: String,
    pub header: String,
    pub sections: Vec<String>,
    pub jobs: BTreeSet<String>,
}

fn header_binary(line: &str) -> Option<String> {
    if let Some(running) = line.strip_prefix("     Running ") {
        let path = running
            .rsplit_once(" (")
            .map_or(running, |(_, path)| path.trim_end_matches(')'));
        let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let file = file.strip_suffix(".exe").unwrap_or(file);
        let name = file.rsplit_once('-').map_or(file, |(name, _)| name);
        return Some(name.to_owned());
    }
    line.strip_prefix("   Doc-tests ")
        .map(|krate| format!("{} doctests", krate.trim()))
}

fn seeds_in<'a>(lines: impl Iterator<Item = &'a str>, prefix: &str) -> Vec<String> {
    let key = format!("{prefix}{SEED_KEY}");
    let mut seeds: Vec<String> = lines
        .filter_map(|line| line.split_once(&key).map(|(_, seed)| seed))
        .map(|seed| seed.chars().take_while(char::is_ascii_digit).collect())
        .filter(|seed: &String| !seed.is_empty())
        .collect();
    seeds.sort();
    seeds.dedup();
    seeds
}

pub fn parse(log: &str) -> Vec<Failure> {
    let lines: Vec<&str> = log
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    let mut binary = String::new();
    let mut binary_start = 0;
    let mut failures: Vec<Failure> = Vec::new();
    let mut open: Option<usize> = None;
    for (number, line) in lines.iter().enumerate() {
        if let Some(index) = open {
            if *line == "failures:" || line.starts_with("test result: ") {
                open = None;
            } else if let Some(test) = failed_block(line) {
                open = Some(failure_index(&mut failures, &binary, test));
            } else {
                failures[index].output.push((*line).to_owned());
            }
        } else if let Some(name) = header_binary(line) {
            binary = name;
            binary_start = number;
        } else if let Some(test) = failed_block(line) {
            open = Some(failure_index(&mut failures, &binary, test));
        } else if let Some(test) = line
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" ... FAILED"))
        {
            failure_index(&mut failures, &binary, test);
        } else if line.starts_with("error: test failed, to rerun pass ")
            && !failures.iter().any(|failure| failure.binary == binary)
        {
            let start = binary_start.max(number.saturating_sub(TAIL_LINES));
            let output: Vec<String> = lines[start..number]
                .iter()
                .map(|line| (*line).to_owned())
                .collect();
            failures.push(Failure {
                binary: binary.clone(),
                test: None,
                seeds: seeds_in(output.iter().map(String::as_str), ""),
                output,
            });
        }
    }
    for failure in &mut failures {
        if let Some(test) = &failure.test {
            let announced = seeds_in(lines.iter().copied(), &format!("{test} runs with "));
            let printed = seeds_in(failure.output.iter().map(String::as_str), "");
            let mut seeds: Vec<String> = announced.into_iter().chain(printed).collect();
            seeds.sort();
            seeds.dedup();
            failure.seeds = seeds;
        }
    }
    failures
}

fn failed_block(line: &str) -> Option<&str> {
    line.strip_prefix("---- ")
        .and_then(|rest| rest.strip_suffix(" stdout ----"))
}

fn failure_index(failures: &mut Vec<Failure>, binary: &str, test: &str) -> usize {
    match failures
        .iter()
        .position(|failure| failure.binary == binary && failure.test.as_deref() == Some(test))
    {
        Some(index) => index,
        None => {
            failures.push(Failure {
                binary: binary.to_owned(),
                test: Some(test.to_owned()),
                seeds: Vec::new(),
                output: Vec::new(),
            });
            failures.len() - 1
        }
    }
}

impl Key {
    pub fn parse(text: &str) -> Option<Key> {
        let (kind, rest) = text.split_once(' ')?;
        let rest = rest.to_owned();
        match kind {
            "test" => {
                let (binary, test) = rest.split_once('|')?;
                Some(Key::Test {
                    binary: binary.to_owned(),
                    test: test.to_owned(),
                })
            }
            "crash" => Some(Key::Crash { binary: rest }),
            "job" => Some(Key::Job { job: rest }),
            "run" => Some(Key::Run { workflow: rest }),
            _ => None,
        }
    }

    pub fn coarse(&self) -> Key {
        match self {
            Key::Test { binary, .. } => Key::Crash {
                binary: binary.clone(),
            },
            key => key.clone(),
        }
    }

    pub fn passes_in(&self, job: &Job, passed: &BTreeSet<Key>) -> bool {
        job.passed || passed.contains(self)
    }

    pub fn name(&self) -> &str {
        match self {
            Key::Test { test, .. } => test,
            Key::Crash { binary } => binary,
            Key::Job { job } => job,
            Key::Run { workflow } => workflow,
        }
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Key::Test { binary, test } => write!(f, "test {binary}|{test}"),
            Key::Crash { binary } => write!(f, "crash {binary}"),
            Key::Job { job } => write!(f, "job {job}"),
            Key::Run { workflow } => write!(f, "run {workflow}"),
        }
    }
}

impl Failure {
    fn key(&self) -> Key {
        match &self.test {
            Some(test) => Key::Test {
                binary: self.binary.clone(),
                test: test.clone(),
            },
            None => Key::Crash {
                binary: self.binary.clone(),
            },
        }
    }
}

pub fn passed(log: &str) -> BTreeSet<Key> {
    let mut binary = String::new();
    let mut passed = BTreeSet::new();
    for line in log.lines().map(|line| line.trim_end_matches('\r')) {
        if let Some(name) = header_binary(line) {
            binary = name;
        } else if let Some(test) = line
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" ... ok"))
        {
            passed.insert(Key::Test {
                binary: binary.clone(),
                test: test.to_owned(),
            });
        } else if line.starts_with("test result: ok.") {
            passed.insert(Key::Crash {
                binary: binary.clone(),
            });
        }
    }
    passed
}

pub fn title(key: &Key) -> String {
    match key {
        Key::Test { binary, test } => format!("{binary}: {test} fails on main"),
        Key::Crash { binary } => format!("{binary} dies without a test result on main"),
        Key::Job { job } => format!("job {job} fails on main"),
        Key::Run { workflow } => format!("{workflow} fails on main"),
    }
}

pub fn failed(workflow: &str, jobs: &[Job]) -> BTreeMap<Key, Failed> {
    let mut failed: BTreeMap<Key, Failed> = BTreeMap::new();
    let mut add = |key: Key, header: String, job: &str, section: String| {
        let entry = failed.entry(key.clone()).or_insert_with(|| Failed {
            title: title(&key),
            header,
            sections: Vec::new(),
            jobs: BTreeSet::new(),
        });
        entry.sections.push(section);
        entry.jobs.insert(job.to_owned());
    };
    for job in jobs {
        let failures = parse(&job.log);
        if failures.is_empty() && !job.passed {
            let lines: Vec<&str> = job.log.lines().collect();
            let tail = cut(&lines[lines.len().saturating_sub(TAIL_LINES)..]);
            add(
                Key::Job {
                    job: job.name.clone(),
                },
                format!("Job `{}` failed in {workflow}.\n", job.name),
                &job.name,
                format!(
                    "\nThe log of `{}` names no failing test. Its last lines:\n\n```\n{tail}\n```\n",
                    job.name
                ),
            );
        }
        for failure in failures {
            let header = match &failure.test {
                Some(test) => format!("`{test}` in `{}` failed in {workflow}.\n", failure.binary),
                None => format!(
                    "`{}` exited without reporting a failed test in {workflow}, as a crash or abort does.\n",
                    failure.binary
                ),
            };
            add(
                failure.key(),
                header,
                &job.name,
                job_section(&job.name, &failure),
            );
        }
    }
    if jobs.is_empty() {
        failed.insert(
            Key::Run {
                workflow: workflow.to_owned(),
            },
            Failed {
                title: title(&Key::Run {
                    workflow: workflow.to_owned(),
                }),
                header: format!("{workflow} failed.\n"),
                sections: vec![
                    "No job of the run uploaded a log, so the run page holds the failure.\n"
                        .to_owned(),
                ],
                jobs: BTreeSet::new(),
            },
        );
    }
    failed
}

fn cut(lines: &[impl AsRef<str>]) -> String {
    let mut shown = String::new();
    let mut kept = 0;
    for line in lines.iter().take(OUTPUT_LINES) {
        let line = line.as_ref();
        if shown.len() + line.len() + 1 > OUTPUT_BYTES {
            let room = OUTPUT_BYTES.saturating_sub(shown.len());
            shown.extend(line.chars().take_while({
                let mut used = 0;
                move |c| {
                    used += c.len_utf8();
                    used <= room
                }
            }));
            shown.push('\n');
            kept += 1;
            break;
        }
        shown.push_str(line);
        shown.push('\n');
        kept += 1;
    }
    let dropped = lines.len() - kept;
    if dropped > 0 {
        shown.push_str(&format!(
            "[{dropped} more lines of output were cut, and the run's logs hold them]\n"
        ));
    }
    shown
}

fn job_section(job: &str, failure: &Failure) -> String {
    let seeds = match failure.seeds.as_slice() {
        [] => "The log names no seed.".to_owned(),
        seeds => seeds
            .iter()
            .map(|seed| format!("`{SEED_KEY}{seed}`"))
            .collect::<Vec<_>>()
            .join(", "),
    };
    let output = cut(&failure.output);
    format!("\n### {job}\n\nSeed: {seeds}\n\n```\n{output}```\n")
}

#[cfg(test)]
#[path = "failures.test.rs"]
mod tests;
