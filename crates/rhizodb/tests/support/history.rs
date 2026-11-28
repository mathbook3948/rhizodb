//! A history of concurrent random transactions over list-append registers, and a checker for
//! isolation anomalies in it the way Elle checks a history (Kingsbury and Alvaro, "Elle:
//! Inferring Isolation Anomalies from Experimental Observations", VLDB 2020), shared by the
//! tests that run the transactions in one process and in several.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::thread;
use std::time::Instant;
use std::time::SystemTime;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::Parameters;
use rhizodb::Value;

use super::Rng;

pub const KEYS: i64 = 6;
pub const THREADS: u64 = 6;

/// A point in time, in nanoseconds, comparable within one clock.
pub type Moment = u128;

/// Nanoseconds since this process first asked, from a clock that never goes back.
pub fn monotonic() -> Moment {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_nanos()
}

/// Nanoseconds since the Unix epoch, from the clock every process of one machine shares.
/// That clock can be set back, which would make real-time order wrong, so a reading below an
/// earlier one of this process panics instead of entering a history.
pub fn wall() -> Moment {
    static LAST: Mutex<Moment> = Mutex::new(0);
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    assert!(
        now >= *last,
        "the wall clock went back by {} ns, so real-time order across processes is unknown",
        *last - now
    );
    *last = now;
    now
}

#[derive(Clone, Debug)]
pub enum Op {
    Read { key: i64, list: Vec<i64> },
    Append { key: i64, value: i64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Committed,
    Aborted,
}

#[derive(Clone, Debug)]
pub struct Txn {
    pub id: usize,
    pub thread: u64,
    pub style: &'static str,
    pub start: Moment,
    pub end: Moment,
    pub ops: Vec<Op>,
    pub outcome: Outcome,
}

impl Txn {
    pub fn appends(&self) -> impl Iterator<Item = (i64, i64)> + '_ {
        self.ops.iter().filter_map(|op| match op {
            Op::Append { key, value } => Some((*key, *value)),
            Op::Read { .. } => None,
        })
    }
}

pub fn key_parameters(key: i64) -> Parameters {
    Parameters::from([("k".to_owned(), Value::Integer(key))])
}

pub fn integers(value: &Value) -> Vec<i64> {
    match value {
        Value::List(items) => items
            .iter()
            .map(|item| match item {
                Value::Integer(value) => *value,
                other => panic!("a list item is {other:?}"),
            })
            .collect(),
        other => panic!("a list is {other:?}"),
    }
}

pub const READ_LIST: &str = "MATCH (n:K {k: $k}) RETURN n.l";
pub const READ_RECORDS: &str = "MATCH (v:V {k: $k}) RETURN v.v";
pub const APPEND_IN_QUERY: &str =
    "MATCH (n:K {k: $k}) SET n.l = n.l + [$v] INSERT (:V {k: $k, v: $v})";
pub const SET_LIST: &str = "MATCH (n:K {k: $k}) SET n.l = $l INSERT (:V {k: $k, v: $v})";
pub const AUTOCOMMIT_APPEND: &str =
    "MATCH (n:K {k: $k}) SET n.l = n.l + [$v] INSERT (:V {k: $k, v: $v}) RETURN n.l";

pub type Execute<'a> = dyn FnMut(&str, &Parameters) -> Result<Vec<Vec<Value>>, rhizodb::Error> + 'a;

/// Reads a key's list and checks that the `:V` nodes of the same snapshot hold the same values.
pub fn read_key(execute: &mut Execute<'_>, key: i64) -> Vec<i64> {
    let parameters = key_parameters(key);
    let rows = execute(READ_LIST, &parameters).unwrap();
    assert_eq!(rows.len(), 1, "key {key} has {} nodes", rows.len());
    let list = integers(&rows[0][0]);
    let records: BTreeSet<i64> = execute(READ_RECORDS, &parameters)
        .unwrap()
        .iter()
        .map(|row| match row[0] {
            Value::Integer(value) => value,
            ref other => panic!("a :V value is {other:?}"),
        })
        .collect();
    assert_eq!(
        list.iter().copied().collect::<BTreeSet<_>>(),
        records,
        "key {key}: one snapshot shows the list {list:?} but the :V nodes {records:?}"
    );
    list
}

pub struct Worker {
    pub db: Arc<Database>,
    pub clock: fn() -> Moment,
    pub thread: u64,
    pub rng: Rng,
    pub next_value: i64,
}

