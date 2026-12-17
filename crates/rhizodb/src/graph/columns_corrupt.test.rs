use super::columns_model_tests::KEYS;
use super::columns_model_tests::Model;
use super::columns_model_tests::check;
use super::columns_model_tests::create;
use super::columns_model_tests::open;
use super::columns_model_tests::set;
use super::columns_model_tests::values_of;
use super::*;
use crate::engine::sim_fs::SimFs;
use crate::storage::test_engine::TestStorage;
use crate::test_scale;
use crate::value::PropertyValue;
use crate::value::tests::same_bits;

const GROUP: u64 = meta::SLOTS as u64;

type Entries = Vec<(Vec<u8>, Vec<u8>)>;

fn graph_with_segments_and_deltas<S: Storage>(graph: &Graph<S>) -> Model {
    let mut model = Model::default();
    let mut write = graph.write().unwrap();
    for id in 0..150u64 {
        create(
            &mut write,
            &mut model,
            id % 2 == 0,
            values_of(id.wrapping_mul(0x9e37_79b9)),
        );
    }
    write.skip_node_ids_to(GROUP);
    model.next = GROUP;
    for id in 0..70u64 {
        let mut values = values_of(id);
        values.insert("a", PropertyValue::Integer(id as i64));
        values.insert("b", PropertyValue::Boolean(id % 3 == 0));
        values.insert("c", PropertyValue::String(format!("c{id}")));
        values.insert("d", PropertyValue::Float(id as f64 / 2.0));
        create(&mut write, &mut model, true, values);
    }
    write.commit().unwrap();
    let edits: [(u64, &str, Option<PropertyValue>); 5] = [
        (3, "a", Some(PropertyValue::Integer(33))),
        (5, "b", None),
        (
            GROUP + 2,
            "c",
            Some(PropertyValue::String("graph".to_owned())),
        ),
        (GROUP + 4, "a", None),
        (GROUP + 6, "d", Some(PropertyValue::Integer(6))),
    ];
    for (id, key, value) in edits {
        let mut write = graph.write().unwrap();
        set(&mut write, &mut model, id, key, value);
        write.commit().unwrap();
    }
    model
}

fn column_entries(read: &GraphTx<impl ReadTransaction>) -> Entries {
    read.transaction
        .scan_prefix(Table::NodeColumns, &[])
        .unwrap()
}

fn is_corruption(error: &GraphError) -> bool {
    matches!(error, GraphError::Corrupt(_) | GraphError::Decode(_))
}

fn answers_or_fails(read: &GraphTx<impl ReadTransaction>, model: &Model) -> usize {
    let mut failed = 0;
    let mut outcome = |result: Result<(), GraphError>| {
        if let Err(error) = result {
            assert!(is_corruption(&error), "{error:?} is reported as corruption");
            failed += 1;
        }
    };
    let tokens: Vec<(&str, Option<Token<PropertyKey>>)> = KEYS
        .iter()
        .map(|name| (*name, read.lookup_token::<PropertyKey>(name).unwrap()))
        .collect();
    let mut labels = LabelReader::default();
    let mut columns = ColumnReader::default();
    for (id, (_, values)) in &model.nodes {
        let node = NodeId(*id);
        outcome(read.node(node).map(|record| {
            let record = record.unwrap();
            assert_eq!(record.properties.len(), values.len(), "properties of {id}");
        }));
        for (name, token) in &tokens {
            let expected = values.get(name);
            for shared in [true, false] {
                let found = if shared {
                    read.node_property(&mut labels, &mut columns, node, *token, |cell| {
                        cell.to_value()
                    })
                } else {
                    read.node_property(
                        &mut LabelReader::default(),
                        &mut ColumnReader::default(),
                        node,
                        *token,
                        |cell| cell.to_value(),
                    )
                };
                outcome(found.map(|found| {
                    let found = found.unwrap();
                    let agrees = match (&found, expected) {
                        (Some(found), Some(expected)) => same_bits(found, expected),
                        (None, None) => true,
                        _ => false,
                    };
                    assert!(agrees, "{id}.{name}: {found:?} != {expected:?}");
                }));
            }
        }
    }
    failed
}

