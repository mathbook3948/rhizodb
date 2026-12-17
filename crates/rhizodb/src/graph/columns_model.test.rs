use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use super::node_meta_tests::wait_for_readers_to_see;
use super::*;
use crate::engine::sim_fs::Crash;
use crate::engine::sim_fs::SimFs;
use crate::storage::Peek;
use crate::storage::test_engine;
use crate::storage::test_engine::TestStorage;
use crate::test_scale;
use crate::value::PropertyValue;
use crate::value::tests::same_bits;

/// The property keys of the model. Indexes cover `a` (property), `c` (keyword), and `d`
/// (vector) on nodes labelled [`INDEXED`].
pub(super) const KEYS: [&str; 4] = ["a", "b", "c", "d"];
pub(super) const INDEXED: &str = "N";
const GROUP: u64 = meta::SLOTS as u64;

pub(super) type Values = BTreeMap<&'static str, PropertyValue>;

/// The nodes of a graph as the tests see them: whether each carries [`INDEXED`], and its
/// properties.
#[derive(Clone, Debug, Default)]
pub(super) struct Model {
    pub(super) nodes: BTreeMap<u64, (bool, Values)>,
    pub(super) next: u64,
}

impl Model {
    fn pick(&self, index: usize) -> Option<u64> {
        let len = self.nodes.len();
        (len > 0).then(|| *self.nodes.keys().nth(index % len).unwrap_or(&0))
    }
}

/// A value of a small domain, so writes often repeat a value, change only its type, or set a
/// float to the other zero. Two values are large enough that a segment holding several of them
/// splits into parts.
pub(super) fn value_at(pick: u8) -> PropertyValue {
    match pick % 18 {
        0 => PropertyValue::Integer(0),
        1 => PropertyValue::Integer(-3),
        2 => PropertyValue::Integer(i64::MAX),
        3 => PropertyValue::Float(0.0),
        4 => PropertyValue::Float(-0.0),
        5 => PropertyValue::Float(f64::NAN),
        6 => PropertyValue::Float(1.5),
        7 => PropertyValue::Boolean(true),
        8 => PropertyValue::Boolean(false),
        9 => PropertyValue::String(String::new()),
        10 => PropertyValue::String("graph words".to_owned()),
        11 => PropertyValue::String("x".to_owned()),
        12 => PropertyValue::List(vec![PropertyValue::Float(0.5), PropertyValue::Float(1.0)]),
        13 => PropertyValue::List(vec![PropertyValue::Float(-0.0), PropertyValue::Float(2.0)]),
        14 => PropertyValue::List(vec![
            PropertyValue::Integer(1),
            PropertyValue::String("a".to_owned()),
        ]),
        15 => PropertyValue::Bytes(vec![0, 255]),
        16 => PropertyValue::String("w".repeat(700)),
        _ => PropertyValue::List(
            (0..40)
                .map(|at| PropertyValue::Float(f64::from(at)))
                .collect(),
        ),
    }
}

fn any_value_at(pick: u8) -> PropertyValue {
    match pick % 20 {
        18 => PropertyValue::String("z".repeat(1500)),
        19 => PropertyValue::List(
            (0..150)
                .map(|at| PropertyValue::Float(f64::from(at)))
                .collect(),
        ),
        _ => value_at(pick),
    }
}

fn any_values_of(seed: u64) -> Values {
    let mut values = values_of(seed);
    for (at, key) in KEYS.iter().enumerate() {
        let pick = (seed >> (8 * at)) as u8;
        if matches!(pick, 1 | 2) {
            values.insert(*key, any_value_at(pick + 17));
        }
    }
    values
}

pub(super) fn values_of(seed: u64) -> Values {
    let mut values = Values::new();
    for (at, key) in KEYS.iter().enumerate() {
        let pick = (seed >> (8 * at)) as u8;
        if !pick.is_multiple_of(5) {
            values.insert(*key, value_at(pick / 5));
        }
    }
    values
}

pub(super) fn open(fs: &SimFs) -> Graph<TestStorage> {
    let graph = Graph::open(test_engine::on_sim(fs).unwrap()).unwrap();
    let missing = graph
        .read()
        .unwrap()
        .index_definitions()
        .unwrap()
        .is_empty();
    if missing {
        let mut write = graph.write().unwrap();
        write
            .create_property_index("a", IndexTarget::Label(INDEXED), "a")
            .unwrap();
        write
            .create_keyword_index("c", IndexTarget::Label(INDEXED), &["c"])
            .unwrap();
        write
            .create_vector_index(
                "d",
                IndexTarget::Label(INDEXED),
                "d",
                2,
                VectorMetric::Cosine,
            )
            .unwrap();
        for key in KEYS {
            write.intern_token::<PropertyKey>(key).unwrap();
        }
        write.commit().unwrap();
    }
    graph
}

fn key(write: &mut GraphTx<impl WriteTransaction>, name: &str) -> Token<PropertyKey> {
    write.intern_token::<PropertyKey>(name).unwrap()
}

pub(super) fn create(
    write: &mut GraphTx<impl WriteTransaction>,
    model: &mut Model,
    indexed: bool,
    values: Values,
) {
    let mut record = NodeRecord::default();
    if indexed {
        record
            .labels
            .insert(write.intern_token::<Label>(INDEXED).unwrap());
    }
    for (name, value) in &values {
        record.properties.insert(key(write, name), value.clone());
    }
    let id = write.create_node(record.clone()).unwrap();
    assert_eq!(id.0, model.next, "IDs are handed out in order");
    model.next += 1;
    model.nodes.insert(id.0, (indexed, values));
}

pub(super) fn set(
    write: &mut GraphTx<impl WriteTransaction>,
    model: &mut Model,
    id: u64,
    name: &'static str,
    value: Option<PropertyValue>,
) {
    let token = key(write, name);
    let values = &mut model.nodes.get_mut(&id).unwrap().1;
    match value {
        Some(value) => {
            write
                .set_node_property(NodeId(id), token, value.clone())
                .unwrap();
            values.insert(name, value);
        }
        None => {
            write.remove_node_property(NodeId(id), token).unwrap();
            values.remove(name);
        }
    }
}

pub(super) fn delete(write: &mut GraphTx<impl WriteTransaction>, model: &mut Model, id: u64) {
    let record = write.delete_node(NodeId(id)).unwrap().unwrap();
    let (_, values) = model.nodes.remove(&id).unwrap();
    assert_eq!(record.properties.len(), values.len(), "deleted {id}");
}

fn relabel(write: &mut GraphTx<impl WriteTransaction>, model: &mut Model, id: u64) {
    let label = write.intern_token::<Label>(INDEXED).unwrap();
    let indexed = &mut model.nodes.get_mut(&id).unwrap().0;
    if *indexed {
        write.remove_label(NodeId(id), label).unwrap();
    } else {
        write.add_label(NodeId(id), label).unwrap();
    }
    *indexed = !*indexed;
}

