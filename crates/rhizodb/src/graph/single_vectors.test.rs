use super::*;
use crate::IndexTarget;
use crate::engine::sim_fs::SimFs;
use crate::graph::index::SCORED_BATCHES;
use crate::graph::index::VectorMetric;
use crate::storage::test_engine;
use crate::storage::test_engine::TestStorage;
use crate::value::PropertyValue;

const DIMENSION: usize = 256;

const VECTORS: u64 = 120;

fn numbers(element: u64) -> Vec<f64> {
    (0..DIMENSION)
        .map(|at| {
            let number = f64::from(((element as u32) * 31 + at as u32 * 7) % 97) / 64.0 - 0.5;
            if element % 10 == 3 && at == 1 {
                number + 0.1
            } else {
                number
            }
        })
        .collect()
}

fn write_vectors(graph: &Graph<TestStorage>) -> Vec<NodeId> {
    let mut write = graph.write().unwrap();
    write
        .create_vector_index(
            "embedding",
            IndexTarget::Label("Doc"),
            "v",
            DIMENSION,
            VectorMetric::Cosine,
        )
        .unwrap();
    let label = write.intern_token("Doc").unwrap();
    let v = write.intern_token("v").unwrap();
    let nodes = (0..VECTORS)
        .map(|element| {
            write
                .create_node(NodeRecord {
                    labels: [label].into(),
                    properties: Properties::from([(
                        v,
                        PropertyValue::List(
                            numbers(element)
                                .into_iter()
                                .map(PropertyValue::Float)
                                .collect(),
                        ),
                    )]),
                })
                .unwrap()
        })
        .collect();
    write.commit().unwrap();
    nodes
}

fn stored_lengths(graph: &Graph<TestStorage>) -> Vec<usize> {
    graph
        .storage
        .begin_read()
        .unwrap()
        .scan_prefix(Table::Vectors, &[])
        .unwrap()
        .into_iter()
        .map(|(_, value)| value.len())
        .collect()
}

fn expected_lengths() -> Vec<usize> {
    (0..VECTORS)
        .map(|element| DIMENSION * if element % 10 == 3 { 8 } else { 4 })
        .collect()
}

fn search(graph: &Graph<TestStorage>) -> Vec<(u64, f64)> {
    graph
        .read()
        .unwrap()
        .vector_search("embedding", ElementKind::Node, &numbers(7), 50)
        .unwrap()
}

fn store_as_format_seventeen(graph: &Graph<TestStorage>) {
    let mut write = graph.storage.begin_write().unwrap();
    for (key, value) in write.scan_prefix(Table::Vectors, &[]).unwrap() {
        if value.len() == DIMENSION * 4 {
            let double: Vec<u8> = value
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|bytes| f64::from(f32::from_be_bytes(*bytes)).to_be_bytes())
                .collect();
            write.put(Table::Vectors, &key, &double).unwrap();
        }
    }
    write
        .put(
            Table::Metadata,
            keys::FORMAT_VERSION_KEY,
            &17u32.to_be_bytes(),
        )
        .unwrap();
    write.commit().unwrap();
}

#[test]
fn a_vector_that_single_precision_holds_is_stored_in_four_bytes_a_number_and_scores_exactly() {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    let nodes = write_vectors(&graph);
    assert_eq!(stored_lengths(&graph), expected_lengths());
    let query = numbers(7);
    let norm = |vector: &[f64]| vector.iter().map(|item| item * item).sum::<f64>().sqrt();
    for (id, score) in search(&graph) {
        let element = nodes.iter().position(|node| node.0 == id).unwrap() as u64;
        let vector = numbers(element);
        let mut sum = -0.0;
        let mut squares = -0.0;
        for (left, right) in query.iter().zip(&vector) {
            sum += left * right;
            squares += right * right;
        }
        assert_eq!(
            score,
            sum / (norm(&query) * squares.sqrt()) + 0.0,
            "{element}"
        );
    }
    assert_eq!(graph.read().unwrap().check_integrity().unwrap(), vec![]);
}

