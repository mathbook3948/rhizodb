use proptest::prelude::*;

use super::Position;
use super::ReplicationFailure;
use crate::engine::error::EngineError;
use crate::engine::error::Failure;
use crate::engine::error::Refusal;
use crate::error::Error;
use crate::error::ErrorKind;
use crate::graph::GraphError;
use crate::storage::StorageError;

proptest! {
    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_position_reads_back_from_its_bytes(
        term in 1u64..,
        writer_id in proptest::collection::vec(any::<u8>(), 1..=64),
        lsn in any::<u64>(),
    ) {
        let position = Position::new(term, &writer_id, lsn).map_err(|error| TestCaseError::fail(error.to_string()))?;
        let read = Position::from_bytes(&position.to_bytes()).map_err(|error| TestCaseError::fail(error.to_string()))?;
        prop_assert_eq!(read, position);
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn arbitrary_bytes_fail_as_corrupt_data_or_read_back_the_same(bytes in proptest::collection::vec(any::<u8>(), 0..100)) {
        match Position::from_bytes(&bytes) {
            Ok(position) => prop_assert_eq!(position.to_bytes(), bytes),
            Err(error) => prop_assert_eq!(error.kind(), ErrorKind::CorruptData),
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(crate::test_scale::cases(48)))]

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn damaged_changes_fail_without_a_panic(edits in proptest::collection::vec(any::<u8>(), 0..64)) {
        super::apply_changes_for_fuzzing(&edits).map_err(TestCaseError::fail)?;
    }
}

#[test]
fn only_term_zero_has_no_writer_id() {
    assert!(Position::new(0, b"", 7).is_ok());
    for (term, writer_id) in [(0, &b"a"[..]), (1, b""), (1, &[0; 65])] {
        let error = Position::new(term, writer_id, 1).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidArgumentValue);
    }
}

mod crash {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::Position;
    use crate::database::Database;
    use crate::engine::any_fs::AnyFs;
    use crate::engine::sim_fs::Crash;
    use crate::engine::sim_fs::Failure;
    use crate::engine::sim_fs::SimFs;
    use crate::engine::store::CheckpointMode;
    use crate::engine::store::Engine;
    use crate::engine::store::EngineOptions;
    use crate::error::ErrorKind;
    use crate::graph::IndexTarget;
    use crate::query::Statements;
    use crate::replication::Changes;
    use crate::replication::Role;
    use crate::result::Parameters;
    use crate::result::Value;
    use crate::test_scale;

    const NAME: &str = "replica.rhizodb";

    fn options() -> EngineOptions {
        EngineOptions {
            segment_target: 4096,
            memtable_limit: 4_000,
            wal_limit: 12_000,
            checkpoint: CheckpointMode::Inline,
            cache_bytes: 64 * crate::engine::layout::BLOCK,
            reclaim_slack: 64 << 10,
            stage_floor: 8,
            ..EngineOptions::default()
        }
    }

    pub(super) fn open_replica(fs: &SimFs) -> Result<Database, crate::Error> {
        let engine = Engine::open(Arc::new(AnyFs::Sim(fs.clone())), NAME, options())
            .map_err(crate::storage::StorageError::from)?;
        Ok(Database::from_parts(
            crate::database::graph_on(engine, true)?,
            Statements::default(),
        ))
    }

    fn parameters(p: i64) -> Parameters {
        Parameters::from([("p".to_owned(), Value::Integer(p))])
    }

    fn export(db: &Database) -> Vec<u8> {
        let mut out = Vec::new();
        db.export(&mut out).unwrap();
        out
    }

    /// A writer that ran a workload of writes and index changes, with the export it held at
    /// each position it passed.
    pub(super) fn written() -> (Database, HashMap<Position, Vec<u8>>) {
        let writer = Database::in_memory().unwrap();
        let mut seen = HashMap::new();
        seen.insert(Position::start(), export(&Database::in_memory().unwrap()));
        let mut note = |db: &Database| {
            seen.insert(db.position(), export(db));
        };
        note(&writer);
        writer.promote(1, b"first").unwrap();
        note(&writer);
        writer
            .create_property_index("by_k", IndexTarget::Label("Item"), "k")
            .unwrap();
        note(&writer);
        for p in 0..6 {
            writer
                .execute(
                    "UNWIND range($p * 10, $p * 10 + 9) AS i \
                     INSERT (:Item {k: i, text: 'word ' + toString(i)})-[:R {w: i}]->(:Other)",
                    &parameters(p),
                )
                .unwrap();
            note(&writer);
            if p == 2 {
                writer
                    .create_keyword_index("text", IndexTarget::Label("Item"), &["text"])
                    .unwrap();
                note(&writer);
            }
            if p == 4 {
                writer.demote(std::time::Duration::from_secs(5)).unwrap();
                note(&writer);
                writer.promote(2, b"second").unwrap();
                note(&writer);
            }
            writer
                .execute(
                    "MATCH (n:Item) WHERE n.k % 3 = $p % 3 SET n.text = 'graph', n.tag = $p",
                    &parameters(p),
                )
                .unwrap();
            note(&writer);
        }
        writer
            .execute(
                "MATCH (n:Item) WHERE n.k % 4 = 0 DETACH DELETE n",
                &Parameters::new(),
            )
            .unwrap();
        note(&writer);
        writer.drop_index("text").unwrap();
        note(&writer);
        (writer, seen)
    }

    fn batches(writer: &Database) -> Vec<Changes> {
        let mut position = Position::start();
        let mut batches = Vec::new();
        loop {
            let changes = writer.changes_since(&position, 2048).unwrap();
            if changes.is_empty() {
                return batches;
            }
            position = changes.last().clone();
            batches.push(changes);
        }
    }

    fn apply_all(db: &Database, batches: &[Changes]) -> Result<(), crate::Error> {
        for changes in batches {
            db.apply(changes)?;
        }
        Ok(())
    }

    fn integrity(db: &Database) {
        db.check().unwrap();
        if db.position().lsn() == 0 {
            return;
        }
        let violations = db
            .graph
            .read()
            .and_then(|read| read.check_integrity())
            .unwrap();
        assert!(violations.is_empty(), "{violations:?}");
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_crash_at_any_write_of_apply_leaves_a_position_the_writer_passed() {
        let (writer, seen) = written();
        let batches = batches(&writer);
        let fs = SimFs::new();
        let replica = open_replica(&fs).unwrap();
        let before = fs.operations();
        apply_all(&replica, &batches).unwrap();
        let operations = fs.operations() - before;
        assert_eq!(replica.position(), writer.position());
        assert_eq!(export(&replica), export(&writer));
        drop(replica);
        let step = (operations / u64::from(test_scale::cases(60))).max(1);
        let mut crashes = 0;
        for failing in (0..operations).step_by(step as usize) {
            let fs = SimFs::new();
            let replica = open_replica(&fs).unwrap();
            fs.fail_after(failing, Failure::FromThenOn);
            if let Err(error) = apply_all(&replica, &batches) {
                assert!(
                    matches!(error.kind(), ErrorKind::Storage | ErrorKind::CorruptData),
                    "{error}"
                );
            }
            drop(replica);
            for crash in [
                Crash::DropUnsynced,
                Crash::KeepUnsynced,
                Crash::Reorder { seed: failing },
                Crash::Scramble { seed: failing },
            ] {
                let recovered = fs.crash(crash);
                let replica = open_replica(&recovered).unwrap();
                let position = replica.position();
                let expected = seen
                    .get(&position)
                    .unwrap_or_else(|| panic!("{position:?} after {crash:?} at {failing}"));
                assert_eq!(&export(&replica), expected, "{crash:?} at {failing}");
                integrity(&replica);
                apply_all(&replica, &batches).unwrap();
                assert_eq!(replica.position(), writer.position());
                assert_eq!(export(&replica), export(&writer));
                drop(replica);
                let reopened = open_replica(&recovered).unwrap();
                assert_eq!(reopened.position(), writer.position());
                integrity(&reopened);
                crashes += 1;
            }
        }
        assert!(crashes > 0);
    }

    fn open_on(fs: &SimFs, replica: bool) -> Database {
        let roomy = EngineOptions {
            memtable_limit: 1 << 30,
            wal_limit: 1 << 40,
            ..options()
        };
        let engine = Engine::open(Arc::new(AnyFs::Sim(fs.clone())), NAME, roomy)
            .map_err(crate::storage::StorageError::from)
            .unwrap();
        Database::from_parts(
            crate::database::graph_on(engine, replica).unwrap(),
            Statements::default(),
        )
    }

    fn sync(from: &Database, to: &Database) -> Result<Position, crate::Error> {
        loop {
            let changes = from.changes_since(&to.position(), 1 << 14)?;
            if changes.is_empty() {
                return Ok(to.position());
            }
            to.apply(&changes)?;
        }
    }

    fn insert(db: &Database, k: i64) {
        db.execute("INSERT (:N {k: $p})", &parameters(k)).unwrap();
    }

    #[test]
    fn a_killed_writer_and_relay_keep_serving_their_lagging_replicas() {
        let writer_fs = SimFs::new();
        let relay_fs = SimFs::new();
        let writer = open_on(&writer_fs, false);
        writer.promote(1, b"w").unwrap();
        let relay = open_on(&relay_fs, true);
        let lagging = open_on(&SimFs::new(), true);
        for k in 0..20 {
            insert(&writer, k);
        }
        sync(&writer, &relay).unwrap();
        sync(&relay, &lagging).unwrap();
        for k in 20..40 {
            insert(&writer, k);
        }
        sync(&writer, &relay).unwrap();
        let writer_fs = writer_fs.crash(Crash::DropUnsynced);
        let relay_fs = relay_fs.crash(Crash::Reorder { seed: 7 });
        drop(writer);
        drop(relay);
        let writer = open_on(&writer_fs, false);
        let relay = open_on(&relay_fs, false);
        assert_eq!(writer.role(), crate::replication::Role::Fenced);
        assert_eq!(relay.role(), crate::replication::Role::Replica);
        sync(&relay, &lagging).unwrap();
        writer.promote(1, b"w").unwrap();
        insert(&writer, 40);
        sync(&writer, &lagging).unwrap();
        sync(&writer, &relay).unwrap();
        assert_eq!(lagging.position(), writer.position());
        assert_eq!(relay.position(), writer.position());
        assert_eq!(export(&lagging), export(&writer));
    }

    #[test]
    fn a_log_kept_through_a_recovery_outlives_a_header_write_and_a_second_crash() {
        let fs = SimFs::new();
        let writer = open_on(&fs, false);
        writer.promote(1, b"w").unwrap();
        for k in 0..10 {
            insert(&writer, k);
        }
        let fs = fs.crash(Crash::KeepUnsynced);
        drop(writer);
        let writer = open_on(&fs, false);
        writer.promote(1, b"w").unwrap();
        insert(&writer, 10);
        let ahead = Position::new(2, b"x", writer.position().lsn()).unwrap();
        let _ = writer.changes_since(&ahead, 1 << 20);
        assert_eq!(writer.role(), crate::replication::Role::Fenced);
        let fs = fs.crash(Crash::KeepUnsynced);
        drop(writer);
        let writer = open_on(&fs, false);
        let fresh = open_on(&SimFs::new(), true);
        assert_eq!(sync(&writer, &fresh).unwrap(), writer.position());
        assert_eq!(export(&fresh), export(&writer));
    }

    fn snapshot_bytes(db: &Database) -> Vec<u8> {
        let snapshot = db.snapshot().unwrap();
        let mut bytes = vec![0; snapshot.len() as usize];
        let mut at = 0;
        while at < bytes.len() {
            at += snapshot.read_at(at as u64, &mut bytes[at..]).unwrap();
        }
        bytes
    }

    fn install_on(fs: &SimFs, bytes: &[u8]) -> Result<Database, crate::Error> {
        let roomy = EngineOptions {
            memtable_limit: 1 << 30,
            wal_limit: 1 << 40,
            ..options()
        };
        let engine = crate::engine::snapshot::install(
            Arc::new(AnyFs::Sim(fs.clone())),
            NAME,
            bytes,
            roomy,
            false,
        )
        .map_err(crate::storage::StorageError::from)?;
        Ok(Database::from_parts(
            crate::database::graph_on(engine, true)?,
            Statements::default(),
        ))
    }

    #[test]
    fn an_install_after_a_crash_refuses_a_snapshot_older_than_a_term_only_the_log_holds() {
        let writer = open_on(&SimFs::new(), false);
        writer.promote(3, b"a").unwrap();
        insert(&writer, 1);
        writer.compact().unwrap();
        let old = snapshot_bytes(&writer);
        let target = SimFs::new();
        let replica = install_on(&target, &old).unwrap();
        let next = install_on(&SimFs::new(), &old).unwrap();
        next.promote(5, b"b").unwrap();
        insert(&next, 2);
        sync(&next, &replica).unwrap();
        assert_eq!(replica.position().term(), 5);
        let crashed = target.crash(Crash::KeepUnsynced);
        drop(replica);
        let error = install_on(&crashed, &old).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Fenced);
    }

