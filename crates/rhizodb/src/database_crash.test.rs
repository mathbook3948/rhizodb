use std::collections::BTreeMap;
use std::sync::Arc;

use super::*;
use crate::engine::sim_fs::Crash;
use crate::engine::sim_fs::Failure;
use crate::engine::sim_fs::SimFs;
use crate::graph::IndexTarget;
use crate::graph::VectorMetric;
use crate::result::Value;
use crate::test_scale;

#[derive(Clone, Copy, Debug)]
enum Step {
    Query(&'static str, i64),
    Transaction(&'static [&'static str], i64),
    PropertyIndex,
    KeywordIndex,
    VectorIndex,
    DropKeywordIndex,
}

const WORKLOAD: &[Step] = &[
    Step::PropertyIndex,
    Step::Query(
        "UNWIND range($p * 10, $p * 10 + 9) AS i \
         INSERT (:Item {k: i, text: 'word ' + toString(i), vec: [toFloat(i), 1.0]})",
        0,
    ),
    Step::KeywordIndex,
    Step::VectorIndex,
    Step::Query(
        "UNWIND range($p * 10, $p * 10 + 9) AS i \
         INSERT (:Item:Fresh {k: i, text: 'fresh word ' + toString(i), vec: [1.0, toFloat(i)]})",
        1,
    ),
    Step::Query(
        "MATCH (a:Item), (b:Item) WHERE b.k = a.k + 1 AND a.k % 3 = $p \
         INSERT (a)-[:NEXT {w: a.k, note: reduce(s = '', c IN range(1, 20) | s + 'abcdefghij')}]->(b)",
        0,
    ),
    Step::Transaction(
        &[
            "MATCH (n:Item) WHERE n.k % 4 = $p SET n.text = 'graph ' + toString(n.k), n.tag = $p",
            "MATCH (n:Item {k: $p + 5}) DETACH DELETE n",
            "INSERT (:Item {k: 100 + $p, text: 'late graph', vec: [0.5, 0.5]})",
        ],
        1,
    ),
    Step::Query(
        "MATCH (n:Fresh) WHERE n.k % 2 = $p REMOVE n:Fresh SET n:Old",
        0,
    ),
    Step::Query(
        "UNWIND range(1, 40) AS i INSERT (:Bulk {k: $p * 1000 + i, text: 'bulk ' + toString(i), \
         blob: 'x' + toString(i * 7919) + 'yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy', \
         long: CASE WHEN i % 8 = 0 THEN reduce(s = '', c IN range(1, 150) | s + toString(c % 10) + 'long text') END})",
        2,
    ),
    Step::DropKeywordIndex,
    Step::Query(
        "MATCH (n:Item) WHERE n.k < 4 SET n.vec = [toFloat(n.k) + $p, 2.0]",
        3,
    ),
    Step::KeywordIndex,
    Step::Transaction(
        &[
            "MATCH (n:Bulk) WHERE n.k % 5 = $p DELETE n",
            "MATCH ()-[r:NEXT]->() WHERE r.w % 2 = $p DELETE r",
            "MATCH (n:Old) SET n.k = n.k + 1000",
        ],
        0,
    ),
    Step::Query(
        "UNWIND range($p, $p + 30) AS i INSERT (:Item {k: i, text: 'tail word', vec: [1.0, 1.0]})",
        200,
    ),
];

const PROBES: &[&str] = &[
    "MATCH (n) RETURN n ORDER BY id(n)",
    "MATCH (a)-[r]->(b) RETURN id(r), type(r), id(a), id(b), r.w ORDER BY id(r)",
    "MATCH (n:Item {k: 7}) RETURN id(n)",
    "MATCH (n:Item) WHERE n.k >= 3 AND n.k < 15 RETURN id(n), n.k ORDER BY id(n)",
    "CALL db.index.keyword.queryNodes('item_text', 'word graph', 1000) YIELD node, score \
     RETURN id(node), score ORDER BY id(node)",
    "CALL db.index.vector.queryNodes('item_vec', [1.0, 0.25], 1000) YIELD node, score \
     RETURN id(node), score ORDER BY id(node)",
];

fn parameters(p: i64) -> Parameters {
    Parameters::from([("p".to_owned(), Value::Integer(p))])
}

