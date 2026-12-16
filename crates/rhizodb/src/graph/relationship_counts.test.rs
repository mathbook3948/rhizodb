use super::*;
use crate::engine::sim_fs::SimFs;
use crate::graph::check::IntegrityViolation;
use crate::storage::Storage;
use crate::storage::test_engine;
use crate::storage::test_engine::TestStorage;

const NODES: u64 = 50;

fn write_relationships(graph: &Graph<TestStorage>) -> Vec<(Token<RelationshipType>, u64)> {
    let mut write = graph.write().unwrap();
    let types: Vec<Token<RelationshipType>> = ["A", "B", "C"]
        .into_iter()
        .map(|name| write.intern_token(name).unwrap())
        .collect();
    let nodes: Vec<NodeId> = (0..NODES)
        .map(|_| write.create_node(NodeRecord::default()).unwrap())
        .collect();
    let mut created = Vec::new();
    for at in 0..600u64 {
        let rel_type = types[(at % 7 % 3) as usize];
        let record = RelationshipRecord {
            rel_type,
            source: nodes[(at % NODES) as usize],
            target: nodes[(at * 13 % NODES) as usize],
            properties: Properties::new(),
        };
        created.push((write.create_relationship(&record).unwrap(), rel_type));
    }
    write.commit().unwrap();
    let mut write = graph.write().unwrap();
    for (id, _) in created.iter().filter(|(id, _)| id.0 % 4 == 1) {
        assert!(write.remove_relationship(*id).unwrap());
    }
    write.commit().unwrap();
    types
        .iter()
        .map(|rel_type| {
            let left = created
                .iter()
                .filter(|(id, held)| held == rel_type && id.0 % 4 != 1)
                .count();
            (*rel_type, left as u64)
        })
        .collect()
}

fn counts(graph: &Graph<TestStorage>, types: &[(Token<RelationshipType>, u64)]) -> Vec<u64> {
    let read = graph.read().unwrap();
    types
        .iter()
        .map(|(rel_type, _)| read.count_relationships(Some(*rel_type)).unwrap())
        .chain([read.count_relationships(None).unwrap()])
        .collect()
}

fn expected(types: &[(Token<RelationshipType>, u64)]) -> Vec<u64> {
    types
        .iter()
        .map(|(_, count)| *count)
        .chain([types.iter().map(|(_, count)| count).sum()])
        .collect()
}

fn stored_counts(graph: &Graph<TestStorage>) -> Vec<(Vec<u8>, Vec<u8>)> {
    graph
        .storage()
        .begin_read()
        .unwrap()
        .scan_prefix(Table::Metadata, keys::RELATIONSHIP_COUNT_PREFIX)
        .unwrap()
}

fn store_as_format_twenty(graph: &Graph<TestStorage>) {
    let mut write = graph.storage().begin_write().unwrap();
    for (key, _) in stored_counts(graph) {
        write.delete(Table::Metadata, &key).unwrap();
    }
    write
        .put(
            Table::Metadata,
            keys::FORMAT_VERSION_KEY,
            &20u32.to_be_bytes(),
        )
        .unwrap();
    write.commit().unwrap();
}

#[test]
fn a_commit_keeps_how_many_relationships_each_type_has() {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    let types = write_relationships(&graph);
    assert_eq!(counts(&graph, &types), expected(&types));
    assert_eq!(stored_counts(&graph).len(), 3);
    assert_eq!(graph.read().unwrap().check_integrity().unwrap(), vec![]);
}

#[test]
fn a_transaction_counts_its_own_changes_and_a_rollback_drops_them() {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    let types = write_relationships(&graph);
    let (a, left) = types[0];
    let mut write = graph.write().unwrap();
    let node = write.create_node(NodeRecord::default()).unwrap();
    for _ in 0..4 {
        write
            .create_relationship(&RelationshipRecord {
                rel_type: a,
                source: node,
                target: node,
                properties: Properties::new(),
            })
            .unwrap();
    }
    assert_eq!(write.count_relationships(Some(a)).unwrap(), left + 4);
    assert_eq!(write.check_integrity().unwrap(), vec![]);
    write.rollback().unwrap();
    assert_eq!(counts(&graph, &types), expected(&types));
}