    #[test]
    fn an_install_over_a_log_damaged_before_its_end_fails_unless_forced() {
        use crate::engine::block_file::BlockFile;
        use crate::engine::block_file::BlockSize;
        use crate::engine::block_file::FileSystem;
        let writer = open_on(&SimFs::new(), false);
        writer.promote(3, b"a").unwrap();
        insert(&writer, 1);
        writer.compact().unwrap();
        let old = snapshot_bytes(&writer);
        let target = SimFs::new();
        let replica = install_on(&target, &old).unwrap();
        let next = install_on(&SimFs::new(), &old).unwrap();
        next.promote(5, b"b").unwrap();
        for k in 2..6 {
            insert(&next, k);
        }
        sync(&next, &replica).unwrap();
        let crashed = target.crash(Crash::KeepUnsynced);
        drop(replica);
        let unit = BlockSize::new(crate::engine::layout::WAL_BLOCK).unwrap();
        let first_record = (4096 / crate::engine::layout::WAL_BLOCK) as u64;
        let mut damaged = 0;
        for name in crashed.names().unwrap() {
            if name == NAME || !name.starts_with(NAME) {
                continue;
            }
            let segment = crashed.open(&name, unit).unwrap();
            if segment.block_count().unwrap() <= first_record {
                continue;
            }
            let mut block = vec![0; crate::engine::layout::WAL_BLOCK];
            segment.read(first_record, &mut block).unwrap();
            block[30] ^= 0xFF;
            segment.write(first_record, &block).unwrap();
            segment.sync().unwrap();
            damaged += 1;
        }
        assert!(damaged > 0);
        let error = install_on(&crashed, &old).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::CorruptData);
        assert!(error.to_string().contains("force"), "{error}");
        let engine = crate::engine::snapshot::install(
            Arc::new(AnyFs::Sim(crashed.clone())),
            NAME,
            old.as_slice(),
            options(),
            true,
        )
        .unwrap();
        drop(engine);
    }

    fn while_checkpointing<T>(db: &Database, run: impl FnOnce() -> T) -> T {
        let (locked, is_locked) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                db.graph.storage().while_checkpointing(|| {
                    locked.send(()).unwrap();
                    let _ = released.recv_timeout(std::time::Duration::from_secs(2));
                });
            });
            is_locked.recv().unwrap();
            let start = std::time::Instant::now();
            let out = run();
            let waited = start.elapsed();
            let _ = release.send(());
            assert!(
                waited < std::time::Duration::from_secs(1),
                "a replication call waited {waited:?} on a checkpoint"
            );
            out
        })
    }

    #[test]
    fn positions_changes_and_applies_never_wait_on_a_checkpoint() {
        let writer = open_on(&SimFs::new(), false);
        writer.promote(1, b"w").unwrap();
        let replica = open_on(&SimFs::new(), true);
        insert(&writer, 1);
        sync(&writer, &replica).unwrap();
        insert(&writer, 2);
        let expected = writer.position();
        let changes = while_checkpointing(&writer, || {
            assert_eq!(writer.position(), expected);
            writer.changes_since(&replica.position(), 1 << 20).unwrap()
        });
        let reached = while_checkpointing(&replica, || replica.apply(&changes).unwrap());
        assert_eq!(reached, expected);
    }

    #[test]
    fn a_checkpoint_that_keeps_the_log_and_a_crash_leave_every_change_readable() {
        let fs = SimFs::new();
        let writer = open_on(&fs, false);
        writer.promote(1, b"w").unwrap();
        for k in 0..20 {
            insert(&writer, k);
        }
        writer.graph.storage().checkpoint_keeping_log().unwrap();
        let crashed = fs.crash(Crash::KeepUnsynced);
        drop(writer);
        let writer = open_on(&crashed, false);
        let fresh = open_on(&SimFs::new(), true);
        assert_eq!(sync(&writer, &fresh).unwrap(), writer.position());
        assert_eq!(export(&fresh), export(&writer));
    }

    #[test]
    fn the_checkpoint_of_an_upgrade_keeps_the_log_for_replicas_behind_it() {
        use crate::storage::Storage;
        use crate::storage::Table;
        use crate::storage::WriteTransaction;
        let fs = SimFs::new();
        let writer = open_on(&fs, false);
        for k in 0..20 {
            insert(&writer, k);
        }
        let mut write = writer.graph.storage().begin_write().unwrap();
        write
            .put(Table::Metadata, b"format_version", &13u32.to_be_bytes())
            .unwrap();
        write.commit().unwrap();
        let crashed = fs.crash(Crash::KeepUnsynced);
        drop(writer);
        let writer = open_on(&crashed, false);
        assert_eq!(writer.role(), crate::replication::Role::Writer);
        let fresh = open_on(&SimFs::new(), true);
        assert_eq!(sync(&writer, &fresh).unwrap(), writer.position());
        assert_eq!(export(&fresh), export(&writer));
    }

    fn stepped_aside_writer() -> (SimFs, Database, Database) {
        let fs = SimFs::new();
        let old = open_on(&fs, false);
        old.promote(1, b"old").unwrap();
        insert(&old, 1);
        let next = open_on(&SimFs::new(), true);
        sync(&old, &next).unwrap();
        next.promote(2, b"next").unwrap();
        insert(&next, 2);
        old.acknowledge(b"next", &next.position()).unwrap();
        old.demote(std::time::Duration::from_secs(1)).unwrap();
        assert_eq!(old.role(), Role::Replica);
        (fs, old, next)
    }

    fn heard_of(term: u64) -> Position {
        let other = open_on(&SimFs::new(), false);
        other.promote(term, b"later").unwrap();
        other.position()
    }

    #[test]
    fn a_writer_that_stepped_aside_reopens_as_a_replica_before_it_applies_anything() {
        let (fs, old, _next) = stepped_aside_writer();
        let crashed = fs.crash(Crash::KeepUnsynced);
        drop(old);
        let reopened = open_on(&crashed, false);
        assert_eq!(reopened.role(), Role::Replica);
        assert_eq!(reopened.history().entries().last().unwrap().term(), 1);
    }

    #[test]
    fn a_promotion_of_a_writer_that_stepped_aside_clears_its_mark_for_good() {
        let (fs, old, next) = stepped_aside_writer();
        sync(&next, &old).unwrap();
        old.promote(3, b"old").unwrap();
        old.acknowledge(b"later", &heard_of(4)).unwrap();
        let crashed = fs.crash(Crash::KeepUnsynced);
        drop(old);
        assert_eq!(open_on(&crashed, false).role(), Role::Fenced);
    }

    #[test]
    fn a_promotion_cut_off_before_it_clears_the_mark_leaves_a_fenced_writer_it_finishes() {
        let (base, old, next) = stepped_aside_writer();
        sync(&next, &old).unwrap();
        drop(old);
        let probe = base.crash(Crash::KeepUnsynced);
        let old = open_on(&probe, false);
        let before = probe.operations();
        old.promote(3, b"old").unwrap();
        let operations = probe.operations() - before;
        drop(old);
        let mut cut_off = 0;
        for failing in 0..operations {
            let fs = base.crash(Crash::KeepUnsynced);
            let old = open_on(&fs, false);
            fs.fail_after(failing, Failure::FromThenOn);
            drop(old.promote(3, b"old"));
            let recovered = fs.crash(Crash::DropUnsynced);
            drop(old);
            let old = open_on(&recovered, false);
            let began = old.history().entries().last().unwrap().term() == 3;
            let marked = old.graph.storage().header().replication.replica;
            if !(began && marked) {
                continue;
            }
            cut_off += 1;
            assert_eq!(old.role(), Role::Fenced, "{failing}");
            old.promote(3, b"old").unwrap();
            assert_eq!(old.role(), Role::Writer, "{failing}");
            old.acknowledge(b"later", &heard_of(4)).unwrap();
            let crashed = recovered.crash(Crash::KeepUnsynced);
            drop(old);
            assert_eq!(open_on(&crashed, false).role(), Role::Fenced, "{failing}");
        }
        assert!(cut_off > 0);
    }

    #[test]
    fn a_stale_writers_tail_relayed_to_a_replica_diverges_from_the_new_lineage() {
        let old = open_on(&SimFs::new(), false);
        old.promote(5, b"a").unwrap();
        insert(&old, 1);
        let next = open_on(&SimFs::new(), true);
        let follower = open_on(&SimFs::new(), true);
        sync(&old, &next).unwrap();
        sync(&old, &follower).unwrap();
        next.promote(6, b"x").unwrap();
        insert(&next, 2);
        for k in 3..8 {
            insert(&old, k);
        }
        sync(&old, &follower).unwrap();
        let error = next
            .changes_since(&follower.position(), 1 << 20)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Diverged);
        let fresh = open_on(&SimFs::new(), true);
        sync(&next, &fresh).unwrap();
        let stale = old.changes_since(&Position::start(), 1 << 20);
        if let Ok(stale) = stale {
            assert!(matches!(
                fresh.apply(&stale).unwrap_err().kind(),
                ErrorKind::Fenced | ErrorKind::Diverged
            ));
        }
    }

    #[test]
    fn a_rolled_back_copy_that_reuses_its_epoch_is_told_apart_by_the_chain() {
        let fs = SimFs::new();
        let writer = open_on(&fs, false);
        writer.promote(3, b"w").unwrap();
        insert(&writer, 1);
        let copy_fs = fs.crash(Crash::KeepUnsynced);
        insert(&writer, 2);
        insert(&writer, 3);
        let replica = open_on(&SimFs::new(), true);
        sync(&writer, &replica).unwrap();
        let copy = open_on(&copy_fs, false);
        copy.promote(3, b"w").unwrap();
        insert(&copy, 20);
        insert(&copy, 30);
        assert_eq!(copy.position().lsn(), writer.position().lsn());
        assert_ne!(copy.position(), writer.position());
        let error = copy
            .changes_since(&replica.position(), 1 << 20)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Diverged);
        let behind = open_on(&SimFs::new(), true);
        sync(&copy, &behind).unwrap();
        let error = sync(&writer, &behind).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Diverged);
    }

    #[test]
    fn a_replica_refuses_a_graph_format_newer_than_it_reads_and_keeps_the_changes_before_it() {
        use crate::storage::Storage;
        use crate::storage::Table;
        use crate::storage::WriteTransaction;
        let writer = open_on(&SimFs::new(), false);
        writer.promote(1, b"w").unwrap();
        insert(&writer, 1);
        let replica = open_on(&SimFs::new(), true);
        sync(&writer, &replica).unwrap();
        insert(&writer, 2);
        let before_newer = writer.position();
        let mut write = writer.graph.storage().begin_write().unwrap();
        write
            .put(Table::Metadata, b"format_version", &99u32.to_be_bytes())
            .unwrap();
        write.commit().unwrap();
        insert(&writer, 3);
        let changes = writer.changes_since(&replica.position(), 1 << 20).unwrap();
        let error = replica.apply(&changes).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnsupportedFormatVersion);
        assert_eq!(replica.position(), before_newer);
        let rows = replica
            .execute("MATCH (n:N) RETURN count(n)", &Parameters::new())
            .unwrap();
        assert_eq!(rows.rows(), [vec![Value::Integer(2)]]);
        integrity(&replica);
    }

    fn rejoin(old: &Database, next: &Database) -> Result<(), crate::Error> {
        old.acknowledge(b"next", &next.position())?;
        old.demote(std::time::Duration::from_secs(1))?;
        sync(next, old)?;
        old.promote(3, b"old").map(|_| ())
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_crash_at_any_write_of_a_rejoin_leaves_a_writer_that_rejoins_or_has_rejoined() {
        let base = SimFs::new();
        let old = open_on(&base, false);
        old.promote(1, b"old").unwrap();
        for k in 0..5 {
            insert(&old, k);
        }
        let next = open_on(&SimFs::new(), true);
        sync(&old, &next).unwrap();
        drop(old);
        next.promote(2, b"next").unwrap();
        for k in 5..8 {
            insert(&next, k);
        }
        let probe = base.crash(Crash::KeepUnsynced);
        let old = open_on(&probe, false);
        let before = probe.operations();
        rejoin(&old, &next).unwrap();
        let operations = probe.operations() - before;
        drop(old);
        for failing in 0..operations {
            for crash in [Crash::DropUnsynced, Crash::Scramble { seed: failing }] {
                let fs = base.crash(Crash::KeepUnsynced);
                let old = open_on(&fs, false);
                fs.fail_after(failing, Failure::FromThenOn);
                drop(rejoin(&old, &next));
                let recovered = fs.crash(crash);
                drop(old);
                let old = open_on(&recovered, false);
                let newest = old.history().entries().last().map(|entry| entry.term());
                let role = old.role();
                match newest {
                    Some(1) => assert!(
                        matches!(role, Role::Fenced | Role::Replica),
                        "{role:?} at {failing}"
                    ),
                    Some(2) => assert_eq!(role, Role::Replica, "{failing}"),
                    Some(3) => assert_eq!(role, Role::Fenced, "{failing}"),
                    other => panic!("{other:?} at {failing}"),
                }
                if newest != Some(3) {
                    if role == Role::Fenced {
                        old.acknowledge(b"next", &next.position()).unwrap();
                        old.demote(std::time::Duration::from_secs(1)).unwrap();
                    }
                    assert_eq!(sync(&next, &old).unwrap(), next.position(), "{failing}");
                    assert_eq!(export(&old), export(&next), "{failing}");
                }
                old.promote(3, b"old").unwrap();
                assert_eq!(old.role(), Role::Writer, "{failing}");
                insert(&old, 9);
                integrity(&old);
                let terms: Vec<u64> = old
                    .history()
                    .entries()
                    .iter()
                    .map(|entry| entry.term())
                    .collect();
                assert_eq!(terms, [1, 2, 3], "{failing}");
                assert!(old.position().lsn() > next.position().lsn(), "{failing}");
            }
        }
    }

    #[test]
    fn a_demotion_on_the_thread_that_writes_fails_and_leaves_the_writer_writing() {
        let wait = std::time::Duration::from_millis(10);
        for promoted in [true, false] {
            let db = Database::in_memory().unwrap();
            if promoted {
                db.promote(5, b"q").unwrap();
            }
            let before = db.role();
            let mut open = db.begin_write().unwrap();
            open.execute("INSERT (:Q)", &Parameters::new()).unwrap();
            assert_eq!(
                db.demote(wait).unwrap_err().kind(),
                ErrorKind::WriteTransactionOnThisThread,
                "promoted: {promoted}"
            );
            open.commit().unwrap();
            assert_eq!(db.role(), before, "promoted: {promoted}");
            db.execute("INSERT (:Q)", &Parameters::new()).unwrap();
            db.create_property_index("q", IndexTarget::Label("Q"), "k")
                .unwrap();
            let counted = db
                .execute("MATCH (n:Q) RETURN count(n)", &Parameters::new())
                .unwrap();
            assert_eq!(
                counted.rows(),
                [vec![Value::Integer(2)]],
                "promoted: {promoted}"
            );
            if promoted {
                db.demote(wait).unwrap();
                assert_eq!(db.role(), Role::Replica);
            }
        }
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_crash_at_any_write_of_a_promotion_or_demotion_leaves_one_role() {
        let base = SimFs::new();
        let db = open_on(&base, false);
        db.promote(1, b"w").unwrap();
        insert(&db, 1);
        drop(db);
        let probe = base.crash(Crash::KeepUnsynced);
        let db = open_on(&probe, false);
        let before = probe.operations();
        db.promote(1, b"w").unwrap();
        db.demote(std::time::Duration::from_secs(1)).unwrap();
        db.promote(2, b"w").unwrap();
        let operations = probe.operations() - before;
        drop(db);
        for failing in 0..operations {
            for crash in [Crash::DropUnsynced, Crash::Scramble { seed: failing }] {
                let fs = base.crash(Crash::KeepUnsynced);
                let db = open_on(&fs, false);
                fs.fail_after(failing, Failure::FromThenOn);
                let outcome = db
                    .promote(1, b"w")
                    .and_then(|_| db.demote(std::time::Duration::from_secs(1)))
                    .and_then(|_| db.promote(2, b"w"));
                drop(outcome);
                let recovered = fs.crash(crash);
                drop(db);
                let db = open_on(&recovered, false);
                let history = db.history();
                let role = db.role();
                match history
                    .entries()
                    .last()
                    .map(|entry| (entry.term(), entry.end_lsn()))
                {
                    Some((1, None)) | Some((2, None)) => {
                        assert_eq!(role, crate::replication::Role::Fenced, "{failing}")
                    }
                    Some((1, Some(_))) => {
                        assert_eq!(role, crate::replication::Role::Replica, "{failing}")
                    }
                    other => panic!("{other:?} at {failing}"),
                }
                let term = history.entries().last().map_or(1, |entry| entry.term());
                db.promote(term + 1, b"w").unwrap();
                insert(&db, 9);
                integrity(&db);
            }
        }
    }

    mod pending {
        use super::*;
        use crate::engine::layout::TableId;
        use crate::engine::wal_format::Body;
        use crate::engine::wal_format::Op;
        use crate::storage::ReadTransaction;
        use crate::storage::Storage;
        use crate::storage::Table;
        use crate::storage::WriteTransaction;

        const OLDER: u32 = 13;

        fn store(db: &Database, key: &[u8], value: &[u8]) {
            let mut write = db.graph.storage().begin_write().unwrap();
            write.put(Table::Metadata, key, value).unwrap();
            write.commit().unwrap();
        }

        fn stored(db: &Database, key: &[u8]) -> Option<Vec<u8>> {
            db.graph
                .storage()
                .begin_read()
                .unwrap()
                .get(Table::Metadata, key)
                .unwrap()
        }

        fn count(db: &Database) -> Result<Vec<Vec<Value>>, crate::Error> {
            db.execute("MATCH (n:N) RETURN count(n)", &Parameters::new())
                .map(|result| result.rows().to_vec())
        }

        fn search(db: &Database) -> Vec<Vec<Value>> {
            db.execute(
            "CALL db.index.keyword.queryNodes('text', 'river', 100) YIELD node RETURN id(node) ORDER BY id(node)",
            &Parameters::new(),
        )
        .unwrap()
        .rows()
        .to_vec()
        }

        fn older_pair(keyword: bool) -> (SimFs, SimFs) {
            let writer_fs = SimFs::new();
            let replica_fs = SimFs::new();
            let writer = open_on(&writer_fs, false);
            writer.promote(1, b"w").unwrap();
            if keyword {
                writer
                    .create_keyword_index("text", IndexTarget::Label("N"), &["text"])
                    .unwrap();
            }
            for k in 0..6 {
                writer
                    .execute(
                        "INSERT (:N {k: $k, text: 'a river runs'})",
                        &Parameters::from([("k".to_owned(), Value::Integer(k))]),
                    )
                    .unwrap();
            }
            let replica = open_on(&replica_fs, true);
            sync(&writer, &replica).unwrap();
            if keyword {
                store(&writer, b"tokenizer", b"another tokenizer");
            } else {
                store(&writer, b"format_version", &OLDER.to_be_bytes());
            }
            sync(&writer, &replica).unwrap();
            (writer_fs, replica_fs)
        }

        #[test]
        fn a_replica_of_an_older_format_waits_for_its_writers_upgrade_and_then_serves_reads() {
            let (writer_fs, replica_fs) = older_pair(false);
            let replica = open_on(&replica_fs, false);
            assert_eq!(replica.role(), Role::Replica);
            let error = count(&replica).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::FormatUpgradePending);
            assert!(error.to_string().contains("format 13"), "{error}");
            replica.check().unwrap();
            assert_eq!(replica.history().entries().len(), 1);
            let writer = open_on(&writer_fs, false);
            assert_eq!(writer.role(), Role::Fenced);
            assert_eq!(
                count(&writer).unwrap_err().kind(),
                ErrorKind::FormatUpgradePending
            );
            let before = replica.position();
            writer.promote(1, b"w").unwrap();
            assert_eq!(count(&writer).unwrap(), [vec![Value::Integer(6)]]);
            let upgrade = writer.changes_since(&before, 1 << 20).unwrap();
            let versions: Vec<(usize, u32)> = upgrade
                .decoded
                .records
                .iter()
                .enumerate()
                .flat_map(|(index, change)| match &change.record.body {
                    Body::Batch(ops) => ops
                        .iter()
                        .filter_map(|op| match op {
                            Op::Put { table, key, value }
                                if *table == TableId::of(Table::Metadata)
                                    && key.as_slice() == b"format_version" =>
                            {
                                Some((index, u32::from_be_bytes(value.as_slice().try_into().ok()?)))
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                    _ => Vec::new(),
                })
                .collect();
            let (last, current) = *versions.last().unwrap();
            assert_eq!(last, upgrade.decoded.records.len() - 1);
            assert_eq!(current & (1 << 31), 0);
            assert!(
                versions[..versions.len() - 1]
                    .iter()
                    .all(|(_, version)| version & (1 << 31) != 0),
                "{versions:?}"
            );
            insert(&writer, 7);
            sync(&writer, &replica).unwrap();
            assert_eq!(count(&replica).unwrap(), [vec![Value::Integer(7)]]);
            assert_eq!(export(&replica), export(&writer));
            integrity(&replica);
        }

        #[test]
        fn a_replica_of_format_fourteen_passes_the_check_while_it_waits_and_after_the_upgrade() {
            fn relationships(db: &Database) -> Result<Vec<Vec<Value>>, crate::Error> {
                db.execute(
                    "MATCH (a)-[r:R]->() RETURN a.k, r.k ORDER BY a.k",
                    &Parameters::new(),
                )
                .map(|result| result.rows().to_vec())
            }
            let writer_fs = SimFs::new();
            let writer = open_on(&writer_fs, false);
            writer.promote(1, b"w").unwrap();
            writer
                .execute(
                    "UNWIND range(0, 99) AS k INSERT (:N {k: k})-[:R {k: k * 3}]->(:M)",
                    &Parameters::new(),
                )
                .unwrap();
            let expected = relationships(&writer).unwrap();
            let replica = open_on(&SimFs::new(), true);
            sync(&writer, &replica).unwrap();
            let mut write = writer.graph.storage().begin_write().unwrap();
            crate::graph::tests::store_as_format_fourteen(&mut write);
            write.commit().unwrap();
            sync(&writer, &replica).unwrap();
            drop(writer);
            assert_eq!(
                relationships(&replica).unwrap_err().kind(),
                ErrorKind::FormatUpgradePending
            );
            replica.check().unwrap();
            let writer = open_on(&writer_fs, false);
            writer.promote(1, b"w").unwrap();
            sync(&writer, &replica).unwrap();
            assert_eq!(relationships(&replica).unwrap(), expected);
            assert_eq!(export(&replica), export(&writer));
            integrity(&replica);
            integrity(&writer);
        }

        #[test]
        fn a_new_replica_that_follows_a_writer_of_an_older_format_waits_without_a_restart() {
            let writer = open_on(&SimFs::new(), false);
            writer.promote(1, b"w").unwrap();
            insert(&writer, 1);
            store(&writer, b"format_version", &OLDER.to_be_bytes());
            insert(&writer, 2);
            let replica = open_on(&SimFs::new(), true);
            assert_eq!(count(&replica).unwrap(), [vec![Value::Integer(0)]]);
            sync(&writer, &replica).unwrap();
            assert_eq!(
                count(&replica).unwrap_err().kind(),
                ErrorKind::FormatUpgradePending
            );
            insert(&writer, 3);
            sync(&writer, &replica).unwrap();
            assert_eq!(
                count(&replica).unwrap_err().kind(),
                ErrorKind::FormatUpgradePending
            );
            store(
                &writer,
                b"format_version",
                &crate::graph::FORMAT_VERSION.to_be_bytes(),
            );
            sync(&writer, &replica).unwrap();
            assert_eq!(count(&replica).unwrap(), [vec![Value::Integer(3)]]);
        }

        fn older_changes() -> crate::replication::Changes {
            let writer = open_on(&SimFs::new(), false);
            writer.promote(1, b"w").unwrap();
            insert(&writer, 1);
            store(&writer, b"format_version", &OLDER.to_be_bytes());
            writer.changes_since(&Position::start(), 1 << 20).unwrap()
        }

        #[test]
        fn a_stale_writer_that_refuses_its_successors_upgrade_keeps_serving_reads_and_writes() {
            let stale = open_on(&SimFs::new(), false);
            stale.promote(1, b"old").unwrap();
            insert(&stale, 1);
            store(&stale, b"format_version", &OLDER.to_be_bytes());
            let next = open_on(&SimFs::new(), true);
            sync(&stale, &next).unwrap();
            let before = stale.position();
            next.promote(2, b"new").unwrap();
            let upgrade = next.changes_since(&before, 1 << 20).unwrap();
            let error = stale.apply(&upgrade).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::NotReplica);
            assert_eq!(count(&stale).unwrap(), [vec![Value::Integer(1)]]);
            insert(&stale, 2);
            assert_eq!(count(&stale).unwrap(), [vec![Value::Integer(2)]]);
        }

        #[test]
        fn a_writer_that_refuses_an_older_format_while_its_thread_writes_keeps_serving_reads() {
            let changes = older_changes();
            let writer = open_on(&SimFs::new(), false);
            writer.promote(1, b"w").unwrap();
            insert(&writer, 1);
            let open = writer.begin_write().unwrap();
            let error = writer.apply(&changes).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::WriteTransactionOnThisThread);
            drop(open);
            assert_eq!(count(&writer).unwrap(), [vec![Value::Integer(1)]]);
            insert(&writer, 2);
            assert_eq!(count(&writer).unwrap(), [vec![Value::Integer(2)]]);
        }

        fn gapped_older_changes() -> (Database, Database, crate::replication::Changes) {
            let writer = open_on(&SimFs::new(), false);
            writer.promote(1, b"w").unwrap();
            insert(&writer, 1);
            let replica = open_on(&SimFs::new(), true);
            sync(&writer, &replica).unwrap();
            insert(&writer, 2);
            let skipped = writer.position();
            store(&writer, b"format_version", &OLDER.to_be_bytes());
            let changes = writer.changes_since(&skipped, 1 << 20).unwrap();
            (writer, replica, changes)
        }

        #[test]
        fn a_replica_that_refuses_older_changes_with_a_gap_keeps_serving_reads() {
            let (_writer, replica, changes) = gapped_older_changes();
            let waited = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hooked = Arc::clone(&waited);
            replica.graph.hook_reads(Arc::new(move |point| {
                if point == 2 {
                    hooked.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }));
            let error = replica.apply(&changes).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Gap);
            assert!(
                !waited.load(std::sync::atomic::Ordering::SeqCst),
                "a refused apply made reads wait for an upgrade"
            );
            assert!(!replica.graph.upgrade_pending());
            assert_eq!(count(&replica).unwrap(), [vec![Value::Integer(1)]]);
        }

        #[test]
        fn a_replica_whose_apply_panics_before_it_publishes_an_older_format_keeps_serving_reads() {
            let writer = open_on(&SimFs::new(), false);
            writer.promote(1, b"w").unwrap();
            insert(&writer, 1);
            let replica = open_on(&SimFs::new(), true);
            sync(&writer, &replica).unwrap();
            let before = replica.position();
            store(&writer, b"format_version", &OLDER.to_be_bytes());
            let changes = writer.changes_since(&before, 1 << 20).unwrap();
            replica.graph.hook_reads(Arc::new(|point| {
                assert_ne!(
                    point, 2,
                    "the apply panics after it marks the graph pending"
                );
            }));
            let panicked =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| replica.apply(&changes)));
            assert!(panicked.is_err());
            assert!(!replica.graph.upgrade_pending());
            assert_eq!(count(&replica).unwrap(), [vec![Value::Integer(1)]]);
        }

        fn large_older_file() -> (SimFs, Vec<Vec<Value>>, Vec<u8>) {
            large_older_file_followed_by(None)
        }

        fn large_older_file_followed_by(
            follower: Option<&Database>,
        ) -> (SimFs, Vec<Vec<Value>>, Vec<u8>) {
            let fs = SimFs::new();
            let writer = open_on(&fs, false);
            writer.promote(1, b"w").unwrap();
            writer
                .create_keyword_index("text", IndexTarget::Label("N"), &["text"])
                .unwrap();
            writer
                .execute(
                    "UNWIND range(0, 2999) AS k INSERT (:N {k: k, text: 'a river runs ' + toString(k)})",
                    &Parameters::new(),
                )
                .unwrap();
            writer
                .execute(
                    "MATCH (a:N), (b:N) WHERE b.k = a.k + 1 INSERT (a)-[:NEXT {w: a.k}]->(b)",
                    &Parameters::new(),
                )
                .unwrap();
            let expected = search(&writer);
            let exported = export(&writer);
            let mut write = writer.graph.storage().begin_write().unwrap();
            crate::graph::store_as_format_eleven(&mut write);
            write
                .put(Table::Metadata, b"tokenizer", b"another tokenizer")
                .unwrap();
            write.commit().unwrap();
            if let Some(follower) = follower {
                sync(&writer, follower).unwrap();
            }
            (fs, expected, exported)
        }

        #[test]
        fn a_large_file_of_an_older_format_upgrades_in_commits_of_bounded_size() {
            let (fs, expected, exported) = large_older_file();
            let writer = open_on(&fs, false);
            let before = writer.position();
            writer.promote(1, b"w").unwrap();
            assert_eq!(search(&writer), expected);
            assert_eq!(export(&writer), exported);
            integrity(&writer);
            let upgrade = writer.changes_since(&before, usize::MAX).unwrap();
            let sizes: Vec<usize> = upgrade
                .decoded
                .records
                .iter()
                .map(|change| change.bytes.len())
                .collect();
            assert!(sizes.len() >= 8, "{sizes:?}");
            let bound = 4 * crate::graph::TEST_UPGRADE_BATCH_BYTES;
            assert!(sizes.iter().all(|size| *size <= bound), "{sizes:?}");
            assert_eq!(
                stored(&writer, b"format_version"),
                stored(&open_on(&SimFs::new(), false), b"format_version")
            );
            assert_eq!(stored(&writer, b"upgrade_progress"), None);
        }

        #[test]
        fn a_tokenizer_rebuild_of_long_texts_runs_in_commits_of_bounded_size() {
            let fs = SimFs::new();
            let writer = open_on(&fs, false);
            writer.promote(1, b"w").unwrap();
            writer
                .create_keyword_index("text", IndexTarget::Label("N"), &["text"])
                .unwrap();
            let texts = (0..300)
                .map(|k| {
                    let words: Vec<String> = (0..200).map(|i| format!("t{k}x{i}")).collect();
                    Value::String(format!("river {}", words.join(" ")))
                })
                .collect();
            writer
                .execute(
                    "UNWIND $texts AS text INSERT (:N {text: text})",
                    &Parameters::new().with("texts", Value::List(texts)),
                )
                .unwrap();
            let expected = search(&writer);
            assert_eq!(expected.len(), 100);
            store(&writer, b"tokenizer", b"another tokenizer");
            drop(writer);
            let writer = open_on(&fs, false);
            let before = writer.position();
            writer.promote(1, b"w").unwrap();
            assert_eq!(search(&writer), expected);
            integrity(&writer);
            let upgrade = writer.changes_since(&before, usize::MAX).unwrap();
            let sizes: Vec<usize> = upgrade
                .decoded
                .records
                .iter()
                .map(|change| change.bytes.len())
                .collect();
            let bound = 4 * crate::graph::TEST_UPGRADE_BATCH_BYTES;
            assert!(sizes.len() >= 8, "{sizes:?}");
            assert!(sizes.iter().all(|size| *size <= bound), "{sizes:?}");
            let postings = TableId::of(Table::KeywordPostings);
            let clearing: Vec<(usize, bool)> = upgrade
                .decoded
                .records
                .iter()
                .map(|change| match &change.record.body {
                    Body::Batch(ops) => (
                        ops.iter()
                            .filter(
                                |op| matches!(op, Op::Delete { table, .. } if *table == postings),
                            )
                            .count(),
                        ops.iter().any(|op| matches!(op, Op::DeleteRange { .. })),
                    ),
                    _ => (0, false),
                })
                .collect();
            assert!(
                clearing.iter().all(|(_, ranged)| !ranged),
                "the clear deleted a range at once"
            );
            assert!(
                clearing.iter().filter(|(deleted, _)| *deleted > 0).count() >= 2,
                "{clearing:?}"
            );
            assert_eq!(stored(&writer, b"upgrade_progress"), None);
        }

        #[test]
        fn a_replica_waits_on_a_marked_upgrade_even_when_its_format_and_tokenizer_are_current() {
            let writer = open_on(&SimFs::new(), false);
            writer.promote(1, b"w").unwrap();
            insert(&writer, 1);
            let replica_fs = SimFs::new();
            let replica = open_on(&replica_fs, true);
            sync(&writer, &replica).unwrap();
            let current = stored(&writer, b"format_version").unwrap();
            let version = u32::from_be_bytes(current.as_slice().try_into().unwrap());
            store(
                &writer,
                b"format_version",
                &(version | 1 << 31).to_be_bytes(),
            );
            sync(&writer, &replica).unwrap();
            assert_eq!(
                count(&replica).unwrap_err().kind(),
                ErrorKind::FormatUpgradePending
            );
            drop(replica);
            let replica = open_on(&replica_fs, true);
            assert_eq!(
                count(&replica).unwrap_err().kind(),
                ErrorKind::FormatUpgradePending
            );
            store(&writer, b"format_version", &current);
            sync(&writer, &replica).unwrap();
            assert_eq!(count(&replica).unwrap(), [vec![Value::Integer(1)]]);
        }

        #[test]
        fn a_replica_that_follows_a_chunked_upgrade_waits_from_its_first_commit_to_its_last() {
            let replica = open_on(&SimFs::new(), true);
            let (fs, expected, exported) = large_older_file_followed_by(Some(&replica));
            let writer = open_on(&fs, false);
            writer.promote(1, b"w").unwrap();
            let mut followed = 0;
            loop {
                let changes = writer.changes_since(&replica.position(), 1).unwrap();
                if changes.is_empty() {
                    break;
                }
                if followed == 0 {
                    let marks = changes.decoded.records.iter().any(|change| {
                        matches!(&change.record.body, Body::Batch(ops) if ops.iter().any(|op| {
                            matches!(op, Op::Put { table, key, value }
                                if *table == TableId::of(Table::Metadata)
                                    && key.as_slice() == b"format_version"
                                    && value[0] & 0x80 != 0)
                        }))
                    });
                    assert!(marks, "the first commit of the upgrade does not mark it");
                }
                replica.apply(&changes).unwrap();
                followed += 1;
                if replica.position() != writer.position() {
                    assert_eq!(
                        count(&replica).unwrap_err().kind(),
                        ErrorKind::FormatUpgradePending,
                        "commit {followed}"
                    );
                }
            }
            assert!(followed >= 8, "{followed}");
            assert_eq!(search(&replica), expected);
            assert_eq!(export(&replica), exported);
            integrity(&replica);
        }

        #[test]
        fn a_tokenizer_rebuild_reloads_a_posting_block_past_the_budget_within_its_bounds() {
            let text = |k: usize| {
                let words: Vec<String> = (0..700)
                    .map(|i| match i % 35 {
                        0 => format!("river t{k}x{i}"),
                        _ => "river".to_owned(),
                    })
                    .collect();
                Value::String(words.join(" "))
            };
            let insert = |db: &Database, texts: Vec<Value>| {
                db.execute(
                    "UNWIND $texts AS text INSERT (:N {text: text})",
                    &Parameters::new().with("texts", Value::List(texts)),
                )
                .unwrap();
            };
            let fs = SimFs::new();
            let writer = open_on(&fs, false);
            writer.promote(1, b"w").unwrap();
            writer
                .create_keyword_index("text", IndexTarget::Label("N"), &["text"])
                .unwrap();
            let indexed = [
                TableId::of(Table::KeywordDocuments),
                TableId::of(Table::KeywordPostings),
                TableId::of(Table::KeywordTotals),
            ];
            let written = |body: &Body, counted: &dyn Fn(TableId) -> bool| {
                let Body::Batch(ops) = body else {
                    return (0, 0);
                };
                let mut documents = 0;
                let bytes = ops
                    .iter()
                    .map(|op| match op {
                        Op::Put { table, key, value } if counted(*table) => {
                            documents += usize::from(indexed[0] == *table);
                            key.len() + value.len()
                        }
                        Op::Delete { table, key } if counted(*table) => key.len(),
                        _ => 0,
                    })
                    .sum();
                (bytes, documents)
            };
            let before = writer.position();
            insert(&writer, vec![text(0)]);
            let (unit, _) = written(
                &writer
                    .changes_since(&before, usize::MAX)
                    .unwrap()
                    .decoded
                    .records[0]
                    .record
                    .body,
                &|table| indexed.contains(&table),
            );
            insert(&writer, (1..260).map(text).collect());
            let expected = search(&writer);
            store(&writer, b"tokenizer", b"another tokenizer");
            drop(writer);
            let writer = open_on(&fs, false);
            let before = writer.position();
            writer.promote(1, b"w").unwrap();
            assert_eq!(search(&writer), expected);
            integrity(&writer);
            let commits: Vec<(usize, usize)> = writer
                .changes_since(&before, usize::MAX)
                .unwrap()
                .decoded
                .records
                .iter()
                .map(|change| written(&change.record.body, &|_| true))
                .collect();
            let budget = crate::graph::TEST_UPGRADE_BATCH_BYTES;
            assert!(
                commits
                    .iter()
                    .filter(|(_, documents)| *documents != 1)
                    .all(|(bytes, _)| *bytes <= budget + unit),
                "unit {unit}: {commits:?}"
            );
            assert!(
                commits
                    .iter()
                    .any(|(bytes, documents)| *documents == 1 && *bytes > budget + unit),
                "no commit reloaded a block past the budget: {commits:?}"
            );
            assert_eq!(stored(&writer, b"upgrade_progress"), None);
        }

        #[test]
        fn a_tokenizer_rebuild_resumes_its_clear_from_the_last_key_it_deleted() {
            let base = SimFs::new();
            let replica = open_on(&base, true);
            let fs = SimFs::new();
            let writer = open_on(&fs, false);
            writer.promote(1, b"w").unwrap();
            writer
                .create_keyword_index("text", IndexTarget::Label("N"), &["text"])
                .unwrap();
            let texts = (0..200)
                .map(|k| {
                    let words: Vec<String> = (0..100).map(|i| format!("t{k}x{i}")).collect();
                    Value::String(format!("river {}", words.join(" ")))
                })
                .collect();
            writer
                .execute(
                    "UNWIND $texts AS text INSERT (:N {text: text})",
                    &Parameters::new().with("texts", Value::List(texts)),
                )
                .unwrap();
            let expected = search(&writer);
            store(&writer, b"tokenizer", b"another tokenizer");
            sync(&writer, &replica).unwrap();
            drop(writer);
            let writer = open_on(&fs, false);
            let before = writer.position();
            writer.promote(1, b"w").unwrap();
            let postings = TableId::of(Table::KeywordPostings);
            let metadata = TableId::of(Table::Metadata);
            let ops = |changes: &Changes| -> Vec<Op> {
                changes
                    .decoded
                    .records
                    .iter()
                    .flat_map(|change| match &change.record.body {
                        Body::Batch(ops) => ops.clone(),
                        _ => Vec::new(),
                    })
                    .collect()
            };
            let deleted = |ops: &[Op]| -> Vec<Vec<u8>> {
                ops.iter()
                    .filter_map(|op| match op {
                        Op::Delete { table, key } if *table == postings => Some(key.clone()),
                        _ => None,
                    })
                    .collect()
            };
            let mut clears = Vec::new();
            for change in &writer
                .changes_since(&before, usize::MAX)
                .unwrap()
                .decoded
                .records
            {
                let Body::Batch(ops) = &change.record.body else {
                    continue;
                };
                let keys = deleted(ops);
                if keys.is_empty() {
                    break;
                }
                let progress = ops.iter().find_map(|op| match op {
                    Op::Put { table, key, value }
                        if *table == metadata && key.as_slice() == b"upgrade_progress" =>
                    {
                        Some(value.clone())
                    }
                    _ => None,
                });
                clears.push((keys, progress.unwrap()));
            }
            assert!(clears.len() >= 3, "{}", clears.len());
            for pair in clears.windows(2) {
                let ((keys, progress), (next, _)) = (&pair[0], &pair[1]);
                assert!(progress.ends_with(keys.last().unwrap()), "{progress:?}");
                assert!(keys.last() < next.first(), "a clear walked back");
            }
            for _ in 0..2 {
                let changes = writer.changes_since(&replica.position(), 1).unwrap();
                assert!(!deleted(&ops(&changes)).is_empty());
                replica.apply(&changes).unwrap();
            }
            drop(writer);
            drop(replica);

            let fs = base.crash(Crash::KeepUnsynced);
            let writer = open_on(&fs, false);
            let before = writer.position();
            writer.promote(2, b"w").unwrap();
            assert_eq!(search(&writer), expected);
            integrity(&writer);
            let resumed = deleted(&ops(&writer.changes_since(&before, usize::MAX).unwrap()));
            assert_eq!(resumed.first(), clears[2].0.first());
        }

        #[test]
        #[ignore = "left out of mise run check, run by mise run random"]
        fn a_crash_at_any_write_of_a_chunked_upgrade_resumes_to_the_same_graph() {
            let (base, expected, exported) = large_older_file();
            let probe = base.crash(Crash::KeepUnsynced);
            let writer = open_on(&probe, false);
            let before = probe.operations();
            writer.promote(1, b"w").unwrap();
            let operations = probe.operations() - before;
            drop(writer);
            let step = (operations / 97).max(1);
            for failing in (0..operations).step_by(step as usize) {
                for crash in [Crash::DropUnsynced, Crash::Scramble { seed: failing }] {
                    let fs = base.crash(Crash::KeepUnsynced);
                    let writer = open_on(&fs, false);
                    fs.fail_after(failing, Failure::FromThenOn);
                    drop(writer.promote(1, b"w"));
                    let recovered = fs.crash(crash);
                    drop(writer);
                    let follower = open_on(&recovered.crash(Crash::KeepUnsynced), false);
                    match count(&follower) {
                        Ok(_) => assert_eq!(search(&follower), expected, "{failing}"),
                        Err(error) => {
                            assert_eq!(error.kind(), ErrorKind::FormatUpgradePending, "{failing}")
                        }
                    }
                    drop(follower);
                    let writer = open_on(&recovered, false);
                    writer.promote(1, b"w").unwrap();
                    assert_eq!(search(&writer), expected, "{failing}");
                    assert_eq!(export(&writer), exported, "{failing}");
                    integrity(&writer);
                }
            }
        }

        fn apply_through(writer: &Database, replica: &Database, lsn: u64) {
            while replica.position().lsn() < lsn {
                let changes = writer.changes_since(&replica.position(), 1).unwrap();
                replica.apply(&changes).unwrap();
            }
        }

        const READER: u8 = 0;
        const APPLIER: u8 = 1;
        const DONE: u8 = u8::MAX;

        type Event = (u8, u8);

        struct Pauses {
            roles: std::sync::Mutex<HashMap<std::thread::ThreadId, u8>>,
            events: std::sync::Mutex<std::sync::mpsc::Sender<Event>>,
            resumes: HashMap<u8, std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
        }

        fn pause(
            db: &Database,
        ) -> (
            Arc<Pauses>,
            std::sync::mpsc::Receiver<Event>,
            HashMap<u8, std::sync::mpsc::Sender<()>>,
        ) {
            let (events, at) = std::sync::mpsc::channel();
            let mut resumes = HashMap::new();
            let mut resume = HashMap::new();
            for role in [READER, APPLIER] {
                let (send, receive) = std::sync::mpsc::channel();
                resume.insert(role, send);
                resumes.insert(role, std::sync::Mutex::new(receive));
            }
            let pauses = Arc::new(Pauses {
                roles: std::sync::Mutex::new(HashMap::new()),
                events: std::sync::Mutex::new(events),
                resumes,
            });
            let hooked = Arc::clone(&pauses);
            db.graph.hook_reads(Arc::new(move |point| {
                let role = hooked
                    .roles
                    .lock()
                    .unwrap()
                    .get(&std::thread::current().id())
                    .copied();
                if let Some(role) = role {
                    hooked.events.lock().unwrap().send((role, point)).unwrap();
                    hooked.resumes[&role].lock().unwrap().recv().unwrap();
                }
            }));
            (pauses, at, resume)
        }

        fn as_role(pauses: &Pauses, role: u8) {
            pauses
                .roles
                .lock()
                .unwrap()
                .insert(std::thread::current().id(), role);
        }

        fn finish(pauses: &Pauses, role: u8) {
            pauses.events.lock().unwrap().send((role, DONE)).unwrap();
        }

        #[test]
        fn a_read_that_begins_while_an_apply_marks_the_graph_pending_refuses_the_older_snapshot() {
            let writer = open_on(&SimFs::new(), false);
            writer.promote(1, b"w").unwrap();
            insert(&writer, 1);
            let replica = open_on(&SimFs::new(), true);
            sync(&writer, &replica).unwrap();
            store(&writer, b"format_version", &OLDER.to_be_bytes());
            let older_at = writer.position().lsn();
            insert(&writer, 2);
            store(
                &writer,
                b"format_version",
                &crate::graph::FORMAT_VERSION.to_be_bytes(),
            );
            let (pauses, at, resume) = pause(&replica);
            let timeout = std::time::Duration::from_secs(10);
            std::thread::scope(|scope| {
                let resume = resume;
                let applier = scope.spawn(|| {
                    as_role(&pauses, APPLIER);
                    apply_through(&writer, &replica, older_at);
                    finish(&pauses, APPLIER);
                });
                assert_eq!(at.recv_timeout(timeout).unwrap(), (APPLIER, 2));
                let reader = scope.spawn(|| {
                    as_role(&pauses, READER);
                    let read = replica
                        .graph
                        .read()
                        .map(|read| read.stored_format_version())
                        .map_err(|error| crate::Error::from(error).kind());
                    finish(&pauses, READER);
                    read
                });
                match at.recv_timeout(timeout).unwrap() {
                    (READER, 0) => {
                        resume[&APPLIER].send(()).unwrap();
                        assert_eq!(at.recv_timeout(timeout).unwrap(), (APPLIER, DONE));
                        resume[&READER].send(()).unwrap();
                        assert_eq!(at.recv_timeout(timeout).unwrap(), (READER, 1));
                        sync(&writer, &replica).unwrap();
                        assert_eq!(count(&replica).unwrap(), [vec![Value::Integer(2)]]);
                        resume[&READER].send(()).unwrap();
                        assert_eq!(at.recv_timeout(timeout).unwrap(), (READER, DONE));
                    }
                    event => {
                        assert_eq!(event, (READER, DONE));
                        resume[&APPLIER].send(()).unwrap();
                        assert_eq!(at.recv_timeout(timeout).unwrap(), (APPLIER, DONE));
                    }
                }
                applier.join().unwrap();
                assert_eq!(
                    reader.join().unwrap(),
                    Err(ErrorKind::FormatUpgradePending),
                    "a read began between the two steps of a wait and served format 13"
                );
            });
        }

        #[test]
        fn a_read_that_spans_a_wait_and_its_end_refuses_the_older_snapshot_it_began() {
            let writer = open_on(&SimFs::new(), false);
            writer.promote(1, b"w").unwrap();
            insert(&writer, 1);
            let replica = open_on(&SimFs::new(), true);
            sync(&writer, &replica).unwrap();
            store(&writer, b"format_version", &OLDER.to_be_bytes());
            let older_at = writer.position().lsn();
            insert(&writer, 2);
            store(
                &writer,
                b"format_version",
                &crate::graph::FORMAT_VERSION.to_be_bytes(),
            );
            let reader_thread = Arc::new(std::sync::Mutex::new(None));
            let (reached, at) = std::sync::mpsc::channel::<u8>();
            let (resume, resumed) = std::sync::mpsc::channel::<()>();
            let hook_state = (
                Arc::clone(&reader_thread),
                std::sync::Mutex::new(reached),
                std::sync::Mutex::new(resumed),
            );
            replica.graph.hook_reads(Arc::new(move |point| {
                let (thread, reached, resumed) = &hook_state;
                if *thread.lock().unwrap() == Some(std::thread::current().id()) {
                    reached.lock().unwrap().send(point).unwrap();
                    resumed.lock().unwrap().recv().unwrap();
                }
            }));
            std::thread::scope(|scope| {
                let resume = resume;
                let reader = scope.spawn(|| {
                    *reader_thread.lock().unwrap() = Some(std::thread::current().id());
                    replica
                        .graph
                        .read()
                        .map(|read| read.stored_format_version())
                        .map_err(|error| crate::Error::from(error).kind())
                });
                assert_eq!(at.recv().unwrap(), 0);
                apply_through(&writer, &replica, older_at);
                resume.send(()).unwrap();
                assert_eq!(at.recv().unwrap(), 1);
                sync(&writer, &replica).unwrap();
                assert_eq!(count(&replica).unwrap(), [vec![Value::Integer(2)]]);
                resume.send(()).unwrap();
                assert_eq!(
                    reader.join().unwrap(),
                    Err(ErrorKind::FormatUpgradePending),
                    "a read began over format 13 and served it once the wait ended"
                );
            });
        }

        #[test]
        #[ignore = "left out of mise run check, run by mise run random"]
        fn no_read_begins_over_an_older_format_that_an_apply_is_about_to_publish() {
            let older = OLDER.to_be_bytes().to_vec();
            let mut hits = 0;
            for _ in 0..3000 {
                let writer = open_on(&SimFs::new(), false);
                writer.promote(1, b"w").unwrap();
                insert(&writer, 1);
                store(&writer, b"format_version", &older);
                insert(&writer, 2);
                let replica = open_on(&SimFs::new(), true);
                let done = std::sync::atomic::AtomicBool::new(false);
                std::thread::scope(|scope| {
                    let reader = scope.spawn(|| {
                        let mut seen = 0;
                        while !done.load(std::sync::atomic::Ordering::Acquire) {
                            if let Ok(read) = replica.graph.read()
                                && read.stored_format_version().as_deref() == Some(older.as_slice())
                            {
                                seen += 1;
                            }
                        }
                        seen
                    });
                    std::thread::sleep(std::time::Duration::from_micros(50));
                    sync(&writer, &replica).unwrap();
                    done.store(true, std::sync::atomic::Ordering::Release);
                    hits += reader.join().unwrap();
                });
            }
            assert_eq!(hits, 0, "reads began over the older format");
        }

        #[test]
        fn a_promoted_file_that_waited_keeps_its_property_index_whole_for_new_writes() {
            let writer_fs = SimFs::new();
            let replica_fs = SimFs::new();
            let writer = open_on(&writer_fs, false);
            writer.promote(1, b"w").unwrap();
            writer
                .create_property_index("by_k", IndexTarget::Label("N"), "k")
                .unwrap();
            insert(&writer, 1);
            let replica = open_on(&replica_fs, true);
            sync(&writer, &replica).unwrap();
            store(&writer, b"format_version", &OLDER.to_be_bytes());
            sync(&writer, &replica).unwrap();
            drop(writer);
            let writer = open_on(&writer_fs, false);
            writer.promote(1, b"w").unwrap();
            insert(&writer, 2);
            integrity(&writer);
            sync(&writer, &replica).unwrap();
            integrity(&replica);
            insert(&writer, 3);
            sync(&writer, &replica).unwrap();
            integrity(&replica);
            assert_eq!(export(&replica), export(&writer));
        }

        #[test]
        fn a_new_replica_that_receives_another_tokenizer_waits_without_a_restart() {
            let writer = open_on(&SimFs::new(), false);
            writer.promote(1, b"w").unwrap();
            insert(&writer, 1);
            store(&writer, b"tokenizer", b"another tokenizer");
            let replica = open_on(&SimFs::new(), true);
            sync(&writer, &replica).unwrap();
            let error = count(&replica).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::FormatUpgradePending);
            assert!(error.to_string().contains("tokenizer"), "{error}");
        }

        #[test]
        fn a_replica_of_an_older_tokenizer_waits_for_the_rebuilt_keyword_indexes() {
            let (writer_fs, replica_fs) = older_pair(true);
            let replica = open_on(&replica_fs, false);
            let error = count(&replica).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::FormatUpgradePending);
            assert!(error.to_string().contains("tokenizer"), "{error}");
            let writer = open_on(&writer_fs, false);
            writer.promote(1, b"w").unwrap();
            sync(&writer, &replica).unwrap();
            assert_eq!(search(&replica), search(&writer));
            assert_eq!(search(&replica).len(), 6);
            assert_eq!(
                stored(&replica, b"tokenizer"),
                stored(&writer, b"tokenizer")
            );
            integrity(&replica);
        }

        #[test]
        fn a_snapshot_of_a_replica_waiting_for_an_upgrade_installs_waiting_and_holds_the_older_format()
         {
            let (_writer_fs, replica_fs) = older_pair(false);
            let replica = open_on(&replica_fs, false);
            let bytes = snapshot_bytes(&replica);
            let installed = install_on(&SimFs::new(), &bytes).unwrap();
            assert_eq!(
                count(&installed).unwrap_err().kind(),
                ErrorKind::FormatUpgradePending
            );
            assert_eq!(
                stored(&installed, b"format_version"),
                Some(OLDER.to_be_bytes().to_vec())
            );
            installed.check().unwrap();
        }

        #[test]
        #[ignore = "left out of mise run check, run by mise run random"]
        fn a_crash_at_any_write_of_the_apply_that_ends_the_wait_leaves_it_waiting_or_ended() {
            let (writer_fs, replica_fs) = older_pair(true);
            let writer = open_on(&writer_fs, false);
            writer.promote(1, b"w").unwrap();
            insert(&writer, 8);
            let probe = replica_fs.crash(Crash::KeepUnsynced);
            let replica = open_on(&probe, false);
            let before = probe.operations();
            sync(&writer, &replica).unwrap();
            let operations = probe.operations() - before;
            drop(replica);
            for failing in 0..operations {
                for crash in [Crash::DropUnsynced, Crash::Scramble { seed: failing }] {
                    let fs = replica_fs.crash(Crash::KeepUnsynced);
                    let replica = open_on(&fs, false);
                    fs.fail_after(failing, Failure::FromThenOn);
                    drop(sync(&writer, &replica));
                    let recovered = fs.crash(crash);
                    drop(replica);
                    let replica = open_on(&recovered, false);
                    match count(&replica) {
                        Ok(_) => {}
                        Err(error) => {
                            assert_eq!(error.kind(), ErrorKind::FormatUpgradePending, "{failing}")
                        }
                    }
                    sync(&writer, &replica).unwrap();
                    assert_eq!(search(&replica), search(&writer), "{failing}");
                    assert_eq!(export(&replica), export(&writer), "{failing}");
                    integrity(&replica);
                }
            }
        }

        #[test]
        #[ignore = "left out of mise run check, run by mise run random"]
        fn a_crash_at_any_write_of_a_promotion_that_upgrades_leaves_a_writer_that_finishes_it() {
            let (writer_fs, _replica_fs) = older_pair(true);
            let probe = writer_fs.crash(Crash::KeepUnsynced);
            let writer = open_on(&probe, false);
            let before = probe.operations();
            writer.promote(1, b"w").unwrap();
            let operations = probe.operations() - before;
            let expected = search(&writer);
            drop(writer);
            for failing in 0..operations {
                for crash in [Crash::DropUnsynced, Crash::Scramble { seed: failing }] {
                    let fs = writer_fs.crash(Crash::KeepUnsynced);
                    let writer = open_on(&fs, false);
                    fs.fail_after(failing, Failure::FromThenOn);
                    drop(writer.promote(1, b"w"));
                    let recovered = fs.crash(crash);
                    drop(writer);
                    let writer = open_on(&recovered, false);
                    assert_eq!(writer.role(), Role::Fenced, "{failing}");
                    writer.promote(1, b"w").unwrap();
                    assert_eq!(search(&writer), expected, "{failing}");
                    insert(&writer, 9);
                    integrity(&writer);
                }
            }
        }
    }
}