fn agrees(found: Option<&PropertyValue>, expected: Option<&PropertyValue>) -> bool {
    match (found, expected) {
        (Some(found), Some(expected)) => same_bits(found, expected),
        (None, None) => true,
        _ => false,
    }
}

fn probes(model: &Model) -> BTreeSet<u64> {
    let mut probes: BTreeSet<u64> = (0..=model.next / GROUP + 1)
        .flat_map(|group| {
            let start = group * GROUP;
            [start.saturating_sub(1), start, start + 1]
        })
        .collect();
    for id in model.nodes.keys() {
        probes.extend([id.saturating_sub(1), id + 1]);
    }
    probes.extend([model.next, model.next + 1]);
    probes.retain(|id| !model.nodes.contains_key(id));
    probes
}

/// Reads the graph through every node read path and fails unless all agree with `model`, and
/// unless the integrity check, which checks every index entry against the properties, passes.
pub(super) fn check(
    read: &GraphTx<impl ReadTransaction>,
    model: &Model,
) -> Result<(), TestCaseError> {
    let ids: Vec<u64> = read
        .node_ids()
        .unwrap()
        .into_iter()
        .map(|id| id.0)
        .collect();
    prop_assert_eq!(&ids, &model.nodes.keys().copied().collect::<Vec<_>>());
    let tokens: Vec<(&str, Option<Token<PropertyKey>>)> = KEYS
        .iter()
        .map(|name| (*name, read.lookup_token::<PropertyKey>(name).unwrap()))
        .collect();
    let mut labels = LabelReader::default();
    let mut columns = ColumnReader::default();
    for (id, (_, values)) in &model.nodes {
        let node = NodeId(*id);
        let record = read.node(node).unwrap();
        prop_assert!(record.is_some(), "node {}", id);
        let record = record.unwrap_or_default();
        prop_assert_eq!(
            record.properties.len(),
            values.len(),
            "properties of {}",
            id
        );
        let all = read
            .node_properties(&mut labels, &mut columns, node)
            .unwrap()
            .unwrap_or_default();
        prop_assert_eq!(all.len(), values.len(), "listed properties of {}", id);
        for (name, token) in &tokens {
            let expected = values.get(name);
            let held = token.and_then(|token| record.properties.get(&token));
            prop_assert!(agrees(held, expected), "{}.{}: {:?}", id, name, held);
            let listed = token.and_then(|token| all.get(&token));
            prop_assert!(agrees(listed, expected), "listed {}.{}", id, name);
            let shared = read
                .node_property(&mut labels, &mut columns, node, *token, |cell| {
                    cell.to_value()
                })
                .unwrap();
            prop_assert!(shared.is_some(), "{} exists", id);
            prop_assert!(
                agrees(shared.flatten().as_ref(), expected),
                "cached {}.{}",
                id,
                name
            );
            let fresh = read
                .node_property(
                    &mut LabelReader::default(),
                    &mut ColumnReader::default(),
                    node,
                    *token,
                    |cell| cell.to_value(),
                )
                .unwrap();
            prop_assert!(
                agrees(fresh.flatten().as_ref(), expected),
                "probed {}.{}",
                id,
                name
            );
        }
    }
    let mut labels = LabelReader::with_budget(1);
    let mut columns = ColumnReader::with_budget(1);
    for (id, (_, values)) in model.nodes.iter().chain(model.nodes.iter().rev()) {
        let node = NodeId(*id);
        for (name, token) in &tokens {
            let starved = read
                .node_property(&mut labels, &mut columns, node, *token, |cell| {
                    cell.to_value()
                })
                .unwrap();
            prop_assert!(starved.is_some(), "{} exists", id);
            prop_assert!(
                agrees(starved.flatten().as_ref(), values.get(name)),
                "{}.{} through readers that hold one entry each",
                id,
                name
            );
        }
        let all = read
            .node_properties(&mut labels, &mut columns, node)
            .unwrap()
            .unwrap_or_default();
        prop_assert_eq!(all.len(), values.len(), "listed properties of {}", id);
    }
    for probe in probes(model) {
        let node = NodeId(probe);
        prop_assert!(read.node(node).unwrap().is_none(), "no node {}", probe);
        if probe < model.next {
            prop_assert_eq!(
                read.node_properties(&mut labels, &mut columns, node)
                    .unwrap(),
                None
            );
            continue;
        }
        for (_, token) in &tokens {
            let found = read
                .node_property(&mut labels, &mut columns, node, *token, |cell| {
                    cell.to_value()
                })
                .unwrap();
            prop_assert_eq!(found, None, "no node {}", probe);
        }
        prop_assert_eq!(
            read.node_properties(&mut labels, &mut columns, node)
                .unwrap(),
            None
        );
    }
    let violations = read.check_integrity().unwrap();
    prop_assert!(violations.is_empty(), "integrity: {:?}", violations);
    Ok(())
}

#[derive(Clone, Debug)]
enum Op {
    Create { indexed: bool, seed: u64 },
    CreateMany { count: u16, seed: u64 },
    Set(usize, usize, u8),
    Remove(usize, usize),
    SetEvery { stride: usize, key: usize, pick: u8 },
    RemoveEvery { stride: usize, key: usize },
    Relabel(usize),
    Delete(usize),
    DeleteEvery(usize),
    SkipTo { group: u64, before: u64 },
    Check,
    Commit,
    Rollback,
    Reopen,
    Crash(u64),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (any::<bool>(), any::<u64>()).prop_map(|(indexed, seed)| Op::Create { indexed, seed }),
        1 => (1u16..600, any::<u64>()).prop_map(|(count, seed)| Op::CreateMany { count, seed }),
        8 => (any::<usize>(), 0..KEYS.len(), any::<u8>()).prop_map(|(node, key, pick)| Op::Set(node, key, pick)),
        3 => (any::<usize>(), 0..KEYS.len()).prop_map(|(node, key)| Op::Remove(node, key)),
        1 => (1usize..5, 0..KEYS.len(), any::<u8>()).prop_map(|(stride, key, pick)| Op::SetEvery { stride, key, pick }),
        1 => (1usize..5, 0..KEYS.len()).prop_map(|(stride, key)| Op::RemoveEvery { stride, key }),
        2 => any::<usize>().prop_map(Op::Relabel),
        2 => any::<usize>().prop_map(Op::Delete),
        1 => (2usize..6).prop_map(Op::DeleteEvery),
        1 => (1u64..4, 0u64..3).prop_map(|(group, before)| Op::SkipTo { group, before }),
        1 => Just(Op::Check),
        5 => Just(Op::Commit),
        2 => Just(Op::Rollback),
        1 => Just(Op::Reopen),
        1 => any::<u64>().prop_map(Op::Crash),
    ]
}

