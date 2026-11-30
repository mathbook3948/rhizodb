use std::sync::Arc;

use super::*;
use crate::engine::any_fs::AnyFs;
use crate::engine::block_file::BlockFile as _;
use crate::engine::block_file::BlockSize;
use crate::engine::block_file::FileSystem as _;
use crate::engine::error::EngineError;
use crate::engine::sim_fs::Crash;
use crate::engine::sim_fs::Failure;
use crate::engine::sim_fs::SimFs;
use crate::test_scale;

const NAME: &str = "graph.rhizodb";
const SECTOR: usize = 512;
const OPEN_BUDGET: u64 = 10_000;

type Opener = fn(&SimFs) -> Result<Database, Error>;

fn fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn answers(file: &str) -> Vec<(String, String)> {
    let text = String::from_utf8(fixture(file)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    lines
        .chunks(2)
        .map(|pair| {
            let answer = pair[1]
                .strip_prefix("  ")
                .expect("an answer line is indented");
            (pair[0].to_owned(), answer.to_owned())
        })
        .collect()
}

fn loaded(files: &[(&str, &str)]) -> SimFs {
    let fs = SimFs::new();
    let sector = BlockSize::new(SECTOR).unwrap();
    for (fixture_name, stored) in files {
        let bytes = fixture(fixture_name);
        let file = fs.create(stored, sector).unwrap();
        file.write(0, &bytes).unwrap();
        file.sync().unwrap();
    }
    fs.sync_names().unwrap();
    fs
}

fn image(fs: &SimFs) -> Vec<(String, Vec<u8>)> {
    let sector = BlockSize::new(SECTOR).unwrap();
    let mut names = fs.names().unwrap();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let file = fs.open(&name, sector).unwrap();
            let mut bytes = vec![0; file.block_count().unwrap() as usize * SECTOR];
            file.read(0, &mut bytes).unwrap();
            (name, bytes)
        })
        .collect()
}

fn options() -> EngineOptions {
    EngineOptions {
        build: crate::graph::build_identity(),
        ..EngineOptions::default()
    }
}

fn database(engine: Result<Backend, EngineError>, replica: bool) -> Result<Database, Error> {
    let engine = engine.map_err(StorageError::from)?;
    Ok(Database::from_parts(
        graph_on(engine, replica)?,
        Statements::default(),
    ))
}

fn fs_of(fs: &SimFs) -> Arc<AnyFs> {
    Arc::new(AnyFs::Sim(fs.clone()))
}

fn open(fs: &SimFs) -> Result<Database, Error> {
    database(Engine::open_deferred(fs_of(fs), NAME, options()), false)
}

fn open_replica(fs: &SimFs) -> Result<Database, Error> {
    database(Engine::open_deferred(fs_of(fs), NAME, options()), true)
}

fn open_read_only(fs: &SimFs) -> Result<Database, Error> {
    database(Engine::open_read_only(fs_of(fs), NAME, options()), false)
}

fn open_first_of_a_session(fs: &SimFs) -> Result<Database, Error> {
    let options = EngineOptions {
        admit_after_open: true,
        ..options()
    };
    database(Engine::open_shared(fs_of(fs), NAME, options), false)
}

// ast-grep-ignore
// An upgrading open of `fs` that must end within `OPEN_BUDGET` disk operations, many times what any fixture's whole upgrade takes, so an upgrade that never ends fails by name: past the budget every operation fails, which ends the open.
fn open_within_budget(fs: &SimFs) -> Result<Database, String> {
    let start = fs.operations();
    fs.fail_after(OPEN_BUDGET, Failure::FromThenOn);
    let opened = open(fs);
    let used = fs.operations() - start;
    fs.stop_failing();
    if used >= OPEN_BUDGET {
        return Err(format!(
            "the open did not finish within {OPEN_BUDGET} disk operations, so its upgrade never ends"
        ));
    }
    opened.map_err(|error| error.to_string())
}