#[test]
fn a_refusal_raised_under_the_graph_layer_keeps_its_facts() {
    let refusal = EngineError::Replication(Box::new(Refusal {
        kind: ErrorKind::Gap,
        message: "the changes start after LSN 7".to_owned(),
        failure: Some(Failure::Gap { expected_lsn: 7 }),
    }));
    let error = Error::from(GraphError::Storage(StorageError::from(refusal)));
    assert_eq!(error.kind(), ErrorKind::Gap);
    assert_eq!(
        error.replication_failure(),
        Some(ReplicationFailure::Gap { expected_lsn: 7 })
    );
}

mod shared {
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use crate::database::Database;
    use crate::engine::any_fs::AnyFs;
    use crate::engine::crash_point;
    use crate::engine::sim_fs::SimFs;
    use crate::engine::store::CheckpointMode;
    use crate::engine::store::Engine;
    use crate::engine::store::EngineOptions;
    use crate::query::Statements;
    use crate::replication::Position;
    use crate::result::Parameters;

    fn open_shared(fs: &SimFs) -> Database {
        let options = EngineOptions {
            checkpoint: CheckpointMode::Inline,
            ..EngineOptions::default()
        };
        let engine =
            Engine::open_shared(Arc::new(AnyFs::Sim(fs.clone())), "graph.rhizodb", options)
                .unwrap();
        Database::from_parts(
            crate::database::graph_on(engine, false).unwrap(),
            Statements::default(),
        )
    }