fn apply(
    write: &mut GraphTx<impl WriteTransaction>,
    model: &mut Model,
    op: &Op,
) -> Result<(), TestCaseError> {
    match *op {
        Op::Create { indexed, seed } => create(write, model, indexed, any_values_of(seed)),
        Op::CreateMany { count, seed } => {
            for offset in 0..u64::from(count) {
                let mixed = seed.rotate_left((offset % 64) as u32) ^ offset;
                create(write, model, offset % 3 == 0, any_values_of(mixed));
            }
        }
        Op::Set(node, at, pick) => {
            if let Some(id) = model.pick(node) {
                set(write, model, id, KEYS[at], Some(any_value_at(pick)));
            }
        }
        Op::Remove(node, at) => {
            if let Some(id) = model.pick(node) {
                set(write, model, id, KEYS[at], None);
            }
        }
        Op::SetEvery { stride, key, pick } => {
            let chosen: Vec<u64> = model.nodes.keys().copied().step_by(stride).collect();
            for id in chosen {
                set(write, model, id, KEYS[key], Some(any_value_at(pick)));
            }
        }
        Op::RemoveEvery { stride, key } => {
            let chosen: Vec<u64> = model.nodes.keys().copied().step_by(stride).collect();
            for id in chosen {
                set(write, model, id, KEYS[key], None);
            }
        }
        Op::Relabel(node) => {
            if let Some(id) = model.pick(node) {
                relabel(write, model, id);
            }
        }
        Op::Delete(node) => {
            if let Some(id) = model.pick(node) {
                delete(write, model, id);
            }
        }
        Op::DeleteEvery(stride) => {
            let doomed: Vec<u64> = model.nodes.keys().copied().step_by(stride).collect();
            for id in doomed {
                delete(write, model, id);
            }
        }
        Op::SkipTo { group, before } => {
            let next = (group * GROUP).saturating_sub(before);
            write.skip_node_ids_to(next);
            model.next = model.next.max(next);
        }
        Op::Check => check(write, model)?,
        Op::Commit | Op::Rollback | Op::Reopen | Op::Crash(_) => {}
    }
    Ok(())
}

