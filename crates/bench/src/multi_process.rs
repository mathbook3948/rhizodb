//! The cost of multi-process access on one process: commit latency and point-read throughput
//! of RhizoDB opened as one process alone and opened with `OpenOptions::multi_process`, on the
//! same loaded file, alternating which goes first in each repetition.

use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use rhizodb::Database;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Value;
use serde_json::Value as Json;
use serde_json::json;

use crate::data::Dataset;
use crate::engine::Engine;
use crate::rhizo::FILE_NAME;
use crate::rhizo::RhizoEngine;

const COMMITS: usize = 400;
const READS: usize = 4000;
const LOOKUP: &str = "MATCH (p:Person {id: $id}) RETURN p.name";

/// The medians, over the repetitions, of each open's figures.
#[derive(Clone, Debug, PartialEq)]
pub struct MultiProcessReport {
    pub alone: Figures,
    pub multi_process: Figures,
    pub reps: usize,
}

/// One open's commit latency percentiles and point reads per second.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Figures {
    pub commit_p50: Duration,
    pub commit_p99: Duration,
    pub reads_per_second: f64,
}

fn failed(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

fn median(mut values: Vec<Duration>) -> Duration {
    values.sort();
    values.get(values.len() / 2).copied().unwrap_or_default()
}

fn median_f64(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

fn percentile(mut values: Vec<Duration>, share: f64) -> Duration {
    values.sort();
    let at = ((values.len() as f64 - 1.0) * share).round() as usize;
    values.get(at).copied().unwrap_or_default()
}

fn measure(db: &Database, probes: &[i64], base: i64) -> io::Result<(Vec<Duration>, f64)> {
    let mut latencies = Vec::with_capacity(COMMITS);
    for index in 0..COMMITS {
        let parameters = Parameters::from([("i".to_owned(), Value::Integer(base + index as i64))]);
        let started = Instant::now();
        db.execute("INSERT (:Tick {i: $i})", &parameters)
            .map_err(failed)?;
        latencies.push(started.elapsed());
    }
    let started = Instant::now();
    for index in 0..READS {
        let id = probes[index % probes.len()];
        let parameters = Parameters::from([("id".to_owned(), Value::Integer(id))]);
        let result = db.execute(LOOKUP, &parameters).map_err(failed)?;
        if result.rows().len() != 1 {
            return Err(failed(format!("person {id} was not found exactly once")));
        }
    }
    let rate = READS as f64 / started.elapsed().as_secs_f64().max(1e-9);
    Ok((latencies, rate))
}

#[derive(Default)]
struct Samples {
    p50: Vec<Duration>,
    p99: Vec<Duration>,
    rates: Vec<f64>,
}

impl Samples {
    fn push(&mut self, (latencies, rate): (Vec<Duration>, f64)) {
        self.p50.push(percentile(latencies.clone(), 0.5));
        self.p99.push(percentile(latencies, 0.99));
        self.rates.push(rate);
    }

    fn figures(self) -> Figures {
        Figures {
            commit_p50: median(self.p50),
            commit_p99: median(self.p99),
            reads_per_second: median_f64(self.rates),
        }
    }
}

/// Loads the dataset into a RhizoDB file under `dir`, then in each repetition opens it alone and
/// with multi-process access, one after the other, and measures commits and point reads on each.
pub fn run_multi_process(
    dir: &Path,
    data: &Dataset,
    reps: usize,
) -> io::Result<MultiProcessReport> {
    fs::create_dir_all(dir)?;
    {
        let instance = RhizoEngine.open(dir).map_err(failed)?;
        instance.create_schema().map_err(failed)?;
        instance.prepare_bulk_load(data, dir).map_err(failed)?;
        instance.bulk_load(data, dir).map_err(failed)?;
    }
    let path = dir.join(FILE_NAME);
    let probes: Vec<i64> = if data.probes.is_empty() {
        data.people.iter().map(|person| person.id).collect()
    } else {
        data.probes.clone()
    };
    let mut alone = Samples::default();
    let mut shared = Samples::default();
    for rep in 0..reps {
        let base = (rep * 2 * COMMITS) as i64 + 1_000_000_000;
        let mut run_alone = |base| -> io::Result<()> {
            let db = Database::open(&path).map_err(failed)?;
            alone.push(measure(&db, &probes, base)?);
            drop(db);
            Ok(())
        };
        let mut run_shared = |base| -> io::Result<()> {
            let db = OpenOptions::new()
                .multi_process(true)
                .open(&path)
                .map_err(failed)?;
            shared.push(measure(&db, &probes, base)?);
            drop(db);
            Ok(())
        };
        if rep % 2 == 0 {
            run_alone(base)?;
            run_shared(base + COMMITS as i64)?;
        } else {
            run_shared(base)?;
            run_alone(base + COMMITS as i64)?;
        }
    }
    Ok(MultiProcessReport {
        alone: alone.figures(),
        multi_process: shared.figures(),
        reps,
    })
}

/// The report as a table for the terminal.
pub fn multi_process_table(report: &MultiProcessReport) -> String {
    let row = |name: &str, figures: &Figures| {
        format!(
            "{name:<14} commit p50 {:>10.1?}  p99 {:>10.1?}  point reads {:>10.0}/s\n",
            figures.commit_p50, figures.commit_p99, figures.reads_per_second
        )
    };
    format!(
        "medians of {} repetitions\n{}{}",
        report.reps,
        row("alone", &report.alone),
        row("multi-process", &report.multi_process),
    )
}

/// The report as JSON, under `header`.
pub fn multi_process_json(report: &MultiProcessReport, header: Json) -> Json {
    let figures = |figures: &Figures| {
        json!({
            "commit_p50_us": figures.commit_p50.as_micros() as u64,
            "commit_p99_us": figures.commit_p99.as_micros() as u64,
            "reads_per_second": figures.reads_per_second,
        })
    };
    json!({
        "header": header,
        "alone": figures(&report.alone),
        "multi_process": figures(&report.multi_process),
    })
}

#[cfg(test)]
#[path = "multi_process.test.rs"]
mod tests;