    fn open_rolling(fs: &SimFs, replica: bool) -> Database {
        open_limited(fs, replica, 1 << 30)
    }

    fn open_limited(fs: &SimFs, replica: bool, memtable_limit: u64) -> Database {
        let options = EngineOptions {
            segment_target: 4096,
            memtable_limit,
            wal_limit: 64 << 10,
            checkpoint: CheckpointMode::Inline,
            ..EngineOptions::default()
        };
        let engine =
            Engine::open_shared(Arc::new(AnyFs::Sim(fs.clone())), "graph.rhizodb", options)
                .unwrap();
        Database::from_parts(
            crate::database::graph_on(engine, replica).unwrap(),
            Statements::default(),
        )
    }

    fn insert_rows(db: &Database, round: u64) {
        db.execute(
            &format!("UNWIND range(1, 20) AS j INSERT (:N {{round: {round}, j: j, s: 'padding padding padding'}})"),
            &Parameters::new(),
        )
        .unwrap();
    }

    fn release_log(db: &Database) {
        db.graph.storage().checkpoint().unwrap();
        db.compact().unwrap();
    }

    fn catch_up_with(replica: &Database, primary: &Database) -> Result<Position, crate::Error> {
        let mut position = replica.position();
        while position.lsn() < primary.position().lsn() {
            position = replica.apply(&primary.changes_since(&position, 1 << 20)?)?;
        }
        Ok(position)
    }