fn run(ops: &[Op]) -> Result<(), TestCaseError> {
    let mut fs = SimFs::new();
    let mut graph = open(&fs);
    let mut committed = Model::default();
    let mut rest = ops.iter();
    loop {
        let mut pending = committed.clone();
        let mut write = graph.write().unwrap();
        let mut end = None;
        for op in rest.by_ref() {
            match op {
                Op::Commit | Op::Rollback | Op::Reopen | Op::Crash(_) => {
                    end = Some(op.clone());
                    break;
                }
                op => apply(&mut write, &mut pending, op)?,
            }
        }
        let done = end.is_none();
        match end.unwrap_or(Op::Commit) {
            Op::Commit => {
                write.commit().unwrap();
                committed = pending;
            }
            Op::Rollback => write.rollback().unwrap(),
            Op::Reopen => {
                drop(write);
                drop(graph);
                graph = open(&fs);
            }
            Op::Crash(seed) => {
                drop(write);
                drop(graph);
                fs = fs.crash(Crash::Reorder { seed });
                graph = open(&fs);
            }
            _ => unreachable!(),
        }
        check(&graph.read().unwrap(), &committed)?;
        if done {
            return Ok(());
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(test_scale::cases(32)))]

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn property_columns_match_a_model_through_commits_rollbacks_reopens_and_crashes(
        ops in prop::collection::vec(op(), 1..60),
    ) {
        run(&ops)?;
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Stored {
    segments: BTreeMap<(u64, u32), usize>,
    deltas: BTreeMap<u64, usize>,
}

fn stored(read: &GraphTx<impl ReadTransaction>) -> Stored {
    let mut stored = Stored::default();
    for (key, _) in read
        .transaction
        .scan_prefix(Table::NodeColumns, &[])
        .unwrap()
    {
        match columns::parse_key(&key).unwrap() {
            columns::ColumnKey::Segment { group, token, .. } => {
                *stored.segments.entry((group, token.id())).or_default() += 1;
            }
            columns::ColumnKey::Delta { group, .. } => {
                *stored.deltas.entry(group).or_default() += 1;
            }
            columns::ColumnKey::Chunk { .. } | columns::ColumnKey::Erase { .. } => {}
        }
    }
    stored
}

fn segment_values(
    read: &GraphTx<impl ReadTransaction>,
    group: u64,
    token: Token<PropertyKey>,
) -> usize {
    let mut held = 0;
    let mut chunks = columns::Chunks::default();
    for (key, value) in read
        .transaction
        .scan_prefix(Table::NodeColumns, &columns::column_prefix(group, token))
        .unwrap()
    {
        if let Some(whole) = chunks.take(&key, &value).unwrap() {
            held += columns::SegmentRef::parse(whole.key(), whole.bytes())
                .unwrap()
                .cells()
                .count();
        }
    }
    chunks.finish().unwrap();
    held
}

fn graph_of(count: u64, values: impl Fn(u64) -> Values) -> (SimFs, Graph<TestStorage>, Model) {
    let fs = SimFs::new();
    let graph = open(&fs);
    let mut model = Model::default();
    let mut write = graph.write().unwrap();
    for id in 0..count {
        create(&mut write, &mut model, id % 2 == 0, values(id));
    }
    write.commit().unwrap();
    (fs, graph, model)
}

fn only_b(value: PropertyValue) -> impl Fn(u64) -> Values {
    move |_| Values::from([("b", value.clone())])
}

#[test]
fn a_commit_that_creates_more_nodes_than_a_group_keeps_deltas_for_writes_segments() {
    for (count, deltas) in [
        (1, 1),
        (columns::MAX_DELTAS, columns::MAX_DELTAS),
        (columns::MAX_DELTAS + 1, 0),
    ] {
        let (_fs, graph, model) = graph_of(count as u64, only_b(PropertyValue::Integer(1)));
        let read = graph.read().unwrap();
        let b = read.lookup_token::<PropertyKey>("b").unwrap().unwrap();
        let layout = stored(&read);
        assert_eq!(
            layout.deltas.get(&0).copied().unwrap_or(0),
            deltas,
            "{count} nodes"
        );
        let segments = if deltas == 0 {
            count.div_ceil(columns::SEGMENT_SLOTS)
        } else {
            0
        };
        assert_eq!(
            layout.segments.get(&(0, b.id())).copied().unwrap_or(0),
            segments
        );
        assert_eq!(read.check_integrity().unwrap(), vec![]);
        check(&read, &model).unwrap();
    }
}

#[test]
fn one_node_commits_keep_deltas_up_to_the_limit_then_fold_them_into_the_segments() {
    let (fs, graph, mut model) = graph_of(300, only_b(PropertyValue::Integer(1)));
    let b = graph
        .read()
        .unwrap()
        .lookup_token::<PropertyKey>("b")
        .unwrap()
        .unwrap();
    let column = (0, b.id());
    let segments = 300usize.div_ceil(columns::SEGMENT_SLOTS);
    assert_eq!(stored(&graph.read().unwrap()).segments[&column], segments);
    for round in 0..3 * columns::MAX_DELTAS {
        let mut write = graph.write().unwrap();
        set(
            &mut write,
            &mut model,
            round as u64,
            "b",
            Some(PropertyValue::Integer(2)),
        );
        write.commit().unwrap();
        let read = graph.read().unwrap();
        let expected = (round + 1) % (columns::MAX_DELTAS + 1);
        assert_eq!(read.check_integrity().unwrap(), vec![]);
        let layout = stored(&read);
        assert_eq!(layout.segments[&column], segments, "after commit {round}");
        assert_eq!(
            layout.deltas.get(&0).copied().unwrap_or(0),
            expected,
            "after commit {round}"
        );
    }
    check(&graph.read().unwrap(), &model).unwrap();
    let held = stored(&graph.read().unwrap()).deltas[&0];
    let mut write = graph.write().unwrap();
    let id = 3 * columns::MAX_DELTAS as u64 - 1;
    set(
        &mut write,
        &mut model,
        id,
        "b",
        Some(PropertyValue::Integer(1)),
    );
    write.commit().unwrap();
    assert_eq!(
        stored(&graph.read().unwrap()).deltas[&0],
        held - 1,
        "a value set back to the segment's drops its delta"
    );
    let mut write = graph.write().unwrap();
    set(
        &mut write,
        &mut model,
        299,
        "b",
        Some(PropertyValue::Integer(1)),
    );
    write.commit().unwrap();
    assert_eq!(
        stored(&graph.read().unwrap()).deltas[&0],
        held - 1,
        "a value set to the one it holds writes nothing"
    );
    drop(graph);
    check(&open(&fs).read().unwrap(), &model).unwrap();
}

#[test]
fn a_node_keeps_one_delta_for_every_property_it_changed() {
    let (fs, graph, mut model) = graph_of(100, |id| {
        Values::from([
            ("a", PropertyValue::Integer(id as i64)),
            ("b", PropertyValue::Boolean(true)),
        ])
    });
    let before = stored(&graph.read().unwrap());
    assert_eq!(before.deltas.get(&0), None);
    let mut write = graph.write().unwrap();
    set(&mut write, &mut model, 7, "a", None);
    set(
        &mut write,
        &mut model,
        7,
        "b",
        Some(PropertyValue::Integer(0)),
    );
    set(
        &mut write,
        &mut model,
        7,
        "c",
        Some(PropertyValue::String("new".to_owned())),
    );
    write.commit().unwrap();
    let after = stored(&graph.read().unwrap());
    assert_eq!(after.deltas[&0], 1);
    assert_eq!(
        after.segments, before.segments,
        "a delta leaves the segments as they are"
    );
    let mut write = graph.write().unwrap();
    set(
        &mut write,
        &mut model,
        7,
        "b",
        Some(PropertyValue::Boolean(true)),
    );
    write.commit().unwrap();
    assert_eq!(
        stored(&graph.read().unwrap()).deltas[&0],
        1,
        "the delta keeps a and c"
    );
    let mut write = graph.write().unwrap();
    set(
        &mut write,
        &mut model,
        7,
        "a",
        Some(PropertyValue::Integer(7)),
    );
    set(&mut write, &mut model, 7, "c", None);
    write.commit().unwrap();
    assert_eq!(stored(&graph.read().unwrap()).deltas.get(&0), None);
    assert_eq!(graph.read().unwrap().check_integrity().unwrap(), vec![]);
    drop(graph);
    check(&open(&fs).read().unwrap(), &model).unwrap();
}

#[test]
fn a_value_that_changes_only_its_type_or_the_sign_of_a_zero_is_stored_again() {
    let (fs, graph, mut model) = graph_of(10, only_b(PropertyValue::Float(0.0)));
    let changes = [
        PropertyValue::Float(-0.0),
        PropertyValue::Integer(0),
        PropertyValue::Boolean(false),
        PropertyValue::String(String::new()),
        PropertyValue::List(vec![]),
        PropertyValue::Float(0.0),
    ];
    for (round, value) in changes.into_iter().enumerate() {
        let mut write = graph.write().unwrap();
        set(&mut write, &mut model, round as u64, "b", Some(value));
        check(&write, &model).unwrap();
        write.commit().unwrap();
        check(&graph.read().unwrap(), &model).unwrap();
    }
    drop(graph);
    check(&open(&fs).read().unwrap(), &model).unwrap();
}

#[test]
fn removing_every_value_of_a_column_deletes_its_segments() {
    let (fs, graph, mut model) = graph_of(200, |id| {
        Values::from([
            ("a", PropertyValue::Integer(id as i64)),
            ("b", PropertyValue::Boolean(true)),
        ])
    });
    let a = graph
        .read()
        .unwrap()
        .lookup_token::<PropertyKey>("a")
        .unwrap()
        .unwrap();
    let segments = 200usize.div_ceil(columns::SEGMENT_SLOTS);
    let mut write = graph.write().unwrap();
    for id in 0..5 {
        set(&mut write, &mut model, id, "a", None);
    }
    write.commit().unwrap();
    let layout = stored(&graph.read().unwrap());
    assert_eq!(layout.segments[&(0, a.id())], segments);
    assert_eq!(layout.deltas[&0], 5);
    let mut write = graph.write().unwrap();
    for id in 5..200 {
        set(&mut write, &mut model, id, "a", None);
    }
    check(&write, &model).unwrap();
    write.commit().unwrap();
    let layout = stored(&graph.read().unwrap());
    assert!(!layout.segments.contains_key(&(0, a.id())), "{layout:?}");
    assert_eq!(layout.deltas.get(&0), None);
    check(&graph.read().unwrap(), &model).unwrap();
    let mut write = graph.write().unwrap();
    set(
        &mut write,
        &mut model,
        7,
        "a",
        Some(PropertyValue::Integer(7)),
    );
    write.commit().unwrap();
    let layout = stored(&graph.read().unwrap());
    assert!(!layout.segments.contains_key(&(0, a.id())));
    assert_eq!(
        layout.deltas[&0], 1,
        "a value no segment holds lives in a delta"
    );
    drop(graph);
    check(&open(&fs).read().unwrap(), &model).unwrap();
}

fn long_text(id: u64, length: usize) -> PropertyValue {
    PropertyValue::String(format!("{id:0>length$}"))
}

#[test]
fn a_column_of_large_values_splits_its_segments_and_joins_them_again_as_they_shrink() {
    let (fs, graph, mut model) = graph_of(200, |id| Values::from([("b", long_text(id, 300))]));
    let b = graph
        .read()
        .unwrap()
        .lookup_token::<PropertyKey>("b")
        .unwrap()
        .unwrap();
    let segments = 200usize.div_ceil(columns::SEGMENT_SLOTS);
    let layout = stored(&graph.read().unwrap());
    assert!(layout.segments[&(0, b.id())] > segments, "{layout:?}");
    assert_eq!(segment_values(&graph.read().unwrap(), 0, b), 200);
    check(&graph.read().unwrap(), &model).unwrap();
    let mut write = graph.write().unwrap();
    for id in 0..200 {
        set(
            &mut write,
            &mut model,
            id,
            "b",
            Some(PropertyValue::Integer(id as i64)),
        );
    }
    check(&write, &model).unwrap();
    write.commit().unwrap();
    assert_eq!(
        stored(&graph.read().unwrap()).segments[&(0, b.id())],
        segments
    );
    check(&graph.read().unwrap(), &model).unwrap();
    let mut write = graph.write().unwrap();
    for id in [3, 70, 199] {
        set(&mut write, &mut model, id, "b", Some(long_text(id, 2000)));
    }
    write.commit().unwrap();
    let layout = stored(&graph.read().unwrap());
    assert_eq!(
        layout.deltas.get(&0),
        None,
        "a value too large for a part goes straight to its segment"
    );
    assert!(layout.segments[&(0, b.id())] > segments, "{layout:?}");
    check(&graph.read().unwrap(), &model).unwrap();
    let mut write = graph.write().unwrap();
    for id in 100..180 {
        set(&mut write, &mut model, id, "b", Some(long_text(id, 600)));
    }
    write.commit().unwrap();
    let layout = stored(&graph.read().unwrap());
    assert_eq!(
        layout.deltas.get(&0),
        None,
        "the deltas fold into the segments"
    );
    assert!(layout.segments[&(0, b.id())] > segments + 80, "{layout:?}");
    check(&graph.read().unwrap(), &model).unwrap();
    let mut write = graph.write().unwrap();
    for id in 64..200 {
        set(&mut write, &mut model, id, "b", None);
    }
    write.commit().unwrap();
    let layout = stored(&graph.read().unwrap());
    assert_eq!(layout.deltas.get(&0), None);
    assert_eq!(
        layout.segments[&(0, b.id())],
        columns::SEGMENT_SLOTS,
        "one value too large for a part leaves each value a part of its own"
    );
    check(&graph.read().unwrap(), &model).unwrap();
    let mut write = graph.write().unwrap();
    set(
        &mut write,
        &mut model,
        3,
        "b",
        Some(PropertyValue::Integer(3)),
    );
    for id in 0..64 {
        set(
            &mut write,
            &mut model,
            id,
            "b",
            Some(PropertyValue::Integer(-1)),
        );
    }
    write.commit().unwrap();
    assert_eq!(
        stored(&graph.read().unwrap()).deltas[&0],
        columns::MAX_DELTAS - 1,
        "the value that replaces one too large for a part goes straight to its segment"
    );
    check(&graph.read().unwrap(), &model).unwrap();
    let mut write = graph.write().unwrap();
    for id in [64, 65] {
        set(
            &mut write,
            &mut model,
            id,
            "b",
            Some(PropertyValue::Integer(5)),
        );
    }
    write.commit().unwrap();
    let layout = stored(&graph.read().unwrap());
    assert_eq!(layout.deltas.get(&0), None);
    assert_eq!(layout.segments[&(0, b.id())], 2, "the parts join again");
    drop(graph);
    check(&open(&fs).read().unwrap(), &model).unwrap();
}

#[test]
fn nodes_on_both_sides_of_each_group_edge_keep_their_values_in_their_own_group() {
    let fs = SimFs::new();
    let graph = open(&fs);
    let mut model = Model::default();
    let mut write = graph.write().unwrap();
    for id in 0..=2 * GROUP + 1 {
        let value = PropertyValue::Integer(id as i64);
        create(&mut write, &mut model, false, Values::from([("a", value)]));
    }
    check(&write, &model).unwrap();
    write.commit().unwrap();
    let a = graph
        .read()
        .unwrap()
        .lookup_token::<PropertyKey>("a")
        .unwrap()
        .unwrap();
    let read = graph.read().unwrap();
    let layout = stored(&read);
    assert_eq!(
        layout.segments,
        BTreeMap::from([
            ((0, a.id()), columns::SEGMENTS),
            ((1, a.id()), columns::SEGMENTS)
        ])
    );
    assert_eq!(layout.deltas, BTreeMap::from([(2, 2)]));
    for (group, count) in [(0u64, meta::SLOTS), (1, meta::SLOTS), (2, 0)] {
        assert_eq!(segment_values(&read, group, a), count, "group {group}");
    }
    drop(read);
    let mut write = graph.write().unwrap();
    for id in [GROUP - 1, GROUP, GROUP + 1, 2 * GROUP - 1, 2 * GROUP] {
        set(
            &mut write,
            &mut model,
            id,
            "a",
            Some(PropertyValue::String(id.to_string())),
        );
    }
    delete(&mut write, &mut model, 2 * GROUP + 1);
    write.commit().unwrap();
    check(&graph.read().unwrap(), &model).unwrap();
    drop(graph);
    check(&open(&fs).read().unwrap(), &model).unwrap();
}

#[test]
fn a_new_node_in_the_slot_of_no_node_starts_with_no_values() {
    let (fs, graph, mut model) =
        graph_of(100, |id| values_of(id.wrapping_mul(0x9e37_79b9_7f4a_7c15)));
    let mut write = graph.write().unwrap();
    write.skip_node_ids_to(GROUP + 10);
    model.next = GROUP + 10;
    for id in (0..100).step_by(3) {
        delete(&mut write, &mut model, id);
    }
    create(&mut write, &mut model, true, Values::new());
    check(&write, &model).unwrap();
    write.commit().unwrap();
    check(&graph.read().unwrap(), &model).unwrap();
    drop(graph);
    check(&open(&fs).read().unwrap(), &model).unwrap();
}

fn version_of(read: &GraphTx<impl ReadTransaction>, b: Token<PropertyKey>) -> usize {
    let found = read
        .node_property(
            &mut LabelReader::default(),
            &mut ColumnReader::default(),
            NodeId(0),
            Some(b),
            |cell| cell.to_value(),
        )
        .unwrap();
    match found {
        Some(Some(PropertyValue::Integer(version))) => usize::try_from(version).unwrap(),
        other => panic!("node 0 holds no version: {other:?}"),
    }
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn readers_during_column_writes_see_the_snapshot_they_began_at() {
    let (_fs, graph, mut model) = graph_of(GROUP + 50, |id| {
        let mut values = values_of(id);
        values.insert("b", PropertyValue::Integer(0));
        values
    });
    let b = graph
        .read()
        .unwrap()
        .lookup_token::<PropertyKey>("b")
        .unwrap()
        .unwrap();
    let versions = Mutex::new(vec![Arc::new(model.clone())]);
    let commits = test_scale::cases(60).min(200) as usize;
    let done = AtomicBool::new(false);
    let seen: [AtomicUsize; 3] = Default::default();
    thread::scope(|scope| {
        let readers: Vec<_> = seen
            .iter()
            .map(|seen| {
                scope.spawn(|| {
                    while !done.load(Ordering::Acquire) {
                        let read = graph.read().unwrap();
                        let version = version_of(&read, b);
                        let expected = Arc::clone(&lock(&versions)[version]);
                        check(&read, &expected).unwrap();
                        thread::yield_now();
                        assert_eq!(version_of(&read, b), version);
                        check(&read, &expected).unwrap();
                        seen.fetch_max(version, Ordering::Release);
                    }
                })
            })
            .collect();
        let mut random = 5u64;
        let mut next = || {
            random = random
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (random >> 33) as usize
        };
        for version in 1..=commits {
            let mut write = graph.write().unwrap();
            let op = match next() % 6 {
                0 => Op::Set(next(), next() % KEYS.len(), next() as u8),
                1 => Op::SetEvery {
                    stride: 1 + next() % 3,
                    key: 0,
                    pick: next() as u8,
                },
                2 => Op::Remove(next(), 2),
                3 => Op::Create {
                    indexed: true,
                    seed: next() as u64,
                },
                4 => Op::Relabel(next()),
                _ => Op::Set(next(), 3, next() as u8),
            };
            apply(&mut write, &mut model, &op).unwrap();
            if !model.nodes.contains_key(&0) {
                panic!("node 0 keeps the version");
            }
            set(
                &mut write,
                &mut model,
                0,
                "b",
                Some(PropertyValue::Integer(version as i64)),
            );
            let snapshot = Arc::new(model.clone());
            lock(&versions).push(snapshot);
            write.commit().unwrap();
            if version == commits / 2 {
                wait_for_readers_to_see(&seen, &readers, version);
            }
        }
        done.store(true, Ordering::Release);
        for reader in readers {
            reader.join().unwrap();
        }
    });
}

#[test]
fn a_commit_that_changes_more_nodes_than_a_group_has_room_for_deltas_folds_even_without_a_difference()
 {
    let (fs, graph, mut model) = graph_of(300, only_b(PropertyValue::Integer(1)));
    let entries = |graph: &Graph<TestStorage>| {
        graph
            .read()
            .unwrap()
            .transaction
            .scan_prefix(Table::NodeColumns, &[])
            .unwrap()
    };
    let before = entries(&graph);
    let mut write = graph.write().unwrap();
    for id in 0..=columns::MAX_DELTAS as u64 {
        set(
            &mut write,
            &mut model,
            id,
            "b",
            Some(PropertyValue::Integer(1)),
        );
    }
    write.commit().unwrap();
    assert_eq!(
        entries(&graph),
        before,
        "folding values equal to the segments' rewrites nothing"
    );
    let mut write = graph.write().unwrap();
    for id in 0..=columns::MAX_DELTAS as u64 {
        let value = (id == 7).then_some(PropertyValue::Integer(9));
        set(&mut write, &mut model, id, "b", value);
    }
    write.commit().unwrap();
    let read = graph.read().unwrap();
    let b = read.lookup_token::<PropertyKey>("b").unwrap().unwrap();
    assert_eq!(stored(&read).deltas.get(&0), None, "the changes are folded");
    assert_eq!(segment_values(&read, 0, b), 300 - columns::MAX_DELTAS);
    assert_eq!(read.check_integrity().unwrap(), vec![]);
    check(&read, &model).unwrap();
    drop(read);
    drop(graph);
    check(&open(&fs).read().unwrap(), &model).unwrap();
}

#[test]
fn a_query_reads_a_column_the_budget_dropped_in_place_instead_of_loading_it_again() {
    let (_fs, graph, _model) = graph_of(GROUP + 300, |id| {
        Values::from([("b", PropertyValue::Integer(id as i64))])
    });
    let read = graph.read().unwrap();
    let b = read.lookup_token::<PropertyKey>("b").unwrap().unwrap();
    let mut labels = LabelReader::default();
    let mut columns = ColumnReader::with_budget(1);
    for _ in 0..4 {
        for group in [0, 1] {
            for at in 0..=2 * columns::PROBES as u64 {
                let id = group * GROUP + at * 7;
                let value = read
                    .node_property(&mut labels, &mut columns, NodeId(id), Some(b), |cell| {
                        cell.to_value()
                    })
                    .unwrap()
                    .flatten();
                assert_eq!(value, Some(PropertyValue::Integer(id as i64)), "node {id}");
            }
        }
    }
    assert_eq!(columns.loads, 2, "each group's column is loaded once");
}

#[test]
fn a_query_reads_a_few_values_of_a_column_in_place_and_loads_the_column_to_read_more() {
    let (_fs, graph, _model) = graph_of(300, |id| {
        Values::from([("b", PropertyValue::Integer(id as i64))])
    });
    let read = graph.read().unwrap();
    let b = read.lookup_token::<PropertyKey>("b").unwrap().unwrap();
    let mut labels = LabelReader::default();
    let mut columns = ColumnReader::default();
    let state = |columns: &ColumnReader| match (
        columns.columns.values().count(),
        columns.probes.values().collect::<Vec<_>>().as_slice(),
    ) {
        (0, [columns::Probes::Read(probes)]) => Some(*probes),
        (1, [columns::Probes::Loaded]) => None,
        other => panic!("{other:?}"),
    };
    for id in 0..=columns::PROBES as u64 {
        if id > 0 {
            assert_eq!(state(&columns), Some(id as usize), "after {id} reads");
        }
        let value = read
            .node_property(&mut labels, &mut columns, NodeId(id * 7), Some(b), |cell| {
                cell.to_value()
            })
            .unwrap()
            .flatten();
        assert_eq!(value, Some(PropertyValue::Integer(id as i64 * 7)));
    }
    assert_eq!(state(&columns), None, "the column is loaded");
    let value = read
        .node_property(&mut labels, &mut columns, NodeId(299), Some(b), |cell| {
            cell.to_value()
        })
        .unwrap()
        .flatten();
    assert_eq!(value, Some(PropertyValue::Integer(299)));
}

#[test]
fn a_scan_of_part_of_a_group_reads_only_the_segments_and_deltas_of_its_slots() {
    let slots = meta::SLOTS as u64;
    let (_fs, graph, mut model) = graph_of(slots, |id| {
        Values::from([("a", PropertyValue::Integer(id as i64))])
    });
    let segment = columns::SEGMENT_SLOTS as u64;
    let (first, last) = (200, 7 * segment);
    let mut write = graph.write().unwrap();
    for id in [10, 4 * segment, 300, last] {
        set(
            &mut write,
            &mut model,
            id,
            "a",
            Some(PropertyValue::Integer(-1)),
        );
    }
    write.commit().unwrap();
    let read = graph.read().unwrap();
    assert_eq!(stored(&read).deltas, BTreeMap::from([(0, 4)]));
    let a = read.lookup_token::<PropertyKey>("a").unwrap().unwrap();
    let tokens = [Some(a)];
    let part = read
        .scan_nodes(NodeId(first), NodeId(last), &tokens)
        .unwrap();
    let whole = read.scan_group(NodeId(first), &tokens).unwrap();
    let covered = first / segment * segment..(last / segment + 1) * segment;
    for id in 0..slots {
        let expected = &model.nodes[&id].1["a"];
        let in_whole = whole
            .cell(NodeId(id), 0)
            .unwrap()
            .unwrap()
            .to_value()
            .unwrap();
        assert!(
            same_bits(&in_whole, expected),
            "node {id} in the whole group"
        );
        let in_part = part.cell(NodeId(id), 0).unwrap();
        if (first..=last).contains(&id) {
            let in_part = in_part.unwrap().to_value().unwrap();
            assert!(same_bits(&in_part, expected), "node {id} in the part");
        } else if !covered.contains(&id) {
            assert!(in_part.is_none(), "node {id} lies outside the part");
        }
    }
    let after = part
        .cell(NodeId(last + 1), 0)
        .unwrap()
        .unwrap()
        .to_value()
        .unwrap();
    assert!(
        same_bits(&after, &model.nodes[&(last + 1)].1["a"]),
        "the part reads the whole segment of its last node"
    );
}

struct DeltaCounting {
    inner: TestStorage,
    loaded: Rc<Cell<usize>>,
}

struct DeltaCountingRead<'a> {
    inner: <TestStorage as Storage>::Read<'a>,
    loaded: Rc<Cell<usize>>,
}

impl DeltaCountingRead<'_> {
    fn count(&self, table: Table, key: &[u8]) {
        let delta = columns::delta_key(0, 0);
        if table == Table::NodeColumns && key.len() == delta.len() && key.first() == delta.first() {
            self.loaded.set(self.loaded.get() + 1);
        }
    }
}

impl Storage for DeltaCounting {
    type Read<'a> = DeltaCountingRead<'a>;
    type Write<'a> = <TestStorage as Storage>::Write<'a>;

    fn begin_read(&self) -> Result<DeltaCountingRead<'_>, StorageError> {
        Ok(DeltaCountingRead {
            inner: self.inner.begin_read()?,
            loaded: Rc::clone(&self.loaded),
        })
    }

    fn begin_write(&self) -> Result<Self::Write<'_>, StorageError> {
        self.inner.begin_write()
    }

    fn write_copy(
        snapshot: &DeltaCountingRead<'_>,
        path: &std::path::Path,
    ) -> Result<(), StorageError> {
        TestStorage::write_copy(&snapshot.inner, path)
    }

    fn position(&self) -> Option<u64> {
        Storage::position(&self.inner)
    }
}