#[test]
fn a_type_left_without_relationships_keeps_no_count() {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    let types = write_relationships(&graph);
    let (b, _) = types[1];
    let read = graph.read().unwrap();
    let ids: Vec<RelationshipId> = (0..600)
        .map(RelationshipId)
        .filter(|id| {
            read.relationship(*id)
                .unwrap()
                .is_some_and(|record| record.rel_type == b)
        })
        .collect();
    drop(read);
    let mut write = graph.write().unwrap();
    for id in ids {
        write.remove_relationship(id).unwrap();
    }
    write.commit().unwrap();
    assert_eq!(
        graph.read().unwrap().count_relationships(Some(b)).unwrap(),
        0
    );
    assert_eq!(stored_counts(&graph).len(), 2);
    assert_eq!(graph.read().unwrap().check_integrity().unwrap(), vec![]);
}

#[test]
fn an_upgrade_from_format_twenty_counts_the_relationships_of_each_type() {
    let fs = SimFs::new();
    let graph = Graph::open(test_engine::on_sim(&fs).unwrap()).unwrap();
    let types = write_relationships(&graph);
    store_as_format_twenty(&graph);
    assert!(stored_counts(&graph).is_empty());
    drop(graph);
    let graph = Graph::open(test_engine::on_sim(&fs).unwrap()).unwrap();
    assert_eq!(counts(&graph, &types), expected(&types));
    assert_eq!(graph.read().unwrap().check_integrity().unwrap(), vec![]);
    let stored = graph
        .storage()
        .begin_read()
        .unwrap()
        .get(Table::Metadata, keys::FORMAT_VERSION_KEY)
        .unwrap();
    assert_eq!(stored, Some(FORMAT_VERSION.to_be_bytes().to_vec()));
}

#[test]
fn the_step_that_counts_relationships_adds_up_across_commits() {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    let types = write_relationships(&graph);
    store_as_format_twenty(&graph);
    let mut cursor = None;
    let mut commits = 0;
    loop {
        let mut write = graph.write().unwrap();
        let mut budget = UpgradeBudget::new(64);
        let next = write
            .count_relationships_from(cursor.as_deref(), &mut budget)
            .unwrap();
        write.commit().unwrap();
        commits += 1;
        match next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert!(commits > 5, "{commits} commits");
    assert_eq!(counts(&graph, &types), expected(&types));
}

#[test]
fn the_step_that_counts_relationships_restarts_from_its_beginning_without_change() {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    let types = write_relationships(&graph);
    let before = stored_counts(&graph);
    let mut write = graph.write().unwrap();
    let mut budget = UpgradeBudget::new(usize::MAX);
    assert_eq!(
        write.count_relationships_from(None, &mut budget).unwrap(),
        None
    );
    write.commit().unwrap();
    assert_eq!(stored_counts(&graph), before);
    assert_eq!(counts(&graph, &types), expected(&types));
}

fn violations_after(
    edit: impl FnOnce(&mut <TestStorage as Storage>::Write<'_>),
) -> Vec<IntegrityViolation> {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    write_relationships(&graph);
    let mut write = graph.storage().begin_write().unwrap();
    edit(&mut write);
    write.commit().unwrap();
    graph.read().unwrap().check_integrity().unwrap()
}

#[test]
fn the_check_reports_a_count_that_does_not_match_the_relationships() {
    let a = keys::relationship_count_key(0);
    let wrong = violations_after(|write| {
        write.put(Table::Metadata, &a, &7u64.to_be_bytes()).unwrap();
    });
    assert!(
        matches!(
            wrong.as_slice(),
            [IntegrityViolation::RelationshipCount { rel_type: 0, stored: 7, actual }] if *actual != 7
        ),
        "{wrong:?}"
    );
    let missing = violations_after(|write| write.delete(Table::Metadata, &a).unwrap());
    assert!(
        matches!(
            missing.as_slice(),
            [IntegrityViolation::RelationshipCount {
                rel_type: 0,
                stored: 0,
                ..
            }]
        ),
        "{missing:?}"
    );
    let unknown = keys::relationship_count_key(9);
    let zero = violations_after(|write| {
        write
            .put(Table::Metadata, &unknown, &0u64.to_be_bytes())
            .unwrap();
    });
    assert_eq!(
        zero,
        [IntegrityViolation::RelationshipCount {
            rel_type: 9,
            stored: 0,
            actual: 0,
        }]
    );
    let undecodable = violations_after(|write| {
        write.put(Table::Metadata, &a, &[1, 2, 3]).unwrap();
    });
    assert!(
        undecodable.contains(&IntegrityViolation::Undecodable {
            table: Table::Metadata,
            key: a.to_vec(),
        }),
        "{undecodable:?}"
    );
}