    fn terms(db: &Database) -> Vec<u64> {
        db.history()
            .entries()
            .iter()
            .map(|entry| entry.term())
            .collect()
    }

    #[test]
    fn the_history_of_an_idle_process_holds_a_term_another_process_began() {
        let fs = SimFs::new();
        let first = open_shared(&fs);
        let second = open_shared(&fs);
        let term = terms(&first).last().copied().unwrap_or(0) + 1;
        let held = first.graph.storage().hold_catch_up();
        second.promote(term, b"second").unwrap();
        assert!(first.graph.storage().is_behind());
        drop(held);
        assert!(
            terms(&first).contains(&term),
            "the history {:?} lacks the term {term} another process began",
            terms(&first)
        );
    }

    #[test]
    fn a_process_that_adopts_a_checkpoint_past_a_promote_commits_in_the_promoted_term() {
        let fs = SimFs::new();
        let early = open_rolling(&fs, false);
        let promoter = open_rolling(&fs, false);
        let held = early.graph.storage().hold_catch_up();
        promoter.promote(1, b"primary").unwrap();
        for round in 0..60 {
            insert_rows(&promoter, round);
        }
        release_log(&promoter);
        drop(held);
        let before = promoter.position();
        insert_rows(&early, 60);
        assert_eq!(
            terms(&early),
            [1],
            "a process that adopted a checkpoint past a promote lost the promoted term"
        );
        let served = promoter.changes_since(&before, 1 << 20).unwrap();
        assert_eq!(served.len(), 1);
        assert_eq!(served.last(), &promoter.position());
    }