fn answered(db: &Database, expected: &[(String, String)]) -> Result<(), String> {
    for (query, answer) in expected {
        let rows = db
            .execute(query, &crate::result::Parameters::new())
            .map_err(|error| format!("{query}: {error}"))?;
        let rows = format!("{:?}", rows.rows());
        if rows != *answer {
            return Err(format!("{query} answers {rows}, not {answer}"));
        }
    }
    let unused = db
        .graph
        .read()
        .and_then(|read| read.label_set_uses())
        .map_err(|error| format!("label sets: {error}"))?
        .into_iter()
        .filter(|(_, uses)| *uses == 0)
        .count();
    if unused > 0 {
        return Err(format!(
            "{unused} label sets that no row group names are left"
        ));
    }
    db.check().map_err(|error| format!("check: {error}"))
}

// ast-grep-ignore
// A read-only open of `fs` must leave it as it is, and open it or refuse its pending upgrade with ReadOnly.
fn read_only_leaves(fs: &SimFs) -> Result<(), String> {
    let before = image(fs);
    let outcome = open_read_only(fs).map(drop);
    if image(fs) != before {
        return Err(format!("a read-only open changed the file ({outcome:?})"));
    }
    match outcome {
        Err(error) if error.kind() != ErrorKind::ReadOnly => Err(format!(
            "a read-only open fails with {:?}: {error}",
            error.kind()
        )),
        _ => Ok(()),
    }
}

// ast-grep-ignore
// The operations of the upgrading open to fail at: every one at the nightly scale of 100 or when the sample would cover them all, and otherwise a sample the seed draws, with the first and the last.
fn points(operations: u64, seed: u64) -> Vec<u64> {
    let wanted = u64::from(test_scale::cases(4));
    if wanted >= operations || wanted >= 600 {
        return (0..operations).collect();
    }
    let mut state = seed;
    let mut points: Vec<u64> = (0..wanted.saturating_sub(2))
        .map(|_| {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut mixed = state;
            mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            (mixed ^ (mixed >> 31)) % operations
        })
        .chain([0, operations - 1])
        .collect();
    points.sort_unstable();
    points.dedup();
    points
}

fn upgrades_through_every_fault(files: &[(&str, &str)], answers_file: &str) {
    let seed = test_scale::seed();
    let base = loaded(files);
    let expected = answers(answers_file);
    let mut findings = Vec::new();
    for (mode, opener, kind) in [
        ("read-only", open_read_only as Opener, ErrorKind::ReadOnly),
        ("replica", open_replica, ErrorKind::NotReplica),
    ] {
        let fs = base.fork();
        let before = image(&fs);
        let outcome = opener(&fs).map(drop);
        if !matches!(&outcome, Err(error) if error.kind() == kind) {
            findings.push(format!("a {mode} open of the old file gives {outcome:?}"));
        }
        if image(&fs) != before {
            findings.push(format!("a {mode} open changed the old file"));
        }
    }
    for (mode, opener) in [
        ("writer", open as Opener),
        ("first of a session", open_first_of_a_session),
    ] {
        let fs = base.fork();
        let start = fs.operations();
        fs.fail_after(OPEN_BUDGET, Failure::FromThenOn);
        let outcome = opener(&fs).map_err(|error| error.to_string());
        if fs.operations() - start >= OPEN_BUDGET {
            panic!(
                "{answers_file}: an upgrade as the {mode} did not finish within {OPEN_BUDGET} disk operations"
            );
        }
        fs.stop_failing();
        if let Err(finding) = outcome.and_then(|db| answered(&db, &expected)) {
            findings.push(format!("an upgrade as the {mode}: {finding}"));
        }
    }
    let operations = {
        let fs = base.fork();
        let start = fs.operations();
        drop(open_within_budget(&fs).unwrap_or_else(|finding| panic!("{answers_file}: {finding}")));
        fs.operations() - start
    };
    for failure in [Failure::Once, Failure::FromThenOn] {
        for at in points(operations, seed) {
            if findings.len() >= 8 {
                break;
            }
            let fs = base.fork();
            fs.fail_after(at, failure);
            let outcome = open(&fs).map(drop);
            fs.heal();
            if let Err(error) = &outcome
                && !matches!(
                    error.kind(),
                    ErrorKind::Storage | ErrorKind::Io | ErrorKind::CorruptData
                )
            {
                findings.push(format!(
                    "{failure:?} at {at}: the open fails with {:?}: {error}",
                    error.kind()
                ));
            }
            for crash in [
                None,
                Some(Crash::KeepUnsynced),
                Some(Crash::DropUnsynced),
                Some(Crash::Scramble { seed: seed ^ at }),
            ] {
                let after = match crash {
                    None => fs.fork(),
                    Some(crash) => fs.crash(crash),
                };
                let what = format!("{failure:?} at {at} of {operations}, then {crash:?}");
                if let Err(finding) = read_only_leaves(&after.fork()) {
                    findings.push(format!("{what}: {finding}"));
                }
                let reopened = open_within_budget(&after);
                if let Err(finding) = reopened.and_then(|db| answered(&db, &expected)) {
                    findings.push(format!("{what}: the next writer: {finding}"));
                }
            }
        }
    }
    assert!(
        findings.is_empty(),
        "{answers_file}, seed {seed}: {findings:#?}"
    );
}