impl Worker {
    pub fn value(&mut self) -> i64 {
        self.next_value += 1;
        i64::try_from(self.thread).unwrap() * 1_000_000 + self.next_value
    }

    pub fn key(&mut self) -> i64 {
        i64::try_from(self.rng.below(KEYS as u64)).unwrap()
    }

    pub fn transaction(&mut self) -> (Moment, Moment, &'static str, Vec<Op>, Outcome) {
        match self.rng.below(10) {
            0..=2 => self.read_transaction(),
            3 => self.autocommit_append(),
            _ => self.write_transaction(),
        }
    }

    pub fn read_transaction(&mut self) -> (Moment, Moment, &'static str, Vec<Op>, Outcome) {
        let db = Arc::clone(&self.db);
        let start = (self.clock)();
        let tx = db.begin_read().unwrap();
        let mut ops = Vec::new();
        for _ in 0..=self.rng.below(4) {
            let key = self.key();
            let list = read_key(
                &mut |query, parameters| tx.execute(query, parameters).map(|r| r.rows().to_vec()),
                key,
            );
            ops.push(Op::Read { key, list });
            if self.rng.chance(1, 4) {
                thread::yield_now();
            }
        }
        drop(tx);
        (start, (self.clock)(), "read", ops, Outcome::Committed)
    }

    pub fn autocommit_append(&mut self) -> (Moment, Moment, &'static str, Vec<Op>, Outcome) {
        let key = self.key();
        let value = self.value();
        let mut parameters = key_parameters(key);
        parameters.insert("v".to_owned(), Value::Integer(value));
        let start = (self.clock)();
        let result = self.db.execute(AUTOCOMMIT_APPEND, &parameters).unwrap();
        let end = (self.clock)();
        let after = integers(&result.rows()[0][0]);
        assert_eq!(after.last(), Some(&value), "the append returned {after:?}");
        let before = after[..after.len() - 1].to_vec();
        (
            start,
            end,
            "autocommit",
            vec![Op::Read { key, list: before }, Op::Append { key, value }],
            Outcome::Committed,
        )
    }

    pub fn write_transaction(&mut self) -> (Moment, Moment, &'static str, Vec<Op>, Outcome) {
        let db = Arc::clone(&self.db);
        let start = (self.clock)();
        let mut tx = db.begin_write().unwrap();
        let mut ops = Vec::new();
        for _ in 0..=self.rng.below(4) {
            let key = self.key();
            match self.rng.below(3) {
                0 => {
                    let list = read_key(
                        &mut |query, parameters| {
                            tx.execute(query, parameters).map(|r| r.rows().to_vec())
                        },
                        key,
                    );
                    ops.push(Op::Read { key, list });
                }
                1 => {
                    let value = self.value();
                    let mut parameters = key_parameters(key);
                    parameters.insert("v".to_owned(), Value::Integer(value));
                    tx.execute(APPEND_IN_QUERY, &parameters).unwrap();
                    ops.push(Op::Append { key, value });
                }
                _ => {
                    let mut list = read_key(
                        &mut |query, parameters| {
                            tx.execute(query, parameters).map(|r| r.rows().to_vec())
                        },
                        key,
                    );
                    ops.push(Op::Read {
                        key,
                        list: list.clone(),
                    });
                    let value = self.value();
                    list.push(value);
                    let mut parameters = key_parameters(key);
                    parameters.insert("v".to_owned(), Value::Integer(value));
                    parameters.insert(
                        "l".to_owned(),
                        Value::List(list.into_iter().map(Value::Integer).collect()),
                    );
                    tx.execute(SET_LIST, &parameters).unwrap();
                    ops.push(Op::Append { key, value });
                }
            }
            if self.rng.chance(1, 4) {
                thread::yield_now();
            }
        }
        let outcome = match self.rng.below(10) {
            0 => {
                tx.rollback().unwrap();
                Outcome::Aborted
            }
            1 => {
                drop(tx);
                Outcome::Aborted
            }
            2 => {
                let error = tx.execute("RETURN 1 / 0", &Parameters::new()).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::DivisionByZero);
                assert_eq!(
                    tx.commit().unwrap_err().kind(),
                    ErrorKind::TransactionAborted
                );
                Outcome::Aborted
            }
            _ => {
                tx.commit().unwrap();
                Outcome::Committed
            }
        };
        (start, (self.clock)(), "write", ops, outcome)
    }
}

pub fn run_history(db: &Arc<Database>, seed: u64, per_thread: u64) -> Vec<Txn> {
    run_threads(db, seed, per_thread, THREADS, 0, monotonic)
}