    #[test]
    fn an_idle_replica_process_that_adopts_a_checkpoint_past_a_promote_applies_the_next_changes() {
        let primary = open_rolling(&SimFs::new(), false);
        let replicas = SimFs::new();
        let idle = open_rolling(&replicas, true);
        let applier = open_rolling(&replicas, true);
        let held = idle.graph.storage().hold_catch_up();
        primary.promote(1, b"primary").unwrap();
        for round in 0..60 {
            insert_rows(&primary, round);
            catch_up_with(&applier, &primary).unwrap();
        }
        release_log(&applier);
        drop(held);
        assert_eq!(
            idle.position().term(),
            1,
            "an idle replica process that adopted a checkpoint past a promote reports an older term"
        );
        insert_rows(&primary, 60);
        let reached = catch_up_with(&idle, &primary).unwrap();
        assert_eq!(reached, primary.position());
    }

    #[test]
    fn a_position_read_during_a_catch_up_past_a_promote_holds_the_promoted_term() {
        for pause in 1..=2 {
            let primary = open_rolling(&SimFs::new(), false);
            let replicas = SimFs::new();
            let idle = Arc::new(open_rolling(&replicas, true));
            let applier = open_rolling(&replicas, true);
            let held = idle.graph.storage().hold_catch_up();
            primary.promote(1, b"primary").unwrap();
            for round in 0..60 {
                insert_rows(&primary, round);
                catch_up_with(&applier, &primary).unwrap();
            }
            release_log(&applier);
            let (go, went) = mpsc::channel::<()>();
            let (seen, saw) = mpsc::channel();
            let reader = {
                let idle = Arc::clone(&idle);
                thread::spawn(move || {
                    if went.recv().is_ok() {
                        let _ = seen.send(idle.position());
                    }
                })
            };
            let paused = std::rc::Rc::new(std::cell::Cell::new(false));
            let pausing = std::rc::Rc::clone(&paused);
            crash_point::die_at(Some((
                "bound-read",
                pause,
                Box::new(move || {
                    pausing.set(true);
                    go.send(()).unwrap();
                    if let Ok(position) = saw.recv_timeout(Duration::from_millis(200)) {
                        assert!(
                            position.lsn() == 0 || position.term() == 1,
                            "a position read during a catch-up holds LSN {} of term {}",
                            position.lsn(),
                            position.term()
                        );
                    }
                }),
            )));
            idle.graph.storage().catch_up_held(held).unwrap();
            crash_point::die_at(None);
            assert!(paused.get(), "the catch-up never reached pause {pause}");
            reader.join().unwrap();
            assert_eq!(idle.position(), primary.position());
        }
    }

