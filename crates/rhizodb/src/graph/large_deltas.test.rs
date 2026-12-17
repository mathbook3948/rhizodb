use super::tests::store_as_format_sixteen;
use super::upgrade::UpgradeStep;
use super::*;
use crate::engine::sim_fs::Crash;
use crate::engine::sim_fs::Failure;
use crate::engine::sim_fs::SimFs;
use crate::storage::test_engine;
use crate::storage::test_engine::TestStorage;
use crate::test_scale;
use crate::value::PropertyValue;

const GROUPS: u64 = 3;

const LARGE: usize = 30_000;

type Expected = BTreeMap<NodeId, Properties>;

fn large_text(id: u64) -> PropertyValue {
    PropertyValue::String(format!("{id:08}").repeat(LARGE / 8))
}

fn write_large_deltas(graph: &Graph<TestStorage>) -> Expected {
    let mut write = graph.write().unwrap();
    let small = write.intern_token::<PropertyKey>("a").unwrap();
    let large = write.intern_token::<PropertyKey>("b").unwrap();
    let mut expected = Expected::new();
    for id in 0..GROUPS * meta::SLOTS as u64 {
        let properties = Properties::from([(small, PropertyValue::Integer(id as i64))]);
        let node = write
            .create_node(NodeRecord {
                labels: BTreeSet::new(),
                properties: properties.clone(),
            })
            .unwrap();
        if meta::locate(node).1 <= 3 {
            expected.insert(node, properties);
        }
    }
    write.commit().unwrap();
    assert!(deltas_holding_large_values(graph).is_empty());
    let mut raw = graph.storage.begin_write().unwrap();
    for (node, properties) in expected.iter_mut() {
        let (group, slot) = meta::locate(*node);
        if slot >= 3 {
            continue;
        }
        let value = large_text(node.0);
        let key = columns::delta_key(group, slot);
        let bytes = columns::encode_delta(&key, [(large, Some(columns::Cell::of(&value)))]);
        raw.put(Table::NodeColumns, &key, &bytes).unwrap();
        properties.insert(large, value);
    }
    raw.commit().unwrap();
    assert_eq!(
        deltas_holding_large_values(graph).len(),
        GROUPS as usize * 3
    );
    expected
}

fn deltas_holding_large_values(graph: &Graph<TestStorage>) -> Vec<Vec<u8>> {
    let read = graph.storage.begin_read().unwrap();
    let mut found = Vec::new();
    for (key, value) in read.scan_prefix(Table::NodeColumns, &[]).unwrap() {
        if let columns::ColumnKey::Delta { .. } = columns::parse_key(&key).unwrap() {
            for entry in columns::DeltaRef::parse(&key, &value).unwrap().entries() {
                let (_, cell) = entry.unwrap();
                if cell.as_ref().is_some_and(columns::stands_alone) {
                    found.push(key.clone());
                }
            }
        }
    }
    found
}

fn assert_holds(graph: &Graph<TestStorage>, expected: &Expected, context: &str) {
    let read = graph.read().unwrap();
    for (node, properties) in expected {
        assert_eq!(
            &read.node(*node).unwrap().unwrap().properties,
            properties,
            "{context}"
        );
    }
    assert_eq!(read.check_integrity().unwrap(), vec![], "{context}");
}

fn stored_metadata(fs: &SimFs, key: &[u8]) -> Option<Vec<u8>> {
    test_engine::on_sim(fs)
        .unwrap()
        .begin_read()
        .unwrap()
        .get(Table::Metadata, key)
        .unwrap()
}

#[test]
fn an_upgrade_from_format_sixteen_folds_the_groups_whose_deltas_hold_large_values() {
    let fs = SimFs::new();
    let graph = Graph::open(test_engine::on_sim(&fs).unwrap()).unwrap();
    let expected = write_large_deltas(&graph);
    let mut previous = graph.storage.begin_write().unwrap();
    store_as_format_sixteen(&mut previous);
    previous.commit().unwrap();
    drop(graph);
    let graph = Graph::open(test_engine::on_sim(&fs).unwrap()).unwrap();
    assert_eq!(deltas_holding_large_values(&graph), Vec::<Vec<u8>>::new());
    assert_holds(&graph, &expected, "upgraded");
    assert_eq!(
        graph
            .storage
            .begin_read()
            .unwrap()
            .get(Table::Metadata, keys::FORMAT_VERSION_KEY)
            .unwrap(),
        Some(FORMAT_VERSION.to_be_bytes().to_vec())
    );
}

#[test]
fn compact_folds_the_groups_whose_deltas_hold_large_values() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let graph = Graph::open(test_engine::open(&path)).unwrap();
    let expected = write_large_deltas(&graph);
    drop(graph);
    let graph = Graph::open(test_engine::open(&path)).unwrap();
    assert_eq!(
        deltas_holding_large_values(&graph).len(),
        GROUPS as usize * 3,
        "opening a file of the current format folds nothing"
    );
    drop(graph);
    crate::Database::open(&path).unwrap().compact().unwrap();
    let graph = Graph::open(test_engine::open(&path)).unwrap();
    assert_eq!(deltas_holding_large_values(&graph), Vec::<Vec<u8>>::new());
    assert_holds(&graph, &expected, "compacted");
}