fn corrupt_and_check<S: Storage>(
    graph: &Graph<S>,
    model: &Model,
    key: &[u8],
    value: Option<&[u8]>,
) -> usize {
    let original = graph
        .read()
        .unwrap()
        .transaction
        .get(Table::NodeColumns, key)
        .unwrap();
    let put = |value: Option<&[u8]>| {
        let mut write = graph.write().unwrap();
        match value {
            Some(value) => write
                .transaction
                .put(Table::NodeColumns, key, value)
                .unwrap(),
            None => write.transaction.delete(Table::NodeColumns, key).unwrap(),
        }
        write.commit().unwrap();
    };
    put(value);
    let read = graph.read().unwrap();
    let failed = answers_or_fails(&read, model);
    let violations = read.check_integrity().unwrap();
    assert!(
        !violations.is_empty(),
        "the integrity check reports {key:?}"
    );
    drop(read);
    let (group, token) = match columns::parse_key(key).unwrap() {
        columns::ColumnKey::Segment { group, token, .. }
        | columns::ColumnKey::Chunk { group, token, .. } => (group, token),
        columns::ColumnKey::Delta { group, .. } | columns::ColumnKey::Erase { group } => {
            let read = graph.read().unwrap();
            (
                group,
                read.lookup_token::<PropertyKey>("a").unwrap().unwrap(),
            )
        }
    };
    let node = model.nodes.keys().find(|id| **id / GROUP == group).copied();
    if let Some(node) = node {
        let mut write = graph.write().unwrap();
        write.committing = true;
        let wrote = write
            .set_node_property(NodeId(node), token, PropertyValue::Integer(-1))
            .and_then(|()| write.flush_columns());
        if let Err(error) = wrote {
            assert!(is_corruption(&error), "{error:?} is reported as corruption");
        }
        write.rollback().unwrap();
    }
    put(original.as_deref());
    check(&graph.read().unwrap(), model).unwrap();
    failed
}

fn healthy() -> (SimFs, Graph<TestStorage>, Model) {
    let fs = SimFs::new();
    let graph = open(&fs);
    let model = graph_with_segments_and_deltas(&graph);
    check(&graph.read().unwrap(), &model).unwrap();
    (fs, graph, model)
}

fn positions(length: usize, head: u32) -> Vec<usize> {
    let head = test_scale::cases(head) as usize;
    let stride = (length / test_scale::cases(12) as usize).max(1);
    let mut positions: Vec<usize> = (0..head.min(length)).collect();
    positions.extend((head..length).step_by(stride));
    positions.push(length - 1);
    positions
}