fn apply(db: &Database, step: Step) -> Result<(), Error> {
    match step {
        Step::Query(query, p) => db.execute(query, &parameters(p)).map(drop),
        Step::Transaction(queries, p) => {
            let mut tx = db.begin_write()?;
            for query in queries {
                tx.execute(query, &parameters(p))?;
            }
            tx.commit()
        }
        Step::PropertyIndex => db.create_property_index("item_k", IndexTarget::Label("Item"), "k"),
        Step::KeywordIndex => {
            db.create_keyword_index("item_text", IndexTarget::Label("Item"), &["text"])
        }
        Step::VectorIndex => db.create_vector_index(
            "item_vec",
            IndexTarget::Label("Item"),
            "vec",
            2,
            VectorMetric::Cosine,
        ),
        Step::DropKeywordIndex => db.drop_index("item_text").map(drop),
    }
}

fn dump(db: &Database) -> Vec<String> {
    PROBES
        .iter()
        .map(|probe| match db.execute(probe, &Parameters::new()) {
            Ok(result) => format!("{:?}", result.rows()),
            Err(error) => format!("{:?}", error.kind()),
        })
        .collect()
}

const FEW_PAGES: usize = 64 * crate::engine::layout::BLOCK;

const VALUES: usize = 256 << 20;

fn open(fs: &SimFs, cache_bytes: usize) -> Result<Database, Error> {
    use crate::engine::any_fs::AnyFs;
    use crate::engine::store::CheckpointMode;
    use crate::engine::store::Engine;
    use crate::engine::store::EngineOptions;
    let options = EngineOptions {
        segment_target: 8192,
        memtable_limit: 6_000,
        wal_limit: 20_000,
        checkpoint: CheckpointMode::Inline,
        cache_bytes,
        reclaim_slack: 64 << 10,
        stage_floor: 8,
        max_retained_bytes: EngineOptions::default().max_retained_bytes,
        pin_limit: EngineOptions::default().pin_limit,
        build: 0,
        admit_after_open: false,
        ..EngineOptions::default()
    };
    let engine = Engine::open(
        Arc::new(AnyFs::Sim(fs.clone())),
        "workload.rhizodb",
        options,
    )
    .map_err(crate::storage::StorageError::from)?;
    Ok(Database::from_parts(
        Graph::open(engine)?,
        Statements::default(),
    ))
}

fn consistent(db: &Database) -> Result<(), String> {
    let violations = db
        .graph
        .read()
        .and_then(|read| read.check_integrity())
        .map_err(|error| format!("the integrity check failed: {error}"))?;
    if violations.is_empty() {
        Ok(())
    } else {
        Err(format!("integrity violations: {violations:?}"))
    }
}

#[derive(Default)]
struct Expected {
    dumps: BTreeMap<Vec<usize>, Vec<String>>,
}

impl Expected {
    fn after(&mut self, applied: &[usize]) -> &[String] {
        self.dumps.entry(applied.to_vec()).or_insert_with(|| {
            let db = Database::in_memory().unwrap();
            for &step in applied {
                apply(&db, WORKLOAD[step]).unwrap();
            }
            dump(&db)
        })
    }
}

struct Run {
    acknowledged: Vec<usize>,
    failed: Vec<usize>,
}

fn run_workload(db: &Database, stop_at_first_failure: bool) -> Run {
    let mut run = Run {
        acknowledged: Vec::new(),
        failed: Vec::new(),
    };
    for (index, step) in WORKLOAD.iter().enumerate() {
        match apply(db, *step) {
            Ok(()) => run.acknowledged.push(index),
            Err(error) => {
                assert!(
                    matches!(error.kind(), ErrorKind::Storage | ErrorKind::CorruptData),
                    "step {index} failed with {:?}: {error}",
                    error.kind()
                );
                run.failed.push(index);
                if stop_at_first_failure {
                    break;
                }
            }
        }
    }
    run
}

fn candidates(run: &Run) -> Vec<Vec<usize>> {
    let mut candidates = Vec::new();
    for mask in 0..1_u32 << run.failed.len() {
        let mut steps = run.acknowledged.clone();
        for (bit, failed) in run.failed.iter().enumerate() {
            if mask & (1 << bit) != 0 {
                steps.push(*failed);
            }
        }
        steps.sort_unstable();
        candidates.push(steps);
    }
    candidates
}