#[test]
fn a_crash_inside_the_fold_of_large_deltas_resumes_to_every_value() {
    assert_crashes_resume_to_every_value(Some(6));
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_crash_at_any_write_of_the_fold_of_large_deltas_resumes_to_every_value() {
    assert_crashes_resume_to_every_value(None);
}

fn assert_crashes_resume_to_every_value(points: Option<u64>) {
    let prepared = SimFs::new();
    let expected = {
        let graph = Graph::open(test_engine::on_sim(&prepared).unwrap()).unwrap();
        let expected = write_large_deltas(&graph);
        let mut previous = graph.storage.begin_write().unwrap();
        store_as_format_sixteen(&mut previous);
        previous.commit().unwrap();
        expected
    };
    let operations = {
        let fs = prepared.crash(Crash::KeepUnsynced);
        let storage = test_engine::on_sim(&fs).unwrap();
        let start = fs.operations();
        Graph::open(storage).unwrap();
        fs.operations() - start
    };
    assert!(operations > 0);
    let stride = points.map_or(1, |points| (operations / points).max(1));
    let mut modes = vec![Crash::DropUnsynced, Crash::KeepUnsynced];
    modes.extend((0..u64::from(test_scale::cases(2))).map(|seed| Crash::Scramble { seed }));
    let mut folded_in_part = false;
    for failure in [Failure::FromThenOn, Failure::Once] {
        for at in (0..=operations).step_by(stride as usize) {
            let fs = prepared.crash(Crash::KeepUnsynced);
            {
                let storage = test_engine::on_sim(&fs).unwrap();
                fs.fail_after(at, failure);
                let _ = Graph::open(storage);
            }
            for &mode in &modes {
                let context = format!("{failure:?} at {at} of {operations}, {mode:?}");
                let recovered = fs.crash(mode);
                let progress = stored_metadata(&recovered, keys::UPGRADE_PROGRESS_KEY);
                if progress.as_ref().is_some_and(|progress| {
                    progress.get(4) == Some(&UpgradeStep::LargeDeltas.code()) && progress.len() > 5
                }) {
                    folded_in_part = true;
                }
                let graph = match test_engine::on_sim(&recovered)
                    .map_err(GraphError::from)
                    .and_then(Graph::open)
                {
                    Ok(graph) => graph,
                    Err(error) => panic!("{context}: {error}"),
                };
                assert_eq!(
                    deltas_holding_large_values(&graph),
                    Vec::<Vec<u8>>::new(),
                    "{context}"
                );
                assert_holds(&graph, &expected, &context);
            }
        }
    }
    assert!(
        folded_in_part,
        "a crash lands after the fold committed some groups and before it finished"
    );
}

#[test]
fn only_the_groups_whose_deltas_really_hold_a_large_value_count_as_large() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let db = crate::Database::open(&path).unwrap();
    for commit in 0..4 {
        let properties: Vec<String> = (0..80)
            .map(|key| format!("p{key}: 'value {commit} {key}'"))
            .collect();
        let node = format!("(:Many {{{}}})", properties.join(", "));
        db.execute(&format!("INSERT {node}, {node}"), &crate::Parameters::new())
            .unwrap();
    }
    drop(db);
    let graph = Graph::open(test_engine::open(&path)).unwrap();
    assert_eq!(
        large_delta_groups(&graph),
        Vec::<u64>::new(),
        "deltas longer than a part that hold only small values"
    );
    let mut write = graph.write().unwrap();
    let large = write.intern_token::<PropertyKey>("large").unwrap();
    write.commit().unwrap();
    let read = graph.storage.begin_read().unwrap();
    let (key, bytes) = read
        .scan_prefix(Table::NodeColumns, &[])
        .unwrap()
        .into_iter()
        .find(|(key, _)| {
            matches!(
                columns::parse_key(key),
                Ok(columns::ColumnKey::Delta { .. })
            )
        })
        .unwrap();
    drop(read);
    let value = large_text(0);
    let delta = columns::DeltaRef::parse(&key, &bytes).unwrap();
    let mut entries: Vec<(Token<PropertyKey>, Option<columns::Cell<'_>>)> =
        delta.entries().map(Result::unwrap).collect();
    entries.push((large, Some(columns::Cell::of(&value))));
    let key: [u8; columns::DELTA_KEY] = key.as_slice().try_into().unwrap();
    let mut raw = graph.storage.begin_write().unwrap();
    raw.put(
        Table::NodeColumns,
        &key,
        &columns::encode_delta(&key, entries),
    )
    .unwrap();
    raw.commit().unwrap();
    assert_eq!(deltas_holding_large_values(&graph).len(), 1);
    assert_eq!(large_delta_groups(&graph).len(), 1);
    drop(graph);
    let db = crate::Database::open(&path).unwrap();
    let before = db.position();
    db.compact().unwrap();
    assert_ne!(db.position(), before, "the deltas were not folded");
    let folded = db.position();
    db.compact().unwrap();
    assert_eq!(
        db.position(),
        folded,
        "a second compaction committed a fold of a file that keeps no delta"
    );
    let count = db
        .execute(
            "MATCH (n:Many) WHERE n.large IS NOT NULL RETURN count(*), sum(size(n.large))",
            &crate::Parameters::new(),
        )
        .unwrap();
    assert_eq!(
        count.rows(),
        [vec![
            crate::Value::Integer(1),
            crate::Value::Integer(LARGE as i64)
        ]]
    );
    drop(db);
    let graph = Graph::open(test_engine::open(&path)).unwrap();
    let read = graph.storage.begin_read().unwrap();
    let (start, end) = columns::all_deltas_range();
    assert_eq!(
        read.scan_range(Table::NodeColumns, &start, &end).unwrap(),
        vec![]
    );
    drop(read);
    assert_eq!(graph.read().unwrap().check_integrity().unwrap(), vec![]);
}

fn large_delta_groups(graph: &Graph<TestStorage>) -> Vec<u64> {
    let (groups, rest) = GraphTx::bare(graph.storage.begin_read().unwrap())
        .delta_groups(None, &mut UpgradeBudget::new(usize::MAX), Folding::Large)
        .unwrap();
    assert_eq!(rest, None);
    groups
}