#[test]
fn an_upgrade_from_format_seventeen_stores_in_four_bytes_a_number_each_vector_that_fits() {
    let fs = SimFs::new();
    let graph = Graph::open(test_engine::on_sim(&fs).unwrap()).unwrap();
    write_vectors(&graph);
    let found = search(&graph);
    store_as_format_seventeen(&graph);
    assert_eq!(
        stored_lengths(&graph),
        vec![DIMENSION * 8; VECTORS as usize]
    );
    assert!(!graph.read().unwrap().check_integrity().unwrap().is_empty());
    drop(graph);
    let graph = Graph::open(test_engine::on_sim(&fs).unwrap()).unwrap();
    assert_eq!(stored_lengths(&graph), expected_lengths());
    assert_eq!(search(&graph), found);
    assert_eq!(graph.read().unwrap().check_integrity().unwrap(), vec![]);
    let stored = graph
        .storage
        .begin_read()
        .unwrap()
        .get(Table::Metadata, keys::FORMAT_VERSION_KEY)
        .unwrap();
    assert_eq!(stored, Some(FORMAT_VERSION.to_be_bytes().to_vec()));
}

#[test]
fn the_step_that_narrows_vectors_restarts_from_its_beginning_without_change() {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    write_vectors(&graph);
    let found = search(&graph);
    let before = graph
        .storage
        .begin_read()
        .unwrap()
        .scan_prefix(Table::Vectors, &[])
        .unwrap();
    let mut write = graph.write().unwrap();
    let mut budget = UpgradeBudget::new(usize::MAX);
    assert_eq!(write.narrow_vectors_from(None, &mut budget).unwrap(), None);
    write.commit().unwrap();
    let after = graph
        .storage
        .begin_read()
        .unwrap()
        .scan_prefix(Table::Vectors, &[])
        .unwrap();
    assert_eq!(after, before);
    assert_eq!(search(&graph), found);
}

#[test]
fn the_step_that_narrows_vectors_stops_once_its_budget_is_full() {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    write_vectors(&graph);
    store_as_format_seventeen(&graph);
    let mut cursor = None;
    let mut commits = 0;
    loop {
        let mut write = graph.write().unwrap();
        let mut budget = UpgradeBudget::new(DIMENSION * 4 * 10);
        let next = write
            .narrow_vectors_from(cursor.as_deref(), &mut budget)
            .unwrap();
        write.commit().unwrap();
        commits += 1;
        match next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert!(commits > 5, "{commits} commits");
    assert_eq!(stored_lengths(&graph), expected_lengths());
}

#[test]
fn a_search_over_alternating_widths_scores_full_batches_of_each() {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    let mut write = graph.write().unwrap();
    write
        .create_vector_index(
            "mixed",
            IndexTarget::Label("Doc"),
            "v",
            2,
            VectorMetric::DotProduct,
        )
        .unwrap();
    let label = write.intern_token("Doc").unwrap();
    let v = write.intern_token("v").unwrap();
    for element in 0..40 {
        let second = if element % 2 == 0 { 0.5 } else { 0.1 };
        write
            .create_node(NodeRecord {
                labels: [label].into(),
                properties: Properties::from([(
                    v,
                    PropertyValue::List(vec![
                        PropertyValue::Float(f64::from(element)),
                        PropertyValue::Float(second),
                    ]),
                )]),
            })
            .unwrap();
    }
    write.commit().unwrap();
    let read = graph.read().unwrap();
    SCORED_BATCHES.set(0);
    let found = read
        .vector_search("mixed", ElementKind::Node, &[1.0, 1.0], 3)
        .unwrap();
    assert_eq!(SCORED_BATCHES.get(), 10);
    assert_eq!(
        found.iter().map(|(_, score)| *score).collect::<Vec<_>>(),
        [39.1, 38.5, 37.1]
    );
}