impl ReadTransaction for DeltaCountingRead<'_> {
    const SEES_ONLY_COMMITTED: bool =
        <<TestStorage as Storage>::Read<'static> as ReadTransaction>::SEES_ONLY_COMMITTED;

    fn get(&self, table: Table, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        self.count(table, key);
        self.inner.get(table, key)
    }

    fn position(&self) -> Option<u64> {
        self.inner.position()
    }

    fn scan_prefix(
        &self,
        table: Table,
        prefix: &[u8],
    ) -> Result<Vec<crate::storage::Entry>, StorageError> {
        let entries = self.inner.scan_prefix(table, prefix)?;
        for (key, _) in &entries {
            self.count(table, key);
        }
        Ok(entries)
    }

    fn scan_range(
        &self,
        table: Table,
        start: &[u8],
        end: &[u8],
    ) -> Result<Vec<crate::storage::Entry>, StorageError> {
        let entries = self.inner.scan_range(table, start, end)?;
        for (key, _) in &entries {
            self.count(table, key);
        }
        Ok(entries)
    }

    fn get_with<R, E: From<StorageError>>(
        &self,
        table: Table,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> Result<R, E>,
    ) -> Result<Option<R>, E> {
        self.count(table, key);
        self.inner.get_with(table, key, read)
    }

    fn visit_prefix<E: From<StorageError>>(
        &self,
        table: Table,
        prefix: &[u8],
        mut visit: impl FnMut(&[u8], &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        self.inner.visit_prefix(table, prefix, |key, value| {
            self.count(table, key);
            visit(key, value)
        })
    }

    fn visit_range<E: From<StorageError>>(
        &self,
        table: Table,
        start: &[u8],
        end: &[u8],
        mut visit: impl FnMut(&[u8], &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        self.inner.visit_range(table, start, end, |key, value| {
            self.count(table, key);
            visit(key, value)
        })
    }

    fn visit_prefix_peek<E: From<StorageError>>(
        &self,
        table: Table,
        prefix: &[u8],
        mut visit: impl FnMut(&[u8], Peek<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.inner.visit_prefix_peek(table, prefix, |key, value| {
            self.count(table, key);
            visit(key, value)
        })
    }

    fn visit_range_peek<E: From<StorageError>>(
        &self,
        table: Table,
        start: &[u8],
        end: &[u8],
        mut visit: impl FnMut(&[u8], Peek<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.inner
            .visit_range_peek(table, start, end, |key, value| {
                self.count(table, key);
                visit(key, value)
            })
    }
}

#[test]
fn a_point_read_of_a_snapshot_beside_scattered_updates_reads_one_delta_of_the_group() {
    let loaded = Rc::new(Cell::new(0));
    let fs = SimFs::new();
    let graph = Graph::open(DeltaCounting {
        inner: test_engine::on_sim(&fs).unwrap(),
        loaded: Rc::clone(&loaded),
    })
    .unwrap();
    let mut model = Model::default();
    let mut write = graph.write().unwrap();
    for id in 0..300 {
        create(
            &mut write,
            &mut model,
            false,
            Values::from([("b", PropertyValue::Integer(id as i64))]),
        );
    }
    write.commit().unwrap();
    let changed = [3, 70, 120, 200, 250];
    let mut write = graph.write().unwrap();
    for id in changed {
        set(
            &mut write,
            &mut model,
            id,
            "b",
            Some(PropertyValue::Integer(-1)),
        );
    }
    write.commit().unwrap();
    let read = graph.read().unwrap();
    let b = read.lookup_token::<PropertyKey>("b").unwrap().unwrap();
    let mut columns = ColumnReader::default();
    let mut value = |id: u64| {
        read.node_property(
            &mut LabelReader::default(),
            &mut columns,
            NodeId(id),
            Some(b),
            |cell| cell.to_value(),
        )
        .unwrap()
        .flatten()
    };
    loaded.set(0);
    assert_eq!(value(70), Some(PropertyValue::Integer(-1)));
    assert_eq!(
        loaded.get(),
        1,
        "the first read of the group gets only its node's delta"
    );
    loaded.set(0);
    assert_eq!(value(5), Some(PropertyValue::Integer(5)));
    assert_eq!(
        loaded.get(),
        changed.len(),
        "a second node of the group loads its deltas once"
    );
    loaded.set(0);
    for id in changed {
        assert_eq!(value(id), Some(PropertyValue::Integer(-1)));
    }
    assert_eq!(
        loaded.get(),
        0,
        "the loaded deltas serve every later read of the group"
    );
    check(&read, &model).unwrap();
}

fn column_bytes(read: &GraphTx<impl ReadTransaction>) -> usize {
    read.transaction
        .scan_prefix(Table::NodeColumns, &[])
        .unwrap()
        .iter()
        .map(|(key, value)| key.len() + value.len())
        .sum()
}

#[test]
fn a_value_too_large_for_a_part_replaces_the_one_before_it_in_its_segment() {
    const COUNT: u64 = 130;
    const LENGTH: usize = 4000;
    let (fs, graph, mut model) = graph_of(COUNT, |id| Values::from([("b", long_text(id, LENGTH))]));
    let b = graph
        .read()
        .unwrap()
        .lookup_token::<PropertyKey>("b")
        .unwrap()
        .unwrap();
    let loaded = column_bytes(&graph.read().unwrap());
    for id in 0..COUNT {
        let mut write = graph.write().unwrap();
        set(
            &mut write,
            &mut model,
            id,
            "b",
            Some(long_text(id + COUNT, LENGTH)),
        );
        write.commit().unwrap();
        let read = graph.read().unwrap();
        assert_eq!(stored(&read).deltas.get(&0), None, "after node {id}");
        assert_eq!(column_bytes(&read), loaded, "after node {id}");
    }
    assert_eq!(segment_values(&graph.read().unwrap(), 0, b), COUNT as usize);
    check(&graph.read().unwrap(), &model).unwrap();
    drop(graph);
    check(&open(&fs).read().unwrap(), &model).unwrap();
}

#[test]
fn a_value_that_grows_past_a_part_or_shrinks_below_one_leaves_its_segment_canonical() {
    let (fs, graph, mut model) = graph_of(130, |id| {
        Values::from([("b", PropertyValue::Integer(id as i64))])
    });
    let b = graph
        .read()
        .unwrap()
        .lookup_token::<PropertyKey>("b")
        .unwrap()
        .unwrap();
    assert_eq!(stored(&graph.read().unwrap()).segments[&(0, b.id())], 3);
    let steps: [&[(u64, Option<PropertyValue>)]; 7] = [
        &[(5, Some(long_text(5, 2000)))],
        &[(9, Some(long_text(9, 3000)))],
        &[(5, Some(PropertyValue::Integer(-5)))],
        &[(9, None)],
        &[(0, Some(long_text(0, 2000))), (1, Some(long_text(1, 2000)))],
        &[(0, None)],
        &[(1, Some(PropertyValue::Integer(-1)))],
    ];
    let parts = [66, 66, 66, 3, 65, 65, 3];
    for (step, (changes, parts)) in steps.iter().zip(parts).enumerate() {
        let mut write = graph.write().unwrap();
        set(
            &mut write,
            &mut model.clone(),
            1,
            "b",
            Some(long_text(1, 5000)),
        );
        write.rollback().unwrap();
        check(&graph.read().unwrap(), &model).unwrap();
        let mut write = graph.write().unwrap();
        for (id, value) in *changes {
            set(&mut write, &mut model, *id, "b", value.clone());
        }
        write.commit().unwrap();
        let layout = stored(&graph.read().unwrap());
        assert_eq!(layout.deltas.get(&0), None, "step {step}");
        assert_eq!(
            layout.segments[&(0, b.id())],
            parts,
            "step {step}: {layout:?}"
        );
        check(&graph.read().unwrap(), &model).unwrap();
    }
    drop(graph);
    check(&open(&fs).read().unwrap(), &model).unwrap();
}

#[test]
fn deleting_the_last_node_of_a_group_after_its_large_value_shrank_checks_clean_before_it_commits() {
    let fs = SimFs::new();
    let graph = open(&fs);
    let mut model = Model::default();
    let mut write = graph.write().unwrap();
    create(&mut write, &mut model, false, values_of(0));
    write.skip_node_ids_to(GROUP);
    model.next = GROUP;
    write.commit().unwrap();
    for value in [any_value_at(18), value_at(0)] {
        let mut write = graph.write().unwrap();
        set(&mut write, &mut model, 0, KEYS[0], Some(value));
        write.commit().unwrap();
        check(&graph.read().unwrap(), &model).unwrap();
    }
    let mut write = graph.write().unwrap();
    delete(&mut write, &mut model, 0);
    check(&write, &model).unwrap();
    write.commit().unwrap();
    assert_eq!(stored(&graph.read().unwrap()), Stored::default());
    check(&graph.read().unwrap(), &model).unwrap();
}

#[test]
fn deleting_the_last_node_of_a_group_whose_value_lies_in_a_segment_checks_clean_before_it_commits()
{
    let fs = SimFs::new();
    let graph = open(&fs);
    let mut model = Model::default();
    let mut write = graph.write().unwrap();
    for id in 0..=columns::MAX_DELTAS as u64 {
        let values = match id {
            0 => Values::from([("a", PropertyValue::Integer(7))]),
            _ => Values::new(),
        };
        create(&mut write, &mut model, false, values);
    }
    write.skip_node_ids_to(GROUP);
    model.next = GROUP;
    write.commit().unwrap();
    let mut write = graph.write().unwrap();
    for id in 1..=columns::MAX_DELTAS as u64 {
        delete(&mut write, &mut model, id);
    }
    write.commit().unwrap();
    let layout = stored(&graph.read().unwrap());
    assert!(
        !layout.segments.is_empty() && layout.deltas.is_empty(),
        "{layout:?}"
    );
    let mut write = graph.write().unwrap();
    delete(&mut write, &mut model, 0);
    check(&write, &model).unwrap();
    write.commit().unwrap();
    assert_eq!(stored(&graph.read().unwrap()), Stored::default());
    check(&graph.read().unwrap(), &model).unwrap();
}

#[test]
fn a_created_node_writes_a_value_too_large_for_a_part_straight_to_its_segment() {
    let (_fs, graph, model) = graph_of(3, |id| {
        Values::from([
            ("a", PropertyValue::Integer(id as i64)),
            ("b", long_text(id, 2000)),
        ])
    });
    let read = graph.read().unwrap();
    let b = read.lookup_token::<PropertyKey>("b").unwrap().unwrap();
    assert_eq!(stored(&read).deltas.get(&0), Some(&3));
    assert_eq!(segment_values(&read, 0, b), 3);
    for (key, value) in read
        .transaction
        .scan_prefix(Table::NodeColumns, &[])
        .unwrap()
    {
        if let columns::ColumnKey::Delta { .. } = columns::parse_key(&key).unwrap() {
            for entry in columns::DeltaRef::parse(&key, &value).unwrap().entries() {
                let (token, cell) = entry.unwrap();
                assert!(
                    !cell.as_ref().is_some_and(columns::stands_alone),
                    "the delta of a created node keeps property {token:?}, too large for a part"
                );
            }
        }
    }
    assert_eq!(read.check_integrity().unwrap(), vec![]);
    check(&read, &model).unwrap();
}