fn check_recovered(
    recovered: &SimFs,
    cache_bytes: usize,
    run: &Run,
    expected: &mut Expected,
    case: &str,
) -> Result<(), String> {
    let db = open(recovered, cache_bytes)
        .map_err(|error| format!("{case}: reopening failed: {error}"))?;
    consistent(&db).map_err(|problem| format!("{case}: {problem}"))?;
    let found = dump(&db);
    let matched = candidates(run)
        .into_iter()
        .find(|steps| expected.after(steps) == found.as_slice());
    let Some(matched) = matched else {
        return Err(format!(
            "{case}: the recovered graph holds no state of acknowledged steps {:?} with failed steps {:?} applied or not",
            run.acknowledged, run.failed
        ));
    };
    db.execute(
        "INSERT (:After {n: 1})-[:THEN]->(:After {n: 2})",
        &Parameters::new(),
    )
    .map_err(|error| format!("{case}: the recovered database refused a write: {error}"))?;
    consistent(&db).map_err(|problem| format!("{case}: after a write, {problem}"))?;
    drop(db);
    let reopened =
        open(recovered, cache_bytes).map_err(|error| format!("{case}: second reopen: {error}"))?;
    let mut probes = expected.after(&matched).to_vec();
    let after = dump(&reopened);
    probes[0] = after[0].clone();
    probes[1] = after[1].clone();
    if after != probes {
        return Err(format!(
            "{case}: a write after recovery changed the indexed answers"
        ));
    }
    let count = reopened
        .execute("MATCH (n:After) RETURN count(*)", &Parameters::new())
        .map_err(|error| format!("{case}: {error}"))?;
    if count.rows() != [vec![Value::Integer(2)]] {
        return Err(format!("{case}: the write after recovery did not last"));
    }
    Ok(())
}

fn modes(seeds: u64, salt: u64) -> Vec<Crash> {
    let mut modes = vec![Crash::DropUnsynced, Crash::KeepUnsynced];
    modes.extend((0..seeds).map(|seed| Crash::Reorder {
        seed: salt.wrapping_mul(1_000).wrapping_add(seed),
    }));
    modes
}

fn operations(cache_bytes: usize) -> (u64, u64) {
    let fs = SimFs::new();
    let db = open(&fs, cache_bytes).unwrap();
    let opened = fs.operations();
    let run = run_workload(&db, true);
    assert_eq!(run.acknowledged.len(), WORKLOAD.len());
    (opened, fs.operations())
}

fn points(from: u64, total: u64, budget: u64, seed: u64) -> Vec<u64> {
    let span = total - from;
    let stride = (span / budget.max(1)).max(1);
    let mut points: Vec<u64> = (from + seed % stride..total)
        .step_by(stride as usize)
        .collect();
    let mut state = total ^ seed;
    for _ in 0..budget / 4 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        points.push(from + (state >> 33) % span);
    }
    points.sort_unstable();
    points.dedup();
    points
}

fn crash_during_workload(failure: Failure, cache_bytes: usize) {
    let (opened, total) = operations(cache_bytes);
    let budget = u64::from(test_scale::cases(40));
    let seeds = u64::from(test_scale::cases(1)).min(16);
    let seed = test_scale::seed();
    let mut expected = Expected::default();
    let mut problems = Vec::new();
    for at in points(opened, total, budget, seed) {
        let fs = SimFs::new();
        let run = match open(&fs, cache_bytes) {
            Ok(db) => {
                fs.fail_after(at - opened, failure);
                let run = run_workload(&db, failure == Failure::FromThenOn);
                if failure == Failure::Once
                    && let Err(problem) = consistent(&db)
                {
                    problems.push(format!("live after {failure:?} at {at}: {problem}"));
                }
                run
            }
            Err(error) => panic!("opening an empty file system failed: {error}"),
        };
        for mode in modes(seeds, at) {
            let case = format!("{failure:?} at operation {at} of {total}, {mode:?}");
            let recovered = fs.crash(mode);
            if let Err(problem) =
                check_recovered(&recovered, cache_bytes, &run, &mut expected, &case)
            {
                problems.push(problem);
            }
        }
    }
    assert!(
        problems.is_empty(),
        "replay with RHIZODB_TEST_SEED={seed}\n{}",
        problems.join("\n")
    );
}

