//! Snapshot isolation in one process, checked against a model of the whole graph. One writer
//! applies random transactions of items, labels, string properties that churn pages, and
//! relationships, mirrors each in a model, and records the model's digest under the version the
//! transaction commits. Some transactions fail a statement part way, and some are dropped, and
//! neither may ever be seen. Readers on six threads read a version and the whole graph in one
//! read transaction, compare its digest with the recorded one, cross-check scans in both
//! directions, aggregates, a label scan, property index lookups, and out-degrees against it,
//! and hold the snapshot a while, reading it again, which must give the same rows. Meanwhile
//! another thread compacts every 30 ms and checks the file now and then, and one more reads
//! snapshots in chunks of random size and order, installs them, and compares the installed
//! graph with the model at its version. Each database runs in memory and on a file with query
//! workers splitting reads, and on a file without them, for `cases(20)` seconds each, at most
//! 180. A model that drops one update in every 200 commits fails it within seconds. Seeded by
//! `RHIZODB_TEST_SEED`.

mod support;

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::IndexTarget;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::ReadTransaction;
use rhizodb::Value;
use rhizodb::WriteTransaction;
use support::*;

const ITEMS: &str = "MATCH (n:Item) RETURN n.k, n.v, n.s, 'Hot' IN labels(n) ORDER BY n.k";
const OUTGOING: &str = "MATCH (a:Item)-[r:L]->(b:Item) RETURN r.rid, a.k, b.k, r.w ORDER BY r.rid";
const INCOMING: &str = "MATCH (b:Item)<-[r:L]-(a:Item) RETURN r.rid, a.k, b.k, r.w ORDER BY r.rid";
const READERS: u64 = 6;

#[derive(Clone)]
struct Item {
    v: i64,
    s: String,
    hot: bool,
}

#[derive(Clone, Default)]
struct Model {
    items: BTreeMap<i64, Item>,
    relationships: BTreeMap<i64, (i64, i64, i64)>,
    next_rid: i64,
}

impl Model {
    fn digest(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        for (k, item) in &self.items {
            (k, item.v, &item.s, item.hot).hash(&mut hasher);
        }
        "relationships".hash(&mut hasher);
        for (rid, (a, b, w)) in &self.relationships {
            (rid, a, b, w).hash(&mut hasher);
        }
        hasher.finish()
    }
}

type Digests = Mutex<HashMap<i64, u64>>;

type Work = Box<dyn Fn(&Database, &mut Rng, &Digests) -> Result<(), String> + Send>;

struct Observed {
    version: i64,
    items: Vec<Vec<Value>>,
    relationships: Vec<Vec<Value>>,
}

impl Observed {
    fn digest(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        for row in &self.items {
            let Value::String(s) = &row[2] else {
                panic!("an item's s is {:?}", row[2]);
            };
            let hot = row[3] == Value::Boolean(true);
            (integer(&row[0]), integer(&row[1]), s, hot).hash(&mut hasher);
        }
        "relationships".hash(&mut hasher);
        for row in &self.relationships {
            let [rid, a, b, w] = [&row[0], &row[1], &row[2], &row[3]].map(integer);
            (rid, a, b, w).hash(&mut hasher);
        }
        hasher.finish()
    }
}

fn integer(value: &Value) -> i64 {
    match value {
        Value::Integer(integer) => *integer,
        other => panic!("expected an integer, got {other:?}"),
    }
}

fn parameters(entries: &[(&str, i64)]) -> Parameters {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), Value::Integer(*value)))
        .collect()
}

fn read_rows(read: &ReadTransaction<'_>, query: &str, parameters: &Parameters) -> Vec<Vec<Value>> {
    read.execute(query, parameters)
        .unwrap_or_else(|error| panic!("{query}: {error}"))
        .rows()
        .to_vec()
}

fn write_rows(tx: &mut WriteTransaction<'_>, query: &str) -> Vec<Vec<Value>> {
    tx.execute(query, &Parameters::new())
        .unwrap_or_else(|error| panic!("{query}: {error}"))
        .rows()
        .to_vec()
}