#[test]
fn the_healthy_graph_keeps_segments_and_deltas_in_both_groups() {
    let (_fs, graph, _) = healthy();
    let read = graph.read().unwrap();
    let mut segments = BTreeSet::new();
    let mut deltas = Vec::new();
    for (key, _) in column_entries(&read) {
        match columns::parse_key(&key).unwrap() {
            columns::ColumnKey::Segment { group, segment, .. }
            | columns::ColumnKey::Chunk { group, segment, .. } => {
                segments.insert((group, segment));
            }
            columns::ColumnKey::Delta { group, slot } => deltas.push((group, slot)),
            columns::ColumnKey::Erase { .. } => {}
        }
    }
    assert_eq!(segments, [(0, 0), (0, 1), (0, 2), (1, 0), (1, 1)].into());
    deltas.sort_unstable();
    assert_eq!(deltas, vec![(0, 3), (0, 5), (1, 2), (1, 4), (1, 6)]);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_changed_byte_in_any_column_entry_fails_reads_that_need_it_and_never_misanswers() {
    let (_fs, graph, model) = healthy();
    let entries = column_entries(&graph.read().unwrap());
    for (key, value) in &entries {
        let mut failed = 0;
        for at in positions(value.len(), 12) {
            for flip in [0x01, 0x80] {
                let mut changed = value.clone();
                changed[at] ^= flip;
                failed += corrupt_and_check(&graph, &model, key, Some(&changed));
            }
        }
        assert!(failed > 0, "a damaged {key:?} fails some read");
    }
}

#[test]
fn a_cut_padded_or_emptied_column_entry_fails_reads_that_need_it() {
    let (_fs, graph, model) = healthy();
    let entries = column_entries(&graph.read().unwrap());
    for (key, value) in &entries {
        let mut padded = value.clone();
        padded.push(0);
        let changes = [
            value[..value.len() - 1].to_vec(),
            value[..value.len() / 2].to_vec(),
            Vec::new(),
            padded,
        ];
        for changed in changes {
            let failed = corrupt_and_check(&graph, &model, key, Some(&changed));
            assert!(failed > 0, "a cut or padded {key:?} fails some read");
        }
    }
}

fn chunked() -> (SimFs, Graph<TestStorage>, Model) {
    let fs = SimFs::new();
    let graph = open(&fs);
    let mut model = Model::default();
    let lengths = [1500, 3000, 5000, 1200, 20, 2600];
    let mut write = graph.write().unwrap();
    for id in 0..lengths.len() {
        create(&mut write, &mut model, id % 2 == 0, values_of(id as u64));
    }
    write.commit().unwrap();
    let mut write = graph.write().unwrap();
    for (id, length) in lengths.into_iter().enumerate() {
        let text = format!("{id}:{}", "k".repeat(length))[..length].to_owned();
        set(
            &mut write,
            &mut model,
            id as u64,
            "b",
            Some(PropertyValue::String(text)),
        );
    }
    write.commit().unwrap();
    check(&graph.read().unwrap(), &model).unwrap();
    (fs, graph, model)
}

#[test]
fn a_damaged_missing_or_stray_chunk_of_a_column_part_fails_reads_that_need_it() {
    let (_fs, graph, model) = chunked();
    let entries = column_entries(&graph.read().unwrap());
    let chunked: Vec<&(Vec<u8>, Vec<u8>)> = entries
        .iter()
        .filter(|(key, value)| {
            matches!(
                columns::parse_key(key),
                Ok(columns::ColumnKey::Chunk { .. })
            ) || matches!(columns::chunks_of(value), Ok(Some(_)))
        })
        .collect();
    assert!(
        chunked.len() >= 8,
        "the graph stores its long values in chunks"
    );
    for (key, value) in &chunked {
        let mut flipped = value.clone();
        let middle = flipped.len() / 2;
        flipped[middle] ^= 0x01;
        let later = matches!(
            columns::parse_key(key),
            Ok(columns::ColumnKey::Chunk { .. })
        );
        let changes = [
            Some(Some(flipped)),
            Some(Some(value[..value.len() / 2].to_vec())),
            Some(Some(Vec::new())),
            later.then_some(None),
        ];
        for changed in changes.into_iter().flatten() {
            let failed = corrupt_and_check(&graph, &model, key, changed.as_deref());
            assert!(failed > 0, "a damaged or missing {key:?} fails some read");
        }
        if let Some((_, other)) = chunked
            .iter()
            .find(|(held, bytes)| held != key && bytes != value)
        {
            let failed = corrupt_and_check(&graph, &model, key, Some(other));
            assert!(failed > 0, "{key:?} holding another chunk fails some read");
        }
    }
    let (head, count) = entries
        .iter()
        .find_map(|(key, value)| Some((key, columns::chunks_of(value).ok()??)))
        .unwrap();
    let stray = columns::chunk_key(head, count);
    let failed = corrupt_and_check(&graph, &model, &stray, Some(b"stray"));
    assert!(
        failed > 0,
        "a chunk past the last of {head:?} fails some read"
    );
}

#[test]
fn a_column_entry_stored_under_another_key_fails_reads_that_need_it() {
    let (_fs, graph, model) = healthy();
    let entries = column_entries(&graph.read().unwrap());
    for (key, value) in entries.iter().step_by(3) {
        for (_, other) in entries
            .iter()
            .filter(|(held, bytes)| held != key && bytes != value)
            .step_by(4)
        {
            let failed = corrupt_and_check(&graph, &model, key, Some(other));
            assert!(failed > 0, "{key:?} under another key fails some read");
        }
    }
}

struct Backward {
    inner: TestStorage,
}

struct BackwardRead<'a> {
    inner: <TestStorage as Storage>::Read<'a>,
}