// ast-grep-ignore
// docs/architecture/storage.md: an upgrade cut off at any write resumes at the next open, and no build reads a half-upgraded graph.
#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn every_fault_of_the_upgrade_from_format_eleven_leaves_a_file_the_next_writer_upgrades() {
    upgrades_through_every_fault(&[("format-11.db", NAME)], "format-11.answers");
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn every_fault_of_the_upgrade_from_format_thirteen_leaves_a_file_the_next_writer_upgrades() {
    upgrades_through_every_fault(&[("format-13.db", NAME)], "format-13.answers");
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn every_fault_of_the_upgrade_from_format_fourteen_leaves_a_file_the_next_writer_upgrades() {
    upgrades_through_every_fault(&[("format-14.db", NAME)], "format-14.answers");
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn every_fault_of_the_upgrade_from_format_fifteen_leaves_a_file_the_next_writer_upgrades() {
    upgrades_through_every_fault(&[("format-15.db", NAME)], "format-15.answers");
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn every_fault_of_the_upgrade_from_release_zero_one_leaves_a_file_the_next_writer_upgrades() {
    upgrades_through_every_fault(
        &[("release-0-1-0-clean.rhizodb", NAME)],
        "release-0-1-0-clean.answers",
    );
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn every_fault_of_the_upgrade_of_a_crashed_release_zero_one_leaves_a_file_the_next_writer_upgrades()
{
    upgrades_through_every_fault(
        &[
            ("release-0-1-0-crashed.rhizodb", NAME),
            (
                "release-0-1-0-crashed.rhizodb-wal-0000000000000001",
                "graph.rhizodb-wal-0000000000000001",
            ),
        ],
        "release-0-1-0-crashed.answers",
    );
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn every_fault_of_the_upgrade_from_release_zero_two_one_leaves_a_file_the_next_writer_upgrades() {
    upgrades_through_every_fault(
        &[("release-0-2-1-clean.rhizodb", NAME)],
        "release-0-2-1-clean.answers",
    );
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn every_fault_of_the_upgrade_of_a_crashed_release_zero_two_one_leaves_a_file_the_next_writer_upgrades()
 {
    upgrades_through_every_fault(
        &[
            ("release-0-2-1-crashed.rhizodb", NAME),
            (
                "release-0-2-1-crashed.rhizodb-wal-0000000000000001",
                "graph.rhizodb-wal-0000000000000001",
            ),
        ],
        "release-0-2-1-crashed.answers",
    );
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn every_fault_of_the_upgrade_from_engine_one_one_leaves_a_file_the_next_writer_upgrades() {
    upgrades_through_every_fault(&[("engine-1-1.rhizodb", NAME)], "engine-1-1.answers");
}