fn observe(read: &ReadTransaction<'_>) -> Observed {
    let none = Parameters::new();
    let version = read_rows(read, "MATCH (m:Meta) RETURN m.ver", &none)
        .first()
        .map_or(0, |row| integer(&row[0]));
    Observed {
        version,
        items: read_rows(read, ITEMS, &none),
        relationships: read_rows(read, OUTGOING, &none),
    }
}

fn cross_check(read: &ReadTransaction<'_>, seen: &Observed, rng: &mut Rng) -> Result<(), String> {
    let none = Parameters::new();
    let version = seen.version;
    if read_rows(read, INCOMING, &none) != seen.relationships {
        return Err(format!(
            "version {version}: the incoming scan differs from the outgoing one"
        ));
    }
    let totals = read_rows(read, "MATCH (n:Item) RETURN count(n), sum(n.v)", &none);
    let count = seen.items.len() as i64;
    let sum: i64 = seen.items.iter().map(|row| integer(&row[1])).sum();
    if integer(&totals[0][0]) != count || (count > 0 && integer(&totals[0][1]) != sum) {
        return Err(format!(
            "version {version}: count and sum {:?}, the scan {count} and {sum}",
            totals[0]
        ));
    }
    let hot = seen
        .items
        .iter()
        .filter(|row| row[3] == Value::Boolean(true))
        .count() as i64;
    let labelled = integer(&read_rows(read, "MATCH (n:Hot) RETURN count(n)", &none)[0][0]);
    if labelled != hot {
        return Err(format!(
            "version {version}: {labelled} :Hot by label, {hot} by the scan"
        ));
    }
    for _ in 0..3 {
        if seen.items.is_empty() {
            break;
        }
        let row = rng.pick(&seen.items);
        let (k, v) = (integer(&row[0]), integer(&row[1]));
        let by_k = read_rows(
            read,
            "MATCH (n:Item {k: $k}) RETURN n.v",
            &parameters(&[("k", k)]),
        );
        if by_k != [vec![Value::Integer(v)]] {
            return Err(format!(
                "version {version}: k = {k} finds {by_k:?}, the scan v = {v}"
            ));
        }
        let by_v: Vec<i64> = read_rows(
            read,
            "MATCH (n:Item {v: $v}) RETURN n.k ORDER BY n.k",
            &parameters(&[("v", v)]),
        )
        .iter()
        .map(|row| integer(&row[0]))
        .collect();
        let scanned: Vec<i64> = seen
            .items
            .iter()
            .filter(|row| integer(&row[1]) == v)
            .map(|row| integer(&row[0]))
            .collect();
        if by_v != scanned {
            return Err(format!(
                "version {version}: v = {v} finds {by_v:?}, the scan {scanned:?}"
            ));
        }
        let degree = seen
            .relationships
            .iter()
            .filter(|row| integer(&row[1]) == k)
            .count() as i64;
        let expanded = integer(
            &read_rows(
                read,
                "MATCH (:Item {k: $k})-[:L]->() RETURN count(*)",
                &parameters(&[("k", k)]),
            )[0][0],
        );
        if expanded != degree {
            return Err(format!(
                "version {version}: k = {k} has {expanded} out, the scan {degree}"
            ));
        }
    }
    Ok(())
}