#[test]
fn the_sampled_points_reach_every_operation_across_seeds() {
    let (from, total, budget) = (100, 1_000, 40);
    let mut reached = std::collections::BTreeSet::new();
    for seed in 0..budget {
        let points = points(from, total, budget, seed);
        assert!(points.iter().all(|at| (from..total).contains(at)));
        reached.extend(points);
    }
    assert_eq!(reached, (from..total).collect());
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_power_loss_at_any_point_of_a_workload_recovers_the_acknowledged_steps() {
    crash_during_workload(Failure::FromThenOn, FEW_PAGES);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_power_loss_at_any_point_of_a_workload_with_values_in_the_cache_recovers_the_acknowledged_steps()
 {
    crash_during_workload(Failure::FromThenOn, VALUES);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn one_failed_write_or_sync_in_a_workload_loses_only_its_own_step() {
    crash_during_workload(Failure::Once, FEW_PAGES);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn one_failed_write_or_sync_in_a_workload_with_values_in_the_cache_loses_only_its_own_step() {
    crash_during_workload(Failure::Once, VALUES);
}

fn opens_empty_and_writable(fs: &SimFs) -> Result<(), String> {
    let db = open(fs, FEW_PAGES).map_err(|error| format!("reopening failed: {error}"))?;
    consistent(&db)?;
    let count = |db: &Database| {
        db.execute("MATCH (n) RETURN count(*)", &Parameters::new())
            .map(|result| result.rows().to_vec())
            .map_err(|error| error.to_string())
    };
    if count(&db)? != [vec![Value::Integer(0)]] {
        return Err("a database that was never opened holds nodes".to_owned());
    }
    db.execute("INSERT (:First)", &Parameters::new())
        .map_err(|error| format!("the recovered database refused a write: {error}"))?;
    drop(db);
    let db = open(fs, FEW_PAGES).map_err(|error| format!("second reopen: {error}"))?;
    if count(&db)? != [vec![Value::Integer(1)]] {
        return Err("the first write did not last".to_owned());
    }
    Ok(())
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_power_loss_or_failure_while_a_new_file_is_created_leaves_no_file_or_a_whole_empty_one() {
    let (opened, _) = operations(FEW_PAGES);
    let seeds = u64::from(test_scale::cases(2)).min(16);
    let mut problems = Vec::new();
    for failure in [Failure::FromThenOn, Failure::Once] {
        for at in 0..opened {
            let fs = SimFs::new();
            fs.fail_after(at, failure);
            let first = open(&fs, FEW_PAGES).map(drop);
            if failure == Failure::FromThenOn {
                assert!(first.is_err(), "opening survived a failure at {at}");
            }
            for mode in modes(seeds, at) {
                if let Err(problem) = opens_empty_and_writable(&fs.crash(mode)) {
                    problems.push(format!(
                        "{failure:?} at operation {at} of {opened}, {mode:?}: {problem}"
                    ));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn a_full_disk_fails_writes_cleanly_keeps_reads_and_recovers_once_space_returns() {
    let fs = SimFs::new();
    let db = open(&fs, FEW_PAGES).unwrap();
    for step in &WORKLOAD[..4] {
        apply(&db, *step).unwrap();
    }
    let used = fs.used();
    fs.set_capacity(Some(used));
    let before = dump(&db);
    let mut refused = 0;
    for round in 0..200 {
        let parameters = Parameters::from([("r".to_owned(), Value::Integer(round))]);
        match db.execute(
            "UNWIND range(1, 50) AS i INSERT (:Fill {r: $r, i: i, text: 'word filler text'})",
            &parameters,
        ) {
            Ok(_) => {}
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::Storage, "{error}");
                refused += 1;
                if refused == 3 {
                    break;
                }
            }
        }
    }
    assert_eq!(refused, 3, "the device never filled up");
    let filled = db
        .execute("MATCH (n:Fill) RETURN count(*)", &Parameters::new())
        .unwrap()
        .rows()
        .to_vec();
    let on_full = dump(&db);
    assert_eq!(on_full[2..], before[2..]);
    assert_eq!(consistent(&db), Ok(()));
    fs.set_capacity(None);
    assert_eq!(
        apply(&db, WORKLOAD[4]).map_err(|error| error.kind()),
        Err(ErrorKind::Storage),
        "the engine refuses writes after an I/O error until the file is opened again"
    );
    assert_eq!(dump(&db)[2..], before[2..]);
    drop(db);
    fs.set_capacity(Some(used));
    match open(&fs, FEW_PAGES) {
        Ok(db) => {
            assert_eq!(dump(&db)[2..], before[2..]);
            assert_eq!(consistent(&db), Ok(()));
        }
        Err(error) => assert_eq!(error.kind(), ErrorKind::Storage, "{error}"),
    }
    fs.set_capacity(None);
    let db = open(&fs, FEW_PAGES).unwrap();
    assert_eq!(
        db.execute("MATCH (n:Fill) RETURN count(*)", &Parameters::new())
            .unwrap()
            .rows(),
        filled
    );
    apply(&db, WORKLOAD[4]).unwrap();
    assert_eq!(consistent(&db), Ok(()));
    let live = dump(&db);
    drop(db);
    for mode in modes(2, 7) {
        let recovered = fs.crash(mode);
        let db = open(&recovered, FEW_PAGES).unwrap();
        assert_eq!(consistent(&db), Ok(()), "{mode:?}");
        assert_eq!(dump(&db), live, "{mode:?}");
        assert_eq!(
            db.execute("MATCH (n:Fill) RETURN count(*)", &Parameters::new())
                .unwrap()
                .rows(),
            filled,
            "{mode:?}"
        );
    }
}

fn dump_of_three_import_batches() -> Vec<u8> {
    let db = Database::in_memory().unwrap();
    db.create_property_index("k", IndexTarget::Label("Item"), "k")
        .unwrap();
    db.create_keyword_index("text", IndexTarget::RelationshipType("NEXT"), &["text"])
        .unwrap();
    db.execute(
        "UNWIND range(0, 14999) AS i INSERT (:Item {k: i})",
        &Parameters::new(),
    )
    .unwrap();
    db.execute(
        "MATCH (a:Item), (b:Item) WHERE b.k = a.k + 1 AND a.k % 2 = 0 \
         INSERT (a)-[:NEXT {text: 'word ' + toString(a.k)}]->(b)",
        &Parameters::new(),
    )
    .unwrap();
    let mut dump = Vec::new();
    db.export(&mut dump).unwrap();
    dump
}

fn new_refused_or_whole(recovered: &SimFs, dump: &[u8], imported: bool) -> Result<(), String> {
    let db = match open(recovered, FEW_PAGES) {
        Err(error) if error.kind() == ErrorKind::ImportIncomplete && !imported => return Ok(()),
        Err(error) => return Err(format!("reopening failed: {error} ({:?})", error.kind())),
        Ok(db) => db,
    };
    consistent(&db)?;
    let exported = |db: &Database| {
        let mut out = Vec::new();
        db.export(&mut out)
            .map(|()| out)
            .map_err(|error| format!("the export failed: {error}"))
    };
    let mut whole = Vec::new();
    match db.export(&mut whole) {
        Err(error) if error.kind() == ErrorKind::ImportIncomplete && !imported => return Ok(()),
        Err(error) => return Err(format!("the export failed: {error}")),
        Ok(()) if whole == dump => return Ok(()),
        Ok(()) => {}
    }
    if imported {
        return Err("an import that returned is not whole after the crash".to_owned());
    }
    let empty = db
        .graph
        .read()
        .and_then(|read| Ok((read.next_ids()?, read.indexes()?.is_empty())))
        .map_err(|error| error.to_string())?;
    if empty != ((0, 0), true) {
        return Err(format!(
            "the file holds part of the dump without the unfinished import's mark: {empty:?}"
        ));
    }
    db.import(dump)
        .map_err(|error| format!("a second import failed: {error}"))?;
    if exported(&db)? != dump {
        return Err("the second import is not whole".to_owned());
    }
    Ok(())
}

fn crash_during_import(failure: Failure) {
    let dump = dump_of_three_import_batches();
    let fs = SimFs::new();
    let db = open(&fs, FEW_PAGES).unwrap();
    let opened = fs.operations();
    db.import(dump.as_slice()).unwrap();
    let total = fs.operations();
    drop(db);
    let budget = u64::from(test_scale::cases(24)).min(240);
    let seeds = u64::from(test_scale::cases(1)).min(4);
    let seed = test_scale::seed();
    let mut problems = Vec::new();
    let mut outcomes = [0usize; 2];
    for at in points(opened, total, budget, seed) {
        let fs = SimFs::new();
        let db = open(&fs, FEW_PAGES).unwrap();
        fs.fail_after(at - opened, failure);
        let imported = match db.import(dump.as_slice()) {
            Ok(()) => true,
            Err(error) => {
                if !matches!(error.kind(), ErrorKind::Storage | ErrorKind::CorruptData) {
                    problems.push(format!(
                        "{failure:?} at {at}: the import failed with {:?}: {error}",
                        error.kind()
                    ));
                }
                false
            }
        };
        outcomes[usize::from(imported)] += 1;
        drop(db);
        for mode in modes(seeds, at) {
            if let Err(problem) = new_refused_or_whole(&fs.crash(mode), &dump, imported) {
                problems.push(format!(
                    "{failure:?} at operation {at} of {total}, {mode:?}: {problem}"
                ));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "replay with RHIZODB_TEST_SEED={seed}\n{}",
        problems.join("\n")
    );
    assert!(outcomes[0] > 0, "no point cut the import: {outcomes:?}");
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_power_loss_at_any_point_of_an_import_leaves_a_new_file_a_refused_one_or_the_whole_dump() {
    crash_during_import(Failure::FromThenOn);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn one_failed_write_or_sync_in_an_import_leaves_a_new_file_a_refused_one_or_the_whole_dump() {
    crash_during_import(Failure::Once);
}

const MIB: usize = 1 << 20;

#[derive(Clone, Copy, Debug)]
enum BlobStep {
    Put(i64, usize, u8),
    Delete(i64),
}

fn blob_steps() -> Vec<BlobStep> {
    let sizes = [
        2 * MIB - 8192,
        2 * MIB - 1,
        2 * MIB,
        2 * MIB + 1,
        2 * MIB + 4096,
        3 * MIB,
        4 * MIB - 4096,
        4 * MIB - 1,
        4 * MIB,
        4 * MIB + 1,
        300 << 10,
        10 << 10,
    ];
    let mut steps = Vec::new();
    for (at, size) in sizes.iter().enumerate() {
        steps.push(BlobStep::Put(at as i64, *size, at as u8));
        if at % 3 == 2 {
            steps.push(BlobStep::Delete(at as i64 - 2));
        }
        if at % 4 == 3 {
            steps.push(BlobStep::Put(
                at as i64 - 1,
                sizes[(at + 5) % sizes.len()],
                100 + at as u8,
            ));
        }
    }
    steps.push(BlobStep::Put(0, 2 * MIB + 1, 200));
    steps.push(BlobStep::Delete(5));
    steps.push(BlobStep::Put(20, 2 * MIB - 1, 201));
    steps
}

fn blob_value(size: usize, tag: u8) -> String {
    let mut text = format!("{tag:03}");
    text.extend(std::iter::repeat_n(char::from(b'a' + tag % 26), size - 3));
    text
}

fn apply_blob(db: &Database, step: BlobStep) -> Result<(), Error> {
    match step {
        BlobStep::Put(i, size, tag) => db
            .execute(
                "MERGE (b:Blob {i: $i}) SET b.v = $v",
                &Parameters::from([
                    ("i".to_owned(), Value::Integer(i)),
                    ("v".to_owned(), Value::String(blob_value(size, tag))),
                ]),
            )
            .map(drop),
        BlobStep::Delete(i) => db
            .execute(
                "MATCH (b:Blob {i: $i}) DELETE b",
                &Parameters::from([("i".to_owned(), Value::Integer(i))]),
            )
            .map(drop),
    }
}

fn blob_model(steps: &[BlobStep]) -> BTreeMap<i64, (usize, u8)> {
    let mut model = BTreeMap::new();
    for step in steps {
        match *step {
            BlobStep::Put(i, size, tag) => {
                model.insert(i, (size, tag));
            }
            BlobStep::Delete(i) => {
                model.remove(&i);
            }
        }
    }
    model
}

fn blob_state(db: &Database) -> Result<BTreeMap<i64, (usize, u8)>, String> {
    let rows = db
        .execute(
            "MATCH (b:Blob) RETURN b.i, size(b.v), b.v",
            &Parameters::new(),
        )
        .map_err(|error| error.to_string())?;
    let mut state = BTreeMap::new();
    for row in rows.rows() {
        let (Value::Integer(i), Value::Integer(size), Value::String(text)) =
            (&row[0], &row[1], &row[2])
        else {
            return Err(format!("unexpected row {row:?}"));
        };
        let tag: u8 = text[..3]
            .parse()
            .map_err(|_| "a value lost its tag".to_owned())?;
        if *text != blob_value(text.len(), tag) {
            return Err(format!(
                "blob {i} of {size} bytes holds other bytes than it was given"
            ));
        }
        state.insert(*i, (usize::try_from(*size).unwrap(), tag));
    }
    Ok(state)
}

fn blob_crash_sweep(failure: Failure) {
    let steps = blob_steps();
    let fs = SimFs::new();
    let db = open(&fs, FEW_PAGES).unwrap();
    let opened = fs.operations();
    for step in &steps {
        apply_blob(&db, *step).unwrap();
    }
    db.compact().unwrap();
    let total = fs.operations();
    drop(db);
    let budget = u64::from(test_scale::cases(30));
    let seed = test_scale::seed();
    let mut problems = Vec::new();
    for at in points(opened, total, budget, seed) {
        let fs = SimFs::new();
        let db = open(&fs, FEW_PAGES).unwrap();
        fs.fail_after(at - opened, failure);
        let mut acknowledged = 0;
        let mut outcomes = Vec::new();
        for step in &steps {
            match apply_blob(&db, *step) {
                Ok(()) => {
                    acknowledged += 1;
                    outcomes.push(true);
                }
                Err(_) if failure == Failure::FromThenOn => break,
                Err(_) => outcomes.push(false),
            }
        }
        let failed: Vec<usize> = (0..outcomes.len()).filter(|at| !outcomes[*at]).collect();
        let candidates: Vec<BTreeMap<i64, (usize, u8)>> = if failure == Failure::FromThenOn {
            (acknowledged..=steps.len())
                .map(|done| blob_model(&steps[..done]))
                .collect()
        } else {
            (0..1u32 << failed.len().min(10))
                .map(|mask| {
                    let kept: Vec<BlobStep> = (0..outcomes.len())
                        .filter(|at| {
                            outcomes[*at]
                                || failed
                                    .iter()
                                    .position(|failed| failed == at)
                                    .is_some_and(|bit| mask & (1 << bit) != 0)
                        })
                        .map(|at| steps[at])
                        .collect();
                    blob_model(&kept)
                })
                .collect()
        };
        let compacted = db.compact().is_ok();
        drop(db);
        for mode in modes(u64::from(test_scale::cases(1)).min(4), at) {
            let recovered = fs.crash(mode);
            let case = format!("{failure:?} at {at} of {total}, {mode:?}");
            let db = match open(&recovered, FEW_PAGES) {
                Ok(db) => db,
                Err(error) => {
                    problems.push(format!("{case}: reopen failed: {error}"));
                    continue;
                }
            };
            if let Err(problem) = consistent(&db) {
                problems.push(format!("{case}: {problem}"));
                continue;
            }
            let state = match blob_state(&db) {
                Ok(state) => state,
                Err(problem) => {
                    problems.push(format!("{case}: {problem}"));
                    continue;
                }
            };
            if !candidates.contains(&state) {
                problems.push(format!(
                    "{case}: the recovered blobs {state:?} match no state of the {acknowledged} acknowledged steps, failed steps {failed:?} applied or not (compacted {compacted})"
                ));
            }
            if let Err(error) = db.check() {
                problems.push(format!("{case}: check: {error}"));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "replay with RHIZODB_TEST_SEED={seed}\n{}",
        problems.join("\n")
    );
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_power_loss_while_values_around_half_an_extent_are_placed_recovers_a_prefix() {
    blob_crash_sweep(Failure::FromThenOn);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_failed_write_while_values_around_half_an_extent_are_placed_recovers_a_prefix() {
    blob_crash_sweep(Failure::Once);
}