    #[test]
    fn replication_reads_during_a_catch_up_past_a_promote_wait_for_it() {
        enum Read {
            Position(Position),
            History(crate::replication::History),
            Lineage(crate::replication::Lineage),
            Changes(Result<Position, crate::error::Error>),
        }
        for pause in 1..=2 {
            let primary = open_rolling(&SimFs::new(), false);
            let replicas = SimFs::new();
            let idle = Arc::new(open_rolling(&replicas, true));
            let applier = open_rolling(&replicas, true);
            let held = idle.graph.storage().hold_catch_up();
            primary.promote(1, b"primary").unwrap();
            for round in 0..60 {
                insert_rows(&primary, round);
                catch_up_with(&applier, &primary).unwrap();
            }
            release_log(&applier);
            let primary_history = Arc::new(primary.history());
            let primary_position = Arc::new(primary.position());
            let (finished, saw_finish) = mpsc::channel::<()>();
            let mut gos = Vec::new();
            let mut readers = Vec::new();
            for kind in 0..4 {
                let (go, went) = mpsc::channel::<()>();
                gos.push(go);
                let idle = Arc::clone(&idle);
                let remote_history = Arc::clone(&primary_history);
                let remote = Arc::clone(&primary_position);
                let finished = finished.clone();
                readers.push(thread::spawn(move || {
                    let _ = went.recv();
                    let read = match kind {
                        0 => Read::Position(idle.position()),
                        1 => Read::History(idle.history()),
                        2 => Read::Lineage(idle.compare_lineage(&remote_history, &remote)),
                        _ => Read::Changes(
                            idle.changes_since(&remote, 1 << 20)
                                .map(|changes| changes.last().clone()),
                        ),
                    };
                    let _ = finished.send(());
                    read
                }));
            }
            drop(finished);
            let paused = std::rc::Rc::new(std::cell::Cell::new(false));
            let pausing = std::rc::Rc::clone(&paused);
            crash_point::die_at(Some((
                "bound-read",
                pause,
                Box::new(move || {
                    pausing.set(true);
                    for go in gos {
                        go.send(()).unwrap();
                    }
                    assert!(
                        saw_finish.recv_timeout(Duration::from_millis(100)).is_err(),
                        "a replication read finished while a catch-up was paused"
                    );
                }),
            )));
            idle.graph.storage().catch_up_held(held).unwrap();
            crash_point::die_at(None);
            assert!(paused.get(), "the catch-up never reached pause {pause}");
            for reader in readers {
                match reader.join().unwrap() {
                    Read::Position(position) => assert_eq!(position, *primary_position),
                    Read::History(history) => assert_eq!(history, *primary_history),
                    Read::Lineage(lineage) => {
                        assert_eq!(lineage, crate::replication::Lineage::Same);
                    }
                    Read::Changes(last) => assert_eq!(last.unwrap(), *primary_position),
                }
            }
        }
    }