fn change(tx: &mut WriteTransaction<'_>, next: &mut Model, rng: &mut Rng) {
    let keys: Vec<i64> = next.items.keys().copied().collect();
    let run = |tx: &mut WriteTransaction<'_>, query: &str, parameters: &Parameters| {
        tx.execute(query, parameters)
            .unwrap_or_else(|error| panic!("{query}: {error}"));
    };
    match rng.below(10) {
        0 | 1 => {
            let k = rng.below(3000) as i64;
            if next.items.contains_key(&k) {
                return;
            }
            let item = Item {
                v: rng.below(50) as i64,
                s: "x".repeat(rng.below(400) as usize),
                hot: rng.chance(1, 3),
            };
            let mut values = parameters(&[("k", k), ("v", item.v)]);
            values.insert("s".to_owned(), Value::String(item.s.clone()));
            let query = if item.hot {
                "INSERT (:Item:Hot {k: $k, v: $v, s: $s})"
            } else {
                "INSERT (:Item {k: $k, v: $v, s: $s})"
            };
            run(tx, query, &values);
            next.items.insert(k, item);
        }
        2 | 3 if !keys.is_empty() => {
            let (k, v) = (*rng.pick(&keys), rng.below(50) as i64);
            run(
                tx,
                "MATCH (n:Item {k: $k}) SET n.v = $v",
                &parameters(&[("k", k), ("v", v)]),
            );
            next.items.get_mut(&k).unwrap().v = v;
        }
        4 if !keys.is_empty() => {
            let k = *rng.pick(&keys);
            let s = format!(
                "{}{}",
                rng.below(1000),
                "y".repeat(rng.below(2000) as usize)
            );
            let mut values = parameters(&[("k", k)]);
            values.insert("s".to_owned(), Value::String(s.clone()));
            run(tx, "MATCH (n:Item {k: $k}) SET n.s = $s", &values);
            next.items.get_mut(&k).unwrap().s = s;
        }
        5 if !keys.is_empty() => {
            let k = *rng.pick(&keys);
            let item = next.items.get_mut(&k).unwrap();
            let query = if item.hot {
                "MATCH (n:Item {k: $k}) REMOVE n:Hot"
            } else {
                "MATCH (n:Item {k: $k}) SET n:Hot"
            };
            run(tx, query, &parameters(&[("k", k)]));
            item.hot = !item.hot;
        }
        6 | 7 if keys.len() >= 2 => {
            let (a, b, w) = (*rng.pick(&keys), *rng.pick(&keys), rng.below(100) as i64);
            let rid = next.next_rid;
            next.next_rid += 1;
            run(
                tx,
                "MATCH (a:Item {k: $a}), (b:Item {k: $b}) CREATE (a)-[:L {rid: $rid, w: $w}]->(b)",
                &parameters(&[("a", a), ("b", b), ("rid", rid), ("w", w)]),
            );
            next.relationships.insert(rid, (a, b, w));
        }
        8 if !next.relationships.is_empty() => {
            let rids: Vec<i64> = next.relationships.keys().copied().collect();
            let rid = *rng.pick(&rids);
            run(
                tx,
                "MATCH ()-[r:L {rid: $rid}]->() DELETE r",
                &parameters(&[("rid", rid)]),
            );
            next.relationships.remove(&rid);
        }
        9 if !keys.is_empty() => {
            let k = *rng.pick(&keys);
            run(
                tx,
                "MATCH (n:Item {k: $k}) DETACH DELETE n",
                &parameters(&[("k", k)]),
            );
            next.items.remove(&k);
            next.relationships.retain(|_, (a, b, _)| *a != k && *b != k);
        }
        _ => {}
    }
}

