use super::*;
use crate::Database;
use crate::ErrorKind;
use crate::Parameters;

fn database_with_relationships() -> Database {
    let db = Database::in_memory().unwrap();
    db.execute(
        "UNWIND range(0, 99) AS i CREATE (:Item {i: i})-[:R {k: i * 1000, s: 'text ' + toString(i)}]->(:Item {i: i + 100})",
        &Parameters::new(),
    )
    .unwrap();
    db
}

fn stored_chunks(db: &Database) -> Vec<(Vec<u8>, Vec<u8>)> {
    db.graph
        .storage()
        .begin_read()
        .unwrap()
        .scan_prefix(Table::RelationshipChunks, &[])
        .unwrap()
}

fn store_chunk(db: &Database, key: &[u8], value: &[u8]) {
    let mut write = db.graph.storage().begin_write().unwrap();
    write.put(Table::RelationshipChunks, key, value).unwrap();
    write.commit().unwrap();
}

fn decoded(key: &[u8], bytes: &[u8]) -> Option<Vec<RelationshipRecord>> {
    ChunkRef::parse(key, bytes)
        .ok()?
        .entries()
        .map(|entry| RelationshipRecord::decode(&entry.ok()?.1).ok())
        .collect()
}

fn silent_damage(key: &[u8], value: &[u8]) -> Vec<u8> {
    let before = decoded(key, value).unwrap();
    (0..value.len())
        .rev()
        .map(|at| {
            let mut damaged = value.to_vec();
            damaged[at] ^= 1;
            damaged
        })
        .find(|damaged| {
            decoded(key, &relationships::with_checksum(key, damaged.clone()))
                .is_some_and(|after| after != before)
        })
        .expect("some damage of one byte decodes as other records")
}

fn kind_of(db: &Database, query: &str) -> Option<ErrorKind> {
    db.execute(query, &Parameters::new())
        .err()
        .map(|error| error.kind())
}

#[test]
fn a_damaged_relationship_chunk_fails_every_read_and_write_and_the_check_as_corrupt_data() {
    let db = database_with_relationships();
    db.check().unwrap();
    let (key, value) = stored_chunks(&db).remove(0);
    let damaged = silent_damage(&key, &value);
    store_chunk(&db, &key, &damaged);

    let corrupt = Some(ErrorKind::CorruptData);
    assert_eq!(kind_of(&db, "MATCH ()-[r:R]->() RETURN r.k"), corrupt);
    assert_eq!(kind_of(&db, "MATCH ()-[r:R]->() RETURN r"), corrupt);
    assert_eq!(kind_of(&db, "MATCH ()-[r:R]->() RETURN sum(r.k)"), corrupt);
    assert_eq!(
        kind_of(&db, "MATCH (:Item)-[r:R]->() RETURN count(*)"),
        corrupt
    );
    assert_eq!(
        kind_of(&db, "MATCH (:Item {i: 0})-[r]->() RETURN r.k, r.s"),
        corrupt
    );
    assert_eq!(
        kind_of(&db, "MATCH (:Item {i: 1})-[r]->() SET r.k = 1"),
        corrupt
    );
    assert_eq!(db.check().unwrap_err().kind(), ErrorKind::CorruptData);
    assert_eq!(
        kind_of(&db, "MATCH (:Item {i: 99})-[r]->() RETURN r.k"),
        None,
        "a chunk past the damaged one still reads"
    );

    store_chunk(&db, &key, &value);
    db.check().unwrap();
    assert_eq!(
        db.execute(
            "MATCH (:Item {i: 3})-[r]->() RETURN r.k",
            &Parameters::new()
        )
        .unwrap()
        .rows(),
        [vec![crate::Value::Integer(3000)]]
    );
}

#[test]
fn a_relationship_chunk_stored_under_another_chunks_key_fails_the_check() {
    let db = database_with_relationships();
    let chunks = stored_chunks(&db);
    assert!(chunks.len() > 2);
    store_chunk(&db, &chunks[0].0, &chunks[1].1);

    assert_eq!(db.check().unwrap_err().kind(), ErrorKind::CorruptData);
    assert_eq!(
        kind_of(&db, "MATCH (:Item {i: 0})-[r]->() RETURN r.k"),
        Some(ErrorKind::CorruptData)
    );
}

#[test]
fn a_relationship_chunk_without_its_checksum_fails_as_corrupt_data_in_the_current_format() {
    let db = database_with_relationships();
    let (key, value) = stored_chunks(&db).remove(0);
    store_chunk(
        &db,
        &key,
        &relationships::unsealed(&key, &relationships::stored_records(&key, &value)),
    );

    assert_eq!(db.check().unwrap_err().kind(), ErrorKind::CorruptData);
    assert_eq!(
        kind_of(&db, "MATCH ()-[r:R]->() RETURN r.k"),
        Some(ErrorKind::CorruptData)
    );
}