impl Storage for Backward {
    type Read<'a> = BackwardRead<'a>;
    type Write<'a> = <TestStorage as Storage>::Write<'a>;

    fn begin_read(&self) -> Result<BackwardRead<'_>, StorageError> {
        Ok(BackwardRead {
            inner: self.inner.begin_read()?,
        })
    }

    fn begin_write(&self) -> Result<Self::Write<'_>, StorageError> {
        self.inner.begin_write()
    }

    fn write_copy(snapshot: &BackwardRead<'_>, path: &std::path::Path) -> Result<(), StorageError> {
        TestStorage::write_copy(&snapshot.inner, path)
    }
}

impl ReadTransaction for BackwardRead<'_> {
    const SEES_ONLY_COMMITTED: bool =
        <<TestStorage as Storage>::Read<'static> as ReadTransaction>::SEES_ONLY_COMMITTED;

    fn get(&self, table: Table, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.get(table, key)
    }

    fn scan_prefix(
        &self,
        table: Table,
        prefix: &[u8],
    ) -> Result<Vec<crate::storage::Entry>, StorageError> {
        self.inner.scan_prefix(table, prefix)
    }

    fn scan_range(
        &self,
        table: Table,
        start: &[u8],
        end: &[u8],
    ) -> Result<Vec<crate::storage::Entry>, StorageError> {
        self.inner.scan_range(table, start, end)
    }

    fn get_with<R, E: From<StorageError>>(
        &self,
        table: Table,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> Result<R, E>,
    ) -> Result<Option<R>, E> {
        self.inner.get_with(table, key, read)
    }

    fn visit_prefix<E: From<StorageError>>(
        &self,
        table: Table,
        prefix: &[u8],
        visit: impl FnMut(&[u8], &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        self.inner.visit_prefix(table, prefix, visit)
    }

    fn visit_range<E: From<StorageError>>(
        &self,
        table: Table,
        start: &[u8],
        end: &[u8],
        mut visit: impl FnMut(&[u8], &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        if table == Table::NodeColumns
            && let Ok(columns::ColumnKey::Segment { group, token, .. }) = columns::parse_key(start)
            && token.id() > 0
        {
            let lowest = columns::segment_key(group, Token::new(0), 0, 0);
            if let Some((key, value)) = self.inner.scan_range(table, &lowest, end)?.first() {
                visit(key, value)?;
            }
        }
        self.inner.visit_range(table, start, end, visit)
    }
}

#[test]
fn a_column_scan_that_gives_a_segment_before_its_start_fails_instead_of_looping() {
    let graph = std::sync::Arc::new(
        Graph::open(Backward {
            inner: crate::storage::test_engine::in_memory(),
        })
        .unwrap(),
    );
    graph_with_segments_and_deltas(&*graph);
    let (sent, received) = std::sync::mpsc::channel();
    let reading = std::sync::Arc::clone(&graph);
    std::thread::spawn(move || {
        let read = reading.read().unwrap();
        let found = read
            .node_properties(
                &mut LabelReader::default(),
                &mut ColumnReader::default(),
                NodeId(GROUP),
            )
            .map(drop);
        let _ = sent.send(found);
    });
    let found = received
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("reading a node's properties never ended");
    assert!(
        found.as_ref().is_err_and(is_corruption),
        "{found:?} is reported as corruption"
    );
}