/// Runs `threads` workers over `db`, numbered from `first`, each `per_thread` transactions, and
/// returns their history in the order the threads finish.
pub fn run_threads(
    db: &Arc<Database>,
    seed: u64,
    per_thread: u64,
    threads: u64,
    first: u64,
    clock: fn() -> Moment,
) -> Vec<Txn> {
    let barrier = Arc::new(Barrier::new(threads as usize));
    let handles: Vec<_> = (first..first + threads)
        .map(|thread| {
            let db = Arc::clone(db);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut worker = Worker {
                    db,
                    clock,
                    thread,
                    rng: Rng::new(seed ^ (thread + 1).wrapping_mul(0x2545_f491_4f6c_dd1d)),
                    next_value: 0,
                };
                barrier.wait();
                (0..per_thread)
                    .map(|_| {
                        let (start, end, style, ops, outcome) = worker.transaction();
                        (thread, start, end, style, ops, outcome)
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    handles
        .into_iter()
        .flat_map(|handle| handle.join().unwrap())
        .enumerate()
        .map(|(id, (thread, start, end, style, ops, outcome))| Txn {
            id,
            thread,
            style,
            start,
            end,
            ops,
            outcome,
        })
        .collect()
}

pub fn final_lists(db: &Database) -> BTreeMap<i64, Vec<i64>> {
    let read = db.begin_read().unwrap();
    (0..KEYS)
        .map(|key| {
            let list = read_key(
                &mut |query, parameters| read.execute(query, parameters).map(|r| r.rows().to_vec()),
                key,
            );
            (key, list)
        })
        .collect()
}

#[derive(Debug, Default)]
pub struct Graph {
    edges: Vec<BTreeMap<usize, &'static str>>,
}

impl Graph {
    pub fn add(&mut self, from: usize, to: usize, why: &'static str) {
        if from != to {
            self.edges[from].entry(to).or_insert(why);
        }
    }

    pub fn cycle(&self, members: &[usize]) -> Option<Vec<(usize, &'static str)>> {
        let included: BTreeSet<usize> = members.iter().copied().collect();
        let mut state = vec![0u8; self.edges.len()];
        let mut parent: Vec<Option<(usize, &'static str)>> = vec![None; self.edges.len()];
        for &root in members {
            if state[root] != 0 {
                continue;
            }
            let mut stack = vec![(root, self.edges[root].iter())];
            state[root] = 1;
            while let Some((node, iter)) = stack.last_mut() {
                let node = *node;
                match iter.next() {
                    Some((&next, &why)) if included.contains(&next) => match state[next] {
                        0 => {
                            state[next] = 1;
                            parent[next] = Some((node, why));
                            stack.push((next, self.edges[next].iter()));
                        }
                        1 => {
                            let mut cycle = vec![(node, why)];
                            let mut at = node;
                            while at != next {
                                let (previous, why) = parent[at].unwrap();
                                cycle.push((previous, why));
                                at = previous;
                            }
                            cycle.reverse();
                            return Some(cycle);
                        }
                        _ => {}
                    },
                    Some(_) => {}
                    None => {
                        state[node] = 2;
                        stack.pop();
                    }
                }
            }
        }
        None
    }
}

/// Checks the history and returns every anomaly it finds, described for a human.
pub fn anomalies(history: &[Txn], finals: &BTreeMap<i64, Vec<i64>>) -> Vec<String> {
    let mut found = Vec::new();
    let mut writer_of: HashMap<i64, usize> = HashMap::new();
    let mut key_of: HashMap<i64, i64> = HashMap::new();
    for txn in history {
        for (key, value) in txn.appends() {
            writer_of.insert(value, txn.id);
            key_of.insert(value, key);
        }
    }
    let committed = |value: &i64| history[writer_of[value]].outcome == Outcome::Committed;

    for (key, list) in finals {
        let distinct: BTreeSet<_> = list.iter().collect();
        if distinct.len() != list.len() {
            found.push(format!(
                "key {key}: the final list {list:?} repeats a value"
            ));
        }
        for value in list {
            match writer_of.get(value) {
                None => found.push(format!("key {key}: {value} was never written")),
                Some(_) if !committed(value) => found.push(format!(
                    "G1a: key {key} holds {value} of aborted transaction {}",
                    writer_of[value]
                )),
                Some(_) if key_of[value] != *key => {
                    found.push(format!("key {key} holds {value}, written to another key"))
                }
                Some(_) => {}
            }
        }
    }
    for txn in history
        .iter()
        .filter(|txn| txn.outcome == Outcome::Committed)
    {
        for (key, value) in txn.appends() {
            if !finals[&key].contains(&value) {
                found.push(format!(
                    "lost update: committed transaction {} appended {value} to key {key}, \
                     and the final list {:?} lacks it",
                    txn.id, finals[&key]
                ));
            }
        }
    }

    let position: HashMap<i64, usize> = finals
        .values()
        .flat_map(|list| {
            list.iter()
                .enumerate()
                .map(|(index, value)| (*value, index))
        })
        .collect();
    let mut graph = Graph {
        edges: vec![BTreeMap::new(); history.len()],
    };
    for list in finals.values() {
        for pair in list.windows(2) {
            graph.add(writer_of[&pair[0]], writer_of[&pair[1]], "ww");
        }
    }

    for txn in history {
        let mut own: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        for op in &txn.ops {
            match op {
                Op::Append { key, value } => own.entry(*key).or_default().push(*value),
                Op::Read { key, list } => {
                    let own_values = own.get(key).cloned().unwrap_or_default();
                    let split = list.len().saturating_sub(own_values.len());
                    if list[split..] != own_values[..] {
                        found.push(format!(
                            "transaction {} read {list:?} from key {key} without its own \
                             appends {own_values:?} at the end",
                            txn.id
                        ));
                        continue;
                    }
                    let external = &list[..split];
                    for value in external {
                        if !writer_of.contains_key(value) {
                            found.push(format!(
                                "transaction {} read {value}, which nobody wrote",
                                txn.id
                            ));
                        } else if !committed(value) {
                            found.push(format!(
                                "G1a: transaction {} read {value} of aborted transaction {}",
                                txn.id, writer_of[value]
                            ));
                        }
                    }
                    let final_list = &finals[key];
                    if final_list.get(..external.len()) != Some(external) {
                        found.push(format!(
                            "transaction {} read {external:?} from key {key}, which is not a \
                             prefix of its final list {final_list:?}",
                            txn.id
                        ));
                        continue;
                    }
                    if txn.outcome != Outcome::Committed {
                        continue;
                    }
                    if let Some(last) = external.last() {
                        let writer = writer_of[last];
                        let unseen = txn_appends_after(history, writer, *key, &position, *last);
                        if unseen {
                            found.push(format!(
                                "G1b: transaction {} read {last} of transaction {writer} \
                                 without that transaction's later appends to key {key}",
                                txn.id
                            ));
                        }
                        graph.add(writer, txn.id, "wr");
                    }
                    if let Some(next) = final_list.get(external.len()) {
                        graph.add(txn.id, writer_of[next], "rw");
                    }
                }
            }
        }
    }

    let mut members: Vec<usize> = history
        .iter()
        .filter(|txn| txn.outcome == Outcome::Committed)
        .map(|txn| txn.id)
        .collect();
    let mut by_end = members.clone();
    by_end.sort_by_key(|id| history[*id].end);
    let clock = |rank: usize| history.len() + rank;
    graph
        .edges
        .resize(history.len() + by_end.len(), BTreeMap::new());
    for (rank, &id) in by_end.iter().enumerate() {
        graph.add(id, clock(rank), "realtime");
        if rank + 1 < by_end.len() {
            graph.add(clock(rank), clock(rank + 1), "realtime");
        }
    }
    for &later in &members {
        let ended_before = by_end.partition_point(|id| history[*id].end < history[later].start);
        if ended_before > 0 {
            graph.add(clock(ended_before - 1), later, "realtime");
        }
    }
    members.extend((0..by_end.len()).map(clock));
    if let Some(cycle) = graph.cycle(&members) {
        let mut text = String::from("dependency cycle (not strictly serializable):");
        for (id, why) in cycle {
            let Some(txn) = history.get(id) else {
                continue;
            };
            let _ = write!(
                text,
                "\n  T{id} ({} on thread {}) {:?} -{why}->",
                txn.style, txn.thread, txn.ops
            );
        }
        found.push(text);
    }
    found
}

/// Whether the writer of `value` appended to `key` after `value` too, which a reader that saw
/// `value` as the last item must then also see.
pub fn txn_appends_after(
    history: &[Txn],
    writer: usize,
    key: i64,
    position: &HashMap<i64, usize>,
    value: i64,
) -> bool {
    history[writer]
        .appends()
        .any(|(other_key, other)| other_key == key && position.get(&other) > position.get(&value))
}