    // ast-grep-ignore
    // Holds the follow gate as a catch-up does while `changes_since` runs on another thread, which first runs `arm` there and tells `reached` once it is where the gate is to be taken; returns whether the call finished before the gate was released, when it was released, and what the call returned.
    fn changes_since_beside_the_held_gate(
        arm: impl FnOnce(mpsc::Sender<()>, mpsc::Receiver<()>) + Send + 'static,
    ) -> (
        bool,
        Instant,
        Result<Position, crate::error::Error>,
        Position,
    ) {
        let db = Arc::new(open_rolling(&SimFs::new(), false));
        for round in 0..3 {
            insert_rows(&db, round);
        }
        let position = db.position();
        assert!(!db.graph.storage().is_behind());
        let (reached, at_point) = mpsc::channel::<()>();
        let (hold, held) = mpsc::channel::<()>();
        let (finished, saw_finish) = mpsc::channel::<()>();
        let reader = {
            let db = Arc::clone(&db);
            thread::spawn(move || {
                arm(reached, held);
                let read = db
                    .changes_since(&Position::start(), 1 << 20)
                    .map(|changes| changes.last().clone());
                let _ = finished.send(());
                read
            })
        };
        at_point.recv().unwrap();
        let gate = db.graph.storage().hold_follow_gate();
        let _ = hold.send(());
        let early = saw_finish.recv_timeout(Duration::from_millis(100)).is_ok();
        let released = Instant::now();
        drop(gate);
        (early, released, reader.join().unwrap(), position)
    }

    #[test]
    fn changes_since_waits_for_the_follow_gate_before_its_first_read() {
        let observed = Arc::new(std::sync::Mutex::new(None));
        let at = Arc::clone(&observed);
        let (early, released, read, position) =
            changes_since_beside_the_held_gate(move |reached, held| {
                crash_point::die_at(Some((
                    "changes-since-term-observed",
                    1,
                    Box::new(move || {
                        *at.lock().unwrap() = Some(Instant::now());
                    }),
                )));
                reached.send(()).unwrap();
                held.recv().unwrap();
            });
        let observed = observed
            .lock()
            .unwrap()
            .expect("changes_since never observed the term");
        assert!(
            observed > released,
            "changes_since read its position and observed the term while the follow gate was held"
        );
        assert!(
            !early,
            "changes_since finished while the follow gate was held"
        );
        assert_eq!(read.unwrap(), position);
    }

    #[test]
    fn changes_since_reads_the_position_and_the_terms_after_observing_a_term_under_the_follow_gate()
    {
        let (early, _, read, position) = changes_since_beside_the_held_gate(|reached, held| {
            crash_point::die_at(Some((
                "changes-since-term-observed",
                1,
                Box::new(move || {
                    reached.send(()).unwrap();
                    held.recv().unwrap();
                }),
            )));
        });
        assert!(
            !early,
            "changes_since read its position and terms while the follow gate was held"
        );
        assert_eq!(read.unwrap(), position);
    }

    #[test]
    fn a_read_beside_a_commit_that_starts_a_checkpoint_lets_the_commit_end() {
        let fs = SimFs::new();
        let other = open_rolling(&fs, false);
        let db = Arc::new(open_limited(&fs, false, 0));
        insert_rows(&other, 0);
        let (durable, at_durable) = mpsc::channel::<()>();
        let (reading, saw_reading) = mpsc::channel::<()>();
        let (finished, saw_finish) = mpsc::channel::<&str>();
        let writer = {
            let db = Arc::clone(&db);
            let finished = finished.clone();
            thread::spawn(move || {
                let mut tx = db.begin_write().unwrap();
                tx.execute("INSERT (:N {round: 1})", &Parameters::new())
                    .unwrap();
                crash_point::die_at(Some((
                    "commit-durable",
                    1,
                    Box::new(move || {
                        durable.send(()).unwrap();
                        saw_reading.recv().unwrap();
                    }),
                )));
                tx.commit().unwrap();
                finished.send("commit").unwrap();
            })
        };
        let reader = {
            let db = Arc::clone(&db);
            thread::spawn(move || {
                at_durable.recv().unwrap();
                crash_point::die_at(Some((
                    "group-states-awaited",
                    1,
                    Box::new(move || reading.send(()).unwrap()),
                )));
                let tx = db.begin_read().unwrap();
                let rows = tx
                    .execute("MATCH (n:N) RETURN count(*)", &Parameters::new())
                    .unwrap();
                finished.send("read").unwrap();
                rows.rows()[0][0].clone()
            })
        };
        for _ in 0..2 {
            saw_finish
                .recv_timeout(Duration::from_secs(30))
                .expect("the commit and the read wait for each other");
        }
        writer.join().unwrap();
        let seen = reader.join().unwrap();
        assert!(
            [20, 21].map(crate::Value::Integer).contains(&seen),
            "the read saw {seen:?} nodes"
        );
    }

    #[test]
    fn a_read_that_a_catch_up_overtakes_finds_the_indexes_of_its_own_snapshot() {
        let fs = SimFs::new();
        let other = open_rolling(&fs, false);
        let db = Arc::new(open_rolling(&fs, false));
        let overtaken = Arc::clone(&db);
        crash_point::die_at(Some((
            "followed-refreshed",
            1,
            Box::new(move || {
                other
                    .execute(
                        "CREATE INDEX overtaking FOR (n:N) ON (n.round)",
                        &Parameters::new(),
                    )
                    .unwrap();
                overtaken.graph.storage().catch_up().unwrap();
            }),
        )));
        let tx = db.graph.read().unwrap();
        crash_point::die_at(None);
        assert_eq!(
            tx.index_definitions().unwrap().len(),
            1,
            "the read missed the new index"
        );
    }
}