#[test]
fn a_damaged_chunk_or_a_stray_key_fails_a_split_scan_as_it_fails_one_thread() {
    let open = |threads| {
        let db = crate::OpenOptions::new()
            .threads(threads)
            .parallel_threshold(2)
            .in_memory()
            .unwrap();
        db.execute(
            "UNWIND range(0, 199) AS i CREATE (:Item {i: i})-[:R {k: i}]->(:Item {i: i + 200})",
            &Parameters::new(),
        )
        .unwrap();
        db
    };
    let (serial, split) = (open(1), open(4));
    let outcome = |db: &Database, query: &str| match db.execute(query, &Parameters::new()) {
        Ok(result) => format!("{:?}", result.rows()),
        Err(error) => format!("error {:?}: {error}", error.kind()),
    };
    let queries = [
        "MATCH ()-[r:R]->() RETURN count(*), sum(r.k)",
        "MATCH (:Item)-[r:R]->(:Item) RETURN min(r.k), max(r.k)",
    ];
    for query in queries {
        assert_eq!(outcome(&serial, query), outcome(&split, query));
    }
    let chunks = stored_chunks(&serial);
    let (key, value) = &chunks[3];
    let damaged = silent_damage(key, value);
    for (stored, bytes) in [
        (key.clone(), damaged),
        (vec![0xff; 9], b"stray".to_vec()),
        (vec![0, 0, 0], b"stray".to_vec()),
    ] {
        for db in [&serial, &split] {
            store_chunk(db, &stored, &bytes);
        }
        for query in queries {
            let alone = outcome(&serial, query);
            assert!(alone.starts_with("error"), "{alone}");
            assert_eq!(alone, outcome(&split, query), "{query} over {stored:?}");
        }
        for db in [&serial, &split] {
            let mut write = db.graph.storage().begin_write().unwrap();
            match &stored == key {
                true => write.put(Table::RelationshipChunks, key, value).unwrap(),
                false => write.delete(Table::RelationshipChunks, &stored).unwrap(),
            }
            write.commit().unwrap();
        }
    }
}

#[test]
fn deletes_that_empty_some_chunks_and_thin_others_leave_the_rest_and_pass_the_check() {
    let db = database_with_relationships();
    db.execute(
        "MATCH (a:Item)-[r:R]->() WHERE a.i < 32 OR a.i % 3 = 0 DELETE r",
        &Parameters::new(),
    )
    .unwrap();
    db.execute(
        "MATCH (a:Item {i: 40})-[r:R]->() SET r.k = -1",
        &Parameters::new(),
    )
    .unwrap();
    db.check().unwrap();
    let left = db
        .execute(
            "MATCH (a:Item)-[r:R]->(b:Item) RETURN a.i, r.k, r.s, b.i ORDER BY a.i",
            &Parameters::new(),
        )
        .unwrap();
    let expected: Vec<i64> = (0..100).filter(|i| *i >= 32 && i % 3 != 0).collect();
    assert_eq!(left.rows().len(), expected.len());
    for (row, i) in left.rows().iter().zip(&expected) {
        let k = if *i == 40 { -1 } else { i * 1000 };
        assert_eq!(
            row,
            &vec![
                crate::Value::Integer(*i),
                crate::Value::Integer(k),
                crate::Value::String(format!("text {i}")),
                crate::Value::Integer(i + 100),
            ]
        );
    }
}

#[test]
fn the_check_of_one_process_reads_a_chunk_another_process_damaged_after_it_last_read() {
    use std::sync::Arc;

    use crate::engine::any_fs::AnyFs;
    use crate::engine::sim_fs::SimFs;
    use crate::engine::store::CheckpointMode;
    use crate::engine::store::Engine;
    use crate::engine::store::EngineOptions;

    let fs = SimFs::new();
    let open = || {
        let options = EngineOptions {
            checkpoint: CheckpointMode::Inline,
            ..EngineOptions::default()
        };
        let engine =
            Engine::open_shared(Arc::new(AnyFs::Sim(fs.clone())), "graph.rhizodb", options)
                .unwrap();
        Database::from_parts(
            crate::database::graph_on(engine, false).unwrap(),
            crate::query::Statements::default(),
        )
    };
    let first = open();
    let second = open();
    let held = first.graph.storage().hold_catch_up();
    second
        .execute(
            "UNWIND range(0, 99) AS i CREATE (:Item {i: i})-[:R {k: i}]->(:Item {i: i + 100})",
            &Parameters::new(),
        )
        .unwrap();
    let (key, value) = stored_chunks(&second).remove(0);
    store_chunk(&second, &key, &silent_damage(&key, &value));
    assert!(first.graph.storage().is_behind());
    drop(held);

    assert_eq!(first.check().unwrap_err().kind(), ErrorKind::CorruptData);
}