// One write transaction against the model, which it commits as `version` and returns whether it did; a transaction that a failed statement rolled back, or that is dropped, leaves the model as it was.
fn write(db: &Database, model: &mut Model, rng: &mut Rng, version: i64, digests: &Digests) -> bool {
    let mut next = model.clone();
    let mut tx = db.begin_write().unwrap();
    let changes = if rng.chance(1, 20) {
        400
    } else {
        1 + rng.below(12)
    };
    for _ in 0..changes {
        change(&mut tx, &mut next, rng);
    }
    if rng.chance(1, 8) {
        let own = Observed {
            version,
            items: write_rows(&mut tx, ITEMS),
            relationships: write_rows(&mut tx, OUTGOING),
        };
        assert!(
            own.digest() == next.digest(),
            "version {version}: the transaction reads {} items and {} relationships, not its own writes",
            own.items.len(),
            own.relationships.len()
        );
        assert!(
            write_rows(&mut tx, INCOMING) == own.relationships,
            "version {version}: the transaction's incoming scan differs from its outgoing one"
        );
    }
    match rng.below(15) {
        0 => {
            let failed = tx
                .execute(
                    "MATCH (n:Item) SET n.v = 999 WITH count(*) AS c RETURN 1 / (c - c) AS x",
                    &Parameters::new(),
                )
                .map(drop)
                .unwrap_err();
            assert_eq!(failed.kind(), ErrorKind::DivisionByZero, "{failed}");
            let later = tx
                .execute("MATCH (m:Meta) SET m.ver = 0", &Parameters::new())
                .map(drop)
                .unwrap_err();
            assert_eq!(later.kind(), ErrorKind::TransactionAborted, "{later}");
            assert!(tx.commit().is_err(), "a rolled back transaction committed");
            return false;
        }
        1 => return false,
        _ => {}
    }
    tx.execute(
        "MATCH (m:Meta) SET m.ver = $ver",
        &parameters(&[("ver", version)]),
    )
    .unwrap();
    digests.lock().unwrap().insert(version, next.digest());
    tx.commit().unwrap();
    *model = next;
    true
}

fn read_snapshots(db: &Database, rng: &mut Rng, digests: &Digests) -> Result<(), String> {
    let snapshot = db
        .snapshot()
        .map_err(|error| format!("snapshot: {error}"))?;
    let len = snapshot.len() as usize;
    let mut bytes = vec![0; len];
    let chunk = 1 + rng.below(256 * 1024) as usize;
    let mut chunks: Vec<usize> = (0..len.div_ceil(chunk)).collect();
    if rng.chance(1, 2) {
        chunks.reverse();
    }
    for (read, start) in chunks.into_iter().enumerate() {
        let end = ((start + 1) * chunk).min(len);
        let mut at = start * chunk;
        while at < end {
            match snapshot.read_at(at as u64, &mut bytes[at..end]) {
                Ok(0) => return Err(format!("a snapshot of {len} bytes reads nothing at {at}")),
                Ok(count) => at += count,
                Err(error) => return Err(format!("a snapshot read at {at}: {error}")),
            }
        }
        if read % 8 == 0 {
            thread::sleep(Duration::from_millis(rng.below(40)));
        }
    }
    drop(snapshot);
    let directory = tempfile::tempdir().unwrap();
    let installed =
        Database::install_snapshot(directory.path().join("installed.rhizodb"), &bytes[..])
            .map_err(|error| format!("an install of {len} bytes: {error}"))?;
    let read = installed.begin_read().unwrap();
    let seen = observe(&read);
    if digests.lock().unwrap().get(&seen.version) != Some(&seen.digest()) {
        return Err(format!(
            "an installed snapshot of version {} differs from the model",
            seen.version
        ));
    }
    cross_check(&read, &seen, rng).map_err(|error| format!("an installed snapshot: {error}"))
}

fn read_and_hold(db: &Database, rng: &mut Rng, digests: &Digests) -> Result<(), String> {
    let read = db.begin_read().unwrap();
    let first = observe(&read);
    if digests.lock().unwrap().get(&first.version) != Some(&first.digest()) {
        return Err(format!(
            "version {} with {} items and {} relationships differs from the model",
            first.version,
            first.items.len(),
            first.relationships.len()
        ));
    }
    cross_check(&read, &first, rng)?;
    let holds = if rng.chance(1, 8) {
        1 + rng.below(6)
    } else {
        rng.below(3)
    };
    for _ in 0..holds {
        thread::sleep(Duration::from_millis(rng.below(300)));
        let again = observe(&read);
        if again.version != first.version
            || again.items != first.items
            || again.relationships != first.relationships
        {
            return Err(format!(
                "a snapshot of version {} reads version {} later",
                first.version, again.version
            ));
        }
        cross_check(&read, &first, rng)?;
    }
    Ok(())
}

fn hunt(db: Database, seconds: u64) {
    let seed = seed();
    let db = Arc::new(db);
    db.execute("INSERT (:Meta {ver: 0})", &Parameters::new())
        .unwrap();
    db.create_property_index("item_k", IndexTarget::Label("Item"), "k")
        .unwrap();
    db.create_property_index("item_v", IndexTarget::Label("Item"), "v")
        .unwrap();
    let digests = Arc::new(Mutex::new(HashMap::from([(0, Model::default().digest())])));
    let stop = Arc::new(AtomicBool::new(false));
    let failures = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut threads = Vec::new();
    let mut spawn = |work: Work, stream: u64, pause: Duration| {
        let (db, digests, stop, failures) = (
            Arc::clone(&db),
            Arc::clone(&digests),
            Arc::clone(&stop),
            Arc::clone(&failures),
        );
        threads.push(thread::spawn(move || {
            let mut rng = Rng::new(seed ^ stream.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let (mut runs, mut total, mut longest) = (0u64, Duration::ZERO, Duration::ZERO);
            let mut stopped_at = None;
            while !stop.load(Ordering::Relaxed) {
                let began = Instant::now();
                if let Err(failure) = work(&db, &mut rng, &digests) {
                    failures.lock().unwrap().push(failure);
                    return;
                }
                let took = began.elapsed();
                runs += 1;
                total += took;
                longest = longest.max(took);
                if stop.load(Ordering::Relaxed) && stopped_at.is_none() {
                    stopped_at = Some(took);
                }
                thread::sleep(pause);
            }
            eprintln!("PROBE {} stream {stream}: {runs} runs, total {total:?}, longest {longest:?}, last {stopped_at:?}", std::thread::current().name().unwrap_or("?"));
        }));
    };
    for reader in 1..=READERS {
        spawn(Box::new(read_and_hold), reader, Duration::ZERO);
    }
    spawn(Box::new(read_snapshots), READERS + 1, Duration::ZERO);
    spawn(
        Box::new(|db, rng, _| {
            db.compact().map_err(|error| format!("compact: {error}"))?;
            if rng.chance(1, 20) {
                db.check().map_err(|error| format!("check: {error}"))?;
            }
            Ok(())
        }),
        READERS + 2,
        Duration::from_millis(30),
    );
    let mut model = Model::default();
    let mut rng = Rng::new(seed);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut version = 0;
    while Instant::now() < deadline && failures.lock().unwrap().is_empty() {
        if write(&db, &mut model, &mut rng, version + 1, &digests) {
            version += 1;
        }
    }
    let deadline_passed = Instant::now();
    eprintln!("PROBE writer: {version} commits, overran deadline by {:?}", deadline_passed.saturating_duration_since(deadline));
    stop.store(true, Ordering::Relaxed);
    for thread in threads {
        thread.join().unwrap();
    }
    eprintln!("PROBE joined {:?} after the writer stopped", deadline_passed.elapsed());
    let failures = failures.lock().unwrap();
    assert!(
        failures.is_empty(),
        "seed {seed}, {version} commits: {failures:#?}"
    );
}

fn seconds() -> u64 {
    cases(20).min(180)
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn snapshots_in_memory_with_query_workers_match_the_model() {
    hunt(parallel_options().in_memory().unwrap(), seconds());
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn snapshots_on_a_file_with_query_workers_match_the_model() {
    let directory = tempfile::tempdir().unwrap();
    hunt(
        parallel_options()
            .open(directory.path().join("graph.rhizodb"))
            .unwrap(),
        seconds(),
    );
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn snapshots_on_a_file_on_one_thread_match_the_model() {
    let directory = tempfile::tempdir().unwrap();
    hunt(
        OpenOptions::new()
            .open(directory.path().join("graph.rhizodb"))
            .unwrap(),
        seconds(),
    );
}
