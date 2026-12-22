use super::*;
use crate::engine::layout::ExtentId;
use crate::engine::layout::physical_block;
use crate::engine::mem_fs::MemFs;
use crate::engine::sim_fs::Crash;
use crate::engine::sim_fs::SimFs;
use crate::engine::wal::segment_files;
use crate::engine::wal::segment_name;
use crate::storage::conformance;
use crate::storage::conformance::Harness;
use crate::storage::model;
use crate::test_scale;
use proptest::prelude::*;

const NAME: &str = "graph.rhizo";

fn tiny(checkpoint: CheckpointMode) -> EngineOptions {
    EngineOptions {
        segment_target: 4096,
        memtable_limit: 2048,
        wal_limit: 16_384,
        checkpoint,
        cache_bytes: 32 * BLOCK,
        reclaim_slack: 64 << 10,
        stage_floor: 8,
        max_retained_bytes: EngineOptions::default().max_retained_bytes,
        pin_limit: EngineOptions::default().pin_limit,
        build: 0,
        admit_after_open: false,
        ..EngineOptions::default()
    }
}

struct OnSimFs {
    fs: SimFs,
    options: EngineOptions,
}

impl Harness for OnSimFs {
    type Store = Engine<SimFs>;

    fn open(&mut self) -> Engine<SimFs> {
        let engine = Engine::open(Arc::new(self.fs.clone()), NAME, self.options).unwrap();
        engine.check().unwrap();
        engine
    }
}

struct InMemory {
    fs: Arc<MemFs>,
}

impl Harness for InMemory {
    type Store = Engine<MemFs>;

    fn open(&mut self) -> Engine<MemFs> {
        Engine::open(Arc::clone(&self.fs), NAME, EngineOptions::default()).unwrap()
    }
}

fn on_sim_fs(options: EngineOptions) -> impl FnMut() -> OnSimFs {
    move || OnSimFs {
        fs: SimFs::new(),
        options,
    }
}

#[test]
fn the_engine_passes_the_storage_conformance_suite() {
    conformance::run(on_sim_fs(EngineOptions::default()));
}

#[test]
fn the_engine_passes_the_conformance_suite_checkpointing_inline_all_the_time() {
    conformance::run(on_sim_fs(tiny(CheckpointMode::Inline)));
}

#[test]
fn the_engine_passes_the_conformance_suite_checkpointing_in_the_background_all_the_time() {
    conformance::run(on_sim_fs(tiny(CheckpointMode::Background)));
}

#[test]
fn the_engine_in_memory_passes_the_storage_conformance_suite() {
    conformance::run(|| InMemory {
        fs: Arc::new(MemFs::default()),
    });
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(test_scale::cases(96)))]

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn the_engine_matches_the_versioned_model(ops in model::ops()) {
        model::check(&mut on_sim_fs(EngineOptions::default())(), &ops)?;
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn the_engine_checkpointing_inline_matches_the_versioned_model(ops in model::ops()) {
        model::check(&mut on_sim_fs(tiny(CheckpointMode::Inline))(), &ops)?;
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn the_engine_checkpointing_inline_with_values_in_its_cache_matches_the_versioned_model(
        ops in model::ops(),
    ) {
        model::check(&mut on_sim_fs(caching_values(CheckpointMode::Inline))(), &ops)?;
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn the_engine_checkpointing_in_the_background_matches_the_versioned_model(ops in model::ops()) {
        model::check(&mut on_sim_fs(tiny(CheckpointMode::Background))(), &ops)?;
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn the_engine_checkpointing_in_the_background_with_values_in_its_cache_matches_the_versioned_model(
        ops in model::ops(),
    ) {
        model::check(&mut on_sim_fs(caching_values(CheckpointMode::Background))(), &ops)?;
    }
}

fn fill(engine: &impl Storage, rounds: u32) {
    for round in 0..rounds {
        let mut write = engine.begin_write().unwrap();
        for item in 0..20u32 {
            let key = (round * 20 + item).to_be_bytes();
            let length = [3, 40, 1500, 9000][(item % 4) as usize];
            write
                .put(Table::Nodes, &key, &vec![round as u8; length])
                .unwrap();
        }
        write
            .delete(Table::Nodes, &(round * 7).to_be_bytes())
            .unwrap();
        write.commit().unwrap();
    }
}

fn everything(engine: &impl Storage) -> Result<Vec<Entry>, StorageError> {
    let read = engine.begin_read()?;
    let mut all = Vec::new();
    for table in Table::ALL {
        let entries = read.scan_prefix(table, &[])?;
        for (key, value) in &entries {
            if read.get(table, key)?.as_ref() != Some(value) {
                return Err(StorageError::new(EngineError::corrupt(
                    "a get differs from the scan",
                )));
            }
        }
        all.extend(entries);
    }
    Ok(all)
}

#[test]
fn a_clean_close_leaves_one_file_that_opens_without_a_log() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, tiny(CheckpointMode::Inline)).unwrap();
    fill(&engine, 30);
    let expected = everything(&engine).unwrap();
    drop(engine);
    assert_eq!(fs.names().unwrap(), [NAME]);
    let crashed = fs.crash(Crash::DropUnsynced);
    let engine = Engine::open(Arc::new(crashed), NAME, EngineOptions::default()).unwrap();
    assert!(engine.header().generation > 3);
    assert_eq!(everything(&engine).unwrap(), expected);
    engine.check().unwrap();
}

#[test]
fn an_unclean_file_without_its_log_is_refused() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    fill(&engine, 2);
    let crashed = fs.crash(Crash::DropUnsynced);
    drop(engine);
    for name in crashed.names().unwrap() {
        if name != NAME {
            crashed.remove(&name).unwrap();
        }
    }
    let error = Engine::open(Arc::new(crashed), NAME, EngineOptions::default()).unwrap_err();
    assert!(matches!(error, EngineError::WalMissing), "{error}");
}

#[test]
fn an_explicit_checkpoint_drops_the_log_and_keeps_every_commit() {
    let fs = SimFs::new();
    let engine = Engine::open(
        Arc::new(fs.clone()),
        NAME,
        EngineOptions {
            segment_target: 4096,
            ..EngineOptions::default()
        },
    )
    .unwrap();
    fill(&engine, 20);
    let before = segment_files(&fs, NAME).unwrap().len();
    assert!(before > 3);
    engine.checkpoint().unwrap();
    fill(&engine, 1);
    assert!(segment_files(&fs, NAME).unwrap().len() < before);
    let expected = everything(&engine).unwrap();
    let crashed = fs.crash(Crash::DropUnsynced);
    drop(engine);
    let engine = Engine::open(Arc::new(crashed), NAME, EngineOptions::default()).unwrap();
    assert_eq!(everything(&engine).unwrap(), expected);
    engine.check().unwrap();
}

type LiveBlocks = std::collections::BTreeMap<(ExtentId, u32), Vec<u8>>;

fn live_blocks(fs: &SimFs, extents: &ExtentTable) -> LiveBlocks {
    let file = fs
        .crash(Crash::KeepUnsynced)
        .open(NAME, block_size().unwrap())
        .unwrap();
    let mut blocks = LiveBlocks::new();
    for (id, entry) in &extents.entries {
        for (start, length) in entry.used.ranges() {
            for block in start..start + length {
                let at = physical_block(entry.slot, block).unwrap();
                let mut bytes = vec![0; BLOCK];
                file.read(at, &mut bytes).unwrap();
                blocks.insert((*id, block), bytes);
            }
        }
    }
    blocks
}

fn manual(checkpoint: CheckpointMode) -> EngineOptions {
    EngineOptions {
        memtable_limit: u64::MAX,
        wal_limit: u64::MAX,
        ..tiny(checkpoint)
    }
}

#[test]
fn a_block_the_durable_header_reaches_never_changes_and_freed_blocks_take_later_pages() {
    let fs = SimFs::new();
    let unstaged = EngineOptions {
        stage_floor: u64::MAX,
        ..manual(CheckpointMode::Inline)
    };
    let engine = Engine::open(Arc::new(fs.clone()), NAME, unstaged).unwrap();
    let mut previous: Option<LiveBlocks> = None;
    let mut freed = std::collections::BTreeSet::new();
    let mut checked = 0;
    let mut reused = 0;
    for round in 0..40u32 {
        let mut write = engine.begin_write().unwrap();
        for item in 0..200u32 {
            let key = (item * 7 + round) % 600;
            let length = 30 + (item % 3) as usize * 600;
            write
                .put(Table::Nodes, &key.to_be_bytes(), &vec![round as u8; length])
                .unwrap();
        }
        write.commit().unwrap();
        engine.checkpoint().unwrap();
        engine.check().unwrap();
        let extents = engine.extents();
        let now = live_blocks(&fs, &extents);
        if let Some(before) = previous.take() {
            for (place, bytes) in &before {
                match now.get(place) {
                    Some(after) if after == bytes => checked += 1,
                    Some(_) => panic!("block {place:?} changed while a durable header reached it"),
                    None => {
                        freed.insert(*place);
                    }
                }
            }
            reused += now
                .keys()
                .filter(|place| !before.contains_key(place) && freed.contains(place))
                .count();
        }
        previous = Some(now);
    }
    assert!(checked > 1000);
    assert!(
        reused > 1000,
        "only {reused} freed blocks took a later page"
    );
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn every_damaged_byte_fails_as_corruption_or_reads_as_before() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, tiny(CheckpointMode::Inline)).unwrap();
    fill(&engine, 8);
    let expected = everything(&engine).unwrap();
    drop(engine);
    let pristine = fs.crash(Crash::DropUnsynced);
    let blocks = pristine
        .open(NAME, block_size().unwrap())
        .unwrap()
        .block_count()
        .unwrap();
    let stride = (blocks * BLOCK as u64 / u64::from(test_scale::cases(400))).max(1);
    let mut outcomes = [0usize; 2];
    let mut offset = 0;
    while offset < blocks * BLOCK as u64 {
        let damaged = pristine.crash(Crash::DropUnsynced);
        let file = damaged.open(NAME, block_size().unwrap()).unwrap();
        let block = offset / BLOCK as u64;
        let mut bytes = vec![0; BLOCK];
        file.read(block, &mut bytes).unwrap();
        bytes[(offset % BLOCK as u64) as usize] ^= 0x20;
        file.write(block, &bytes).unwrap();
        let outcome = Engine::open(Arc::new(damaged), NAME, EngineOptions::default())
            .map_err(StorageError::from)
            .and_then(|engine| {
                let found = everything(&engine);
                if found.is_ok() {
                    engine.check().map_err(StorageError::from)?;
                }
                found
            });
        match outcome {
            Ok(found) => {
                assert!(
                    found == expected,
                    "damage at byte {offset} changed what reads return"
                );
                outcomes[0] += 1;
            }
            Err(error) => {
                assert!(
                    error.is_corrupt(),
                    "damage at byte {offset} failed with {error}"
                );
                outcomes[1] += 1;
            }
        }
        offset += stride + offset % 7;
    }
    assert!(outcomes[0] > 0 && outcomes[1] > 0, "{outcomes:?}");
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn readers_keep_their_snapshots_while_background_checkpoints_publish_new_trees() {
    let fs = SimFs::new();
    let engine =
        Engine::open(Arc::new(fs.clone()), NAME, tiny(CheckpointMode::Background)).unwrap();
    fill(&engine, 2);
    let pinned = engine.begin_read().unwrap();
    let before = pinned.scan_prefix(Table::Nodes, &[]).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| fill(&engine, 60));
        for _ in 0..200 {
            assert_eq!(pinned.scan_prefix(Table::Nodes, &[]).unwrap(), before);
            let fresh = engine.begin_read().unwrap();
            let keys = fresh.scan_prefix(Table::Nodes, &[]).unwrap();
            assert!(keys.windows(2).all(|pair| pair[0].0 < pair[1].0));
        }
    });
    drop(pinned);
    engine.checkpoint().unwrap();
    assert!(engine.header().generation > 4);
    engine.check().unwrap();
}

#[test]
fn deleted_keys_stay_deleted_whether_or_not_the_file_holds_them() {
    let engine =
        Engine::open(Arc::new(SimFs::new()), NAME, manual(CheckpointMode::Inline)).unwrap();
    let commit = |puts: &[&[u8]], deletes: &[&[u8]]| {
        let mut write = engine.begin_write().unwrap();
        for key in puts {
            write.put(Table::Nodes, key, b"v").unwrap();
        }
        for key in deletes {
            write.delete(Table::Nodes, key).unwrap();
        }
        write.commit().unwrap();
    };
    commit(&[b"filed"], &[]);
    engine.checkpoint().unwrap();
    commit(&[b"fresh"], &[]);
    let before = engine.begin_read().unwrap();
    commit(&[], &[b"filed", b"fresh"]);
    for round in 0..4u8 {
        commit(&[&[round]], &[]);
    }

    assert_eq!(
        before.get(Table::Nodes, b"filed").unwrap().as_deref(),
        Some(&b"v"[..])
    );
    assert_eq!(
        before.get(Table::Nodes, b"fresh").unwrap().as_deref(),
        Some(&b"v"[..])
    );
    drop(before);
    for round in 4..8u8 {
        commit(&[&[round]], &[]);
    }
    let now = engine.begin_read().unwrap();
    assert_eq!(now.get(Table::Nodes, b"filed").unwrap(), None);
    assert_eq!(now.get(Table::Nodes, b"fresh").unwrap(), None);
    let keys: Vec<Vec<u8>> = now
        .scan_prefix(Table::Nodes, &[])
        .unwrap()
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    assert_eq!(keys, (0..8u8).map(|round| vec![round]).collect::<Vec<_>>());
    drop(now);
    engine.checkpoint().unwrap();
    let reread = engine.begin_read().unwrap();
    assert_eq!(reread.get(Table::Nodes, b"filed").unwrap(), None);
    assert_eq!(reread.scan_prefix(Table::Nodes, &[]).unwrap().len(), 8);
}

#[test]
fn a_range_delete_looks_up_at_commit_only_the_keys_it_found_in_the_memtable() {
    let engine =
        Engine::open(Arc::new(SimFs::new()), NAME, manual(CheckpointMode::Inline)).unwrap();
    let key = |prefix: u8, index: u32| [&[prefix][..], &index.to_be_bytes()].concat();
    let mut write = engine.begin_write().unwrap();
    for index in 0..200 {
        write.put(Table::Nodes, &key(b'f', index), b"v").unwrap();
    }
    write.commit().unwrap();
    engine.checkpoint().unwrap();
    let mut write = engine.begin_write().unwrap();
    for index in 0..50 {
        write.put(Table::Nodes, &key(b'g', index), b"v").unwrap();
    }
    write.commit().unwrap();
    let before = engine.begin_read().unwrap();

    let mut write = engine.begin_write().unwrap();
    write.delete_range(Table::Nodes, b"f", b"h").unwrap();
    let lookups = engine.tree_lookups();
    write.commit().unwrap();

    assert_eq!(engine.tree_lookups() - lookups, 50);
    assert_eq!(before.scan_prefix(Table::Nodes, &[]).unwrap().len(), 250);
    drop(before);
    for round in 0..2u8 {
        let mut write = engine.begin_write().unwrap();
        write.put(Table::Nodes, &[round], b"v").unwrap();
        write.commit().unwrap();
    }
    let now = engine.begin_read().unwrap();
    let copied = |prefix: &[u8]| {
        let before = engine.memtable_copied();
        assert_eq!(now.scan_prefix(Table::Nodes, prefix).unwrap(), []);
        engine.memtable_copied() - before
    };
    assert_eq!(copied(b"f"), 200);
    assert_eq!(copied(b"g"), 0);
    assert_eq!(now.get(Table::Nodes, &key(b'f', 0)).unwrap(), None);
    drop(now);
    engine.checkpoint().unwrap();
    let reread = engine.begin_read().unwrap();
    assert_eq!(reread.scan_prefix(Table::Nodes, &[]).unwrap().len(), 2);
}

#[derive(Clone, Debug)]
struct RemovalThreads {
    fs: SimFs,
    removers: Arc<std::sync::Mutex<Vec<Option<String>>>>,
}

impl FileSystem for RemovalThreads {
    type File = <SimFs as FileSystem>::File;

    fn create(&self, name: &str, size: BlockSize) -> io::Result<Self::File> {
        self.fs.create(name, size)
    }

    fn open(&self, name: &str, size: BlockSize) -> io::Result<Self::File> {
        self.fs.open(name, size)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.fs.rename(from, to)
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        if name.contains("-wal-") {
            let thread = std::thread::current().name().map(str::to_owned);
            self.removers.lock().unwrap().push(thread);
        }
        self.fs.remove(name)
    }

    fn names(&self) -> io::Result<Vec<String>> {
        self.fs.names()
    }

    fn sync_names(&self) -> io::Result<()> {
        self.fs.sync_names()
    }
}

#[test]
fn commits_leave_removing_the_log_a_checkpoint_freed_to_the_checkpoint_thread() {
    let fs = RemovalThreads {
        fs: SimFs::new(),
        removers: Arc::default(),
    };
    let engine =
        Engine::open(Arc::new(fs.clone()), NAME, tiny(CheckpointMode::Background)).unwrap();

    fill(&engine, 60);
    engine.shared.wait_for_checkpoint();
    fill(&engine, 1);
    engine.shared.wait_for_checkpoint();
    let before_close = fs.removers.lock().unwrap().clone();
    let committed = everything(&engine).unwrap();
    engine.close().unwrap();

    let current = std::thread::current().name().map(str::to_owned);
    assert!(!before_close.is_empty());
    assert!(
        before_close.iter().all(|thread| *thread != current),
        "{before_close:?}"
    );
    let reopened = Engine::open(
        Arc::new(fs.fs.clone()),
        NAME,
        tiny(CheckpointMode::Background),
    )
    .unwrap();
    assert_eq!(everything(&reopened).unwrap(), committed);
}

#[derive(Clone, Debug)]
struct HeldRemovals {
    fs: SimFs,
    held: Arc<(std::sync::Mutex<(bool, bool)>, std::sync::Condvar)>,
}

struct Held<'a>(&'a HeldRemovals);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.held.0.lock().unwrap().0 = false;
        self.0.held.1.notify_all();
    }
}

impl HeldRemovals {
    fn hold(&self) -> Held<'_> {
        self.held.0.lock().unwrap().0 = true;
        Held(self)
    }

    fn wait_until_one_waits(&self) {
        let mut held = self.held.0.lock().unwrap();
        while !held.1 {
            held = self.held.1.wait(held).unwrap();
        }
    }
}

impl FileSystem for HeldRemovals {
    type File = <SimFs as FileSystem>::File;

    fn create(&self, name: &str, size: BlockSize) -> io::Result<Self::File> {
        self.fs.create(name, size)
    }

    fn open(&self, name: &str, size: BlockSize) -> io::Result<Self::File> {
        self.fs.open(name, size)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.fs.rename(from, to)
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        if std::thread::current().name() == Some("rhizodb-checkpoint") {
            let mut held = self.held.0.lock().unwrap();
            while held.0 {
                held.1 = true;
                self.held.1.notify_all();
                held = self.held.1.wait(held).unwrap();
            }
        }
        self.fs.remove(name)
    }

    fn names(&self) -> io::Result<Vec<String>> {
        self.fs.names()
    }

    fn sync_names(&self) -> io::Result<()> {
        self.fs.sync_names()
    }
}

#[test]
fn a_compaction_returns_only_once_the_log_a_commit_left_to_the_checkpoint_thread_is_removed() {
    let fs = HeldRemovals {
        fs: SimFs::new(),
        held: Arc::default(),
    };
    let engine = Engine::open(
        Arc::new(fs.clone()),
        NAME,
        manual(CheckpointMode::Background),
    )
    .unwrap();
    fill(&engine, 1);
    engine.acknowledge(b"peer", 1).unwrap();
    fill(&engine, 3);
    engine.checkpoint().unwrap();
    assert!(segment_files(&fs.fs, NAME).unwrap().len() > 2);
    let held = fs.hold();
    assert!(engine.forget(b"peer"));
    fill(&engine, 1);
    fs.wait_until_one_waits();

    std::thread::scope(|scope| {
        let (returned, compacted) = mpsc::channel();
        scope.spawn(|| {
            let returned = returned;
            engine.compact().unwrap();
            returned.send(segment_files(&fs.fs, NAME).unwrap()).unwrap();
        });
        let early = compacted.recv_timeout(Duration::from_millis(300));
        drop(held);
        assert!(
            early.is_err(),
            "the compaction returned beside the log segments {early:?}"
        );
        assert_eq!(compacted.recv().unwrap().len(), 1);
    });
}

#[test]
fn a_deferred_open_removes_no_log_kept_for_a_peer_until_it_finishes() {
    let options = manual(CheckpointMode::Inline);
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, options).unwrap();
    fill(&engine, 1);
    engine.acknowledge(b"peer", 1).unwrap();
    for _ in 0..3 {
        fill(&engine, 2);
        engine.checkpoint().unwrap();
    }
    fill(&engine, 1);
    let committed = everything(&engine).unwrap();
    let needed = engine.header().wal.first_segment;
    let crashed = fs.crash(Crash::KeepUnsynced);
    drop(engine);
    let kept: Vec<u64> = segment_files(&crashed, NAME)
        .unwrap()
        .into_iter()
        .filter(|sequence| *sequence < needed)
        .collect();
    assert!(kept.len() >= 3, "the peer keeps the segments {kept:?}");
    let damaged = kept[kept.len() / 2];
    let file = crashed
        .open(
            &segment_name(NAME, damaged),
            BlockSize::new(crate::engine::block_file::SECTOR_SIZE).unwrap(),
        )
        .unwrap();
    file.write(0, &[0xAB; crate::engine::block_file::SECTOR_SIZE])
        .unwrap();
    file.sync().unwrap();
    drop(file);
    let before = crashed.names().unwrap();

    drop(Engine::open_deferred(Arc::new(crashed.clone()), NAME, options).unwrap());
    assert_eq!(crashed.names().unwrap(), before);

    let deferred = Engine::open_deferred(Arc::new(crashed.clone()), NAME, options).unwrap();
    assert_eq!(crashed.names().unwrap(), before);
    deferred.finish_open().unwrap();
    let left = segment_files(&crashed, NAME).unwrap();
    assert_eq!(
        left.iter().find(|sequence| **sequence <= damaged),
        None,
        "the log that no longer chains to the damaged segment {damaged} is still there"
    );
    assert!(left.contains(&(damaged + 1)), "{left:?}");
    assert_eq!(everything(&deferred).unwrap(), committed);
}

#[derive(Clone, Debug)]
struct StuckSegments {
    fs: SimFs,
    refusal: Arc<std::sync::Mutex<Option<io::ErrorKind>>>,
}

impl FileSystem for StuckSegments {
    type File = <SimFs as FileSystem>::File;

    fn create(&self, name: &str, size: BlockSize) -> io::Result<Self::File> {
        self.fs.create(name, size)
    }

    fn open(&self, name: &str, size: BlockSize) -> io::Result<Self::File> {
        self.fs.open(name, size)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.fs.rename(from, to)
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        match *self.refusal.lock().unwrap() {
            Some(io::ErrorKind::NotFound) if name.contains("-wal-") => {
                self.fs.remove(name)?;
                self.fs.remove(name)
            }
            Some(kind) if name.contains("-wal-") => Err(io::Error::from(kind)),
            _ => self.fs.remove(name),
        }
    }

    fn names(&self) -> io::Result<Vec<String>> {
        self.fs.names()
    }

    fn sync_names(&self) -> io::Result<()> {
        self.fs.sync_names()
    }
}

#[test]
fn a_log_segment_that_cannot_be_removed_refuses_no_commit_and_goes_at_the_next_open() {
    for checkpoint in [CheckpointMode::Inline, CheckpointMode::Background] {
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::NotFound] {
            let fs = StuckSegments {
                fs: SimFs::new(),
                refusal: Arc::new(std::sync::Mutex::new(Some(kind))),
            };
            let engine = Engine::open(Arc::new(fs.clone()), NAME, tiny(checkpoint)).unwrap();

            fill(&engine, 60);
            engine.shared.wait_for_checkpoint();
            fill(&engine, 20);
            engine.checkpoint().unwrap();
            engine.compact().unwrap();
            fill(&engine, 1);
            let committed = everything(&engine).unwrap();
            *fs.refusal.lock().unwrap() = None;
            engine.close().unwrap();

            let reopened = Engine::open(Arc::new(fs.fs.clone()), NAME, tiny(checkpoint)).unwrap();
            assert_eq!(everything(&reopened).unwrap(), committed);
            assert_eq!(segment_files(&fs.fs, NAME).unwrap().len(), 1);
            reopened.close().unwrap();
            assert_eq!(fs.fs.names().unwrap(), [NAME], "{checkpoint:?} {kind:?}");
        }
    }
}

#[test]
fn the_checkpoint_thread_frees_a_frozen_memtable_that_a_commit_held_last() {
    let engine = Engine::open(
        Arc::new(SimFs::new()),
        NAME,
        manual(CheckpointMode::Background),
    )
    .unwrap();
    fill(&engine, 4);
    engine.keep_retired(true);
    let checkpoint_held = lock(&engine.shared.durable);
    engine.start_checkpoint(&mut lock(&engine.shared.writer));
    let frozen = {
        let published = lock(&engine.shared.published);
        Arc::downgrade(published.view.layers.frozen.as_ref().unwrap())
    };
    let mut write = engine.begin_write().unwrap();
    write.put(Table::Nodes, b"late", b"v").unwrap();
    drop(checkpoint_held);
    engine.shared.wait_for_checkpoint();
    engine.shared.drop_segments(&mut write.writer);

    write.commit().unwrap();

    assert!(
        frozen.upgrade().is_some(),
        "the commit freed the frozen memtable"
    );
    engine.keep_retired(false);
    let deadline = Instant::now() + Duration::from_secs(5);
    while frozen.strong_count() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(frozen.strong_count(), 0);
    let read = engine.begin_read().unwrap();
    assert_eq!(
        read.get(Table::Nodes, b"late").unwrap().as_deref(),
        Some(&b"v"[..])
    );
}

#[test]
fn the_engine_opens_on_a_directory_and_in_memory() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizo");
    let engine = crate::engine::any_fs::open_path(&path, EngineOptions::default()).unwrap();
    fill(&engine, 3);
    let expected = everything(&engine).unwrap();
    drop(engine);
    let names: Vec<String> = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["graph.rhizo"]);
    let engine = crate::engine::any_fs::open_path(&path, EngineOptions::default()).unwrap();
    assert_eq!(everything(&engine).unwrap(), expected);
    engine.check().unwrap();
    let memory = crate::engine::any_fs::in_memory(EngineOptions::default()).unwrap();
    fill(&memory, 3);
    assert_eq!(everything(&memory).unwrap(), expected);
}

fn put_round(write: &mut impl WriteTransaction, round: u64) {
    for item in 0..100u64 {
        write
            .put(
                Table::Nodes,
                &(round * 100 + item).to_be_bytes(),
                &[7u8; 40],
            )
            .unwrap();
    }
}

fn probe_earlier_commits_while_checkpointing(checkpoint: CheckpointMode, rounds: u64) -> u64 {
    let options = EngineOptions {
        memtable_limit: 64 << 10,
        ..tiny(checkpoint)
    };
    let engine = Engine::open(Arc::new(MemFs::default()), NAME, options).unwrap();
    let mut missing = 0;
    for round in 0..rounds {
        let mut write = engine.begin_write().unwrap();
        for step in 0..8u64 {
            if round == 0 {
                break;
            }
            let probe =
                (round.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 7).wrapping_add(step * 977) % round;
            if write
                .get(Table::Nodes, &(probe * 100).to_be_bytes())
                .unwrap()
                .is_none()
            {
                missing += 1;
            }
        }
        put_round(&mut write, round);
        write.commit().unwrap();
    }
    missing
}

fn range_deletes_across_checkpoints_then_reopen(checkpoint: CheckpointMode, rounds: u64) -> usize {
    let fs = Arc::new(MemFs::default());
    let options = EngineOptions {
        memtable_limit: 64 << 10,
        ..tiny(checkpoint)
    };
    {
        let engine = Engine::open(Arc::clone(&fs), NAME, options).unwrap();
        for round in 0..rounds {
            let mut write = engine.begin_write().unwrap();
            put_round(&mut write, round);
            if round >= 3 {
                let old = round - 3;
                write
                    .delete_range(
                        Table::Nodes,
                        &(old * 100).to_be_bytes(),
                        &((old + 1) * 100).to_be_bytes(),
                    )
                    .unwrap();
            }
            write.commit().unwrap();
        }
    }
    let engine = Engine::open(fs, NAME, options).unwrap();
    engine.check().unwrap();
    let read = engine.begin_read().unwrap();
    read.scan_prefix(Table::Nodes, &[]).unwrap().len()
}

fn race_rounds() -> u64 {
    u64::from(test_scale::cases(6000)).min(60_000)
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_writer_sees_every_earlier_commit_while_checkpoints_publish() {
    for checkpoint in [CheckpointMode::Background, CheckpointMode::Inline] {
        assert_eq!(
            probe_earlier_commits_while_checkpointing(checkpoint, race_rounds()),
            0,
            "{checkpoint:?}"
        );
    }
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn range_deletes_stay_deleted_across_checkpoints_and_a_reopen() {
    for checkpoint in [CheckpointMode::Background, CheckpointMode::Inline] {
        assert_eq!(
            range_deletes_across_checkpoints_then_reopen(checkpoint, race_rounds()),
            300,
            "{checkpoint:?}"
        );
    }
}

#[test]
fn a_checkpoint_that_meets_a_damaged_page_reports_corruption_from_then_on() {
    let fs = SimFs::new();
    let options = EngineOptions {
        memtable_limit: u64::MAX,
        wal_limit: u64::MAX,
        ..tiny(CheckpointMode::Inline)
    };
    let engine = Engine::open(Arc::new(fs.clone()), NAME, options).unwrap();
    fill(&engine, 3);
    engine.checkpoint().unwrap();
    let extents = engine.extents();
    let catalog = engine.header().catalog;
    drop(engine);
    let extent = extents.entries[&catalog.extent()];
    let file = fs.open(NAME, block_size().unwrap()).unwrap();
    for block in 0..catalog.block() {
        let at = physical_block(extent.slot, block).unwrap();
        let mut bytes = vec![0; BLOCK];
        file.read(at, &mut bytes).unwrap();
        bytes[100] ^= 1;
        file.write(at, &bytes).unwrap();
    }
    let engine = Engine::open(Arc::new(fs.clone()), NAME, options).unwrap();
    fill(&engine, 1);
    let error = engine.checkpoint().unwrap_err();
    assert!(error.is_corrupt(), "{error}");
    let refused = engine.begin_write().map(drop).unwrap_err();
    assert!(refused.is_corrupt(), "{refused}");
}

fn file_bytes(fs: &SimFs) -> u64 {
    fs.open(NAME, block_size().unwrap())
        .unwrap()
        .block_count()
        .unwrap()
        * BLOCK as u64
}

fn churn(engine: &impl Storage, rounds: u32) {
    for round in 0..rounds {
        let mut write = engine.begin_write().unwrap();
        for item in 0..300u32 {
            let key = (item * 13 + round * 7) % 2000;
            let length = [20, 300, 2000][(item % 3) as usize];
            write
                .put(Table::Nodes, &key.to_be_bytes(), &vec![round as u8; length])
                .unwrap();
        }
        write
            .delete_range(
                Table::Nodes,
                &(round % 2000).to_be_bytes(),
                &(round % 2000 + 20).to_be_bytes(),
            )
            .unwrap();
        write.commit().unwrap();
    }
}

#[test]
fn compacting_shrinks_the_file_to_its_live_data_and_keeps_every_entry() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, tiny(CheckpointMode::Inline)).unwrap();
    churn(&engine, 60);
    let expected = everything(&engine).unwrap();
    let before = file_bytes(&fs);
    engine.compact().unwrap();
    let report = engine.check().unwrap();
    let after = file_bytes(&fs);
    assert_eq!(everything(&engine).unwrap(), expected);
    let live = report.live_blocks * BLOCK as u64;
    let extents = engine.extents();
    assert_eq!(
        extents.entries.len() as u64,
        extents.next_slot,
        "compacting left free slots"
    );
    let extent_bytes = u64::from(crate::engine::layout::EXTENT_BLOCKS) * BLOCK as u64;
    assert!(extents.entries.len() as u64 <= 3 + live / extent_bytes);
    assert!(after < before, "compacting left {after} of {before} bytes");
    churn(&engine, 5);
    let expected = everything(&engine).unwrap();
    let crashed = fs.crash(Crash::DropUnsynced);
    drop(engine);
    let engine = Engine::open(Arc::new(crashed), NAME, EngineOptions::default()).unwrap();
    assert_eq!(everything(&engine).unwrap(), expected);
    engine.check().unwrap();
}

// ast-grep-ignore
// Commits values on both sides of the inline limit and of a block, compacts them, and then overwrites, deletes, and adds values and a table that no checkpoint holds yet, returning every entry.
fn commits_beside_a_compacted_tree(engine: &Engine<SimFs>) -> Vec<Entry> {
    let value = |item: u32, round: u8| {
        let length = [20, 1024, 1025, 5000][(item % 4) as usize];
        vec![round; length]
    };
    let mut write = engine.begin_write().unwrap();
    for item in 0..400u32 {
        write
            .put(Table::Nodes, &item.to_be_bytes(), &value(item, 1))
            .unwrap();
    }
    write.commit().unwrap();
    engine.compact().unwrap();
    let mut write = engine.begin_write().unwrap();
    for item in (0..400u32).step_by(3) {
        write
            .put(Table::Nodes, &item.to_be_bytes(), &value(item + 1, 2))
            .unwrap();
    }
    for item in (1..400u32).step_by(5) {
        write.delete(Table::Nodes, &item.to_be_bytes()).unwrap();
    }
    for item in 400..450u32 {
        write
            .put(Table::Nodes, &item.to_be_bytes(), &value(item, 3))
            .unwrap();
        write
            .put(Table::Relationships, &item.to_be_bytes(), &value(item, 4))
            .unwrap();
    }
    write.commit().unwrap();
    everything(engine).unwrap()
}

#[test]
fn a_compaction_writes_the_commits_no_checkpoint_holds_with_the_tree() {
    let fs = SimFs::new();
    let options = EngineOptions {
        checkpoint: CheckpointMode::Inline,
        ..EngineOptions::default()
    };
    let engine = Engine::open(Arc::new(fs.clone()), NAME, options).unwrap();
    let expected = commits_beside_a_compacted_tree(&engine);
    engine.compact().unwrap();
    engine.check().unwrap();
    assert_eq!(everything(&engine).unwrap(), expected);
    engine.compact().unwrap();
    assert_eq!(everything(&engine).unwrap(), expected);
    let crashed = fs.crash(Crash::DropUnsynced);
    drop(engine);
    let engine = Engine::open(Arc::new(crashed), NAME, EngineOptions::default()).unwrap();
    engine.check().unwrap();
    assert_eq!(everything(&engine).unwrap(), expected);
}

// ast-grep-ignore
// The first copy of a compaction alone in the file writes commits that no checkpoint holds, so a crash at any step of either copy keeps them all, from the log until a header that holds them is durable.
#[test]
fn a_compaction_that_dies_while_it_writes_the_commits_with_its_copy_loses_none() {
    let points = [
        ("table-copied", 1),
        ("table-copied", 2),
        ("table-copied", 3),
        ("header-written", 1),
        ("compacted", 1),
        ("header-written", 2),
        ("compacted", 2),
    ];
    let crashes = [
        Crash::DropUnsynced,
        Crash::KeepUnsynced,
        Crash::Reorder { seed: 1 },
        Crash::Reorder { seed: 2 },
    ];
    for ((point, hit), crash) in points
        .into_iter()
        .flat_map(|point| crashes.map(|crash| (point, crash)))
    {
        let fs = SimFs::new();
        let options = EngineOptions {
            checkpoint: CheckpointMode::Inline,
            ..EngineOptions::default()
        };
        let engine = Engine::open(Arc::new(fs.clone()), NAME, options).unwrap();
        let expected = commits_beside_a_compacted_tree(&engine);
        let crashed = Arc::new(Mutex::new(None));
        let dying = (fs.clone(), Arc::clone(&crashed));
        crash_point::die_at(Some((
            point,
            hit,
            Box::new(move || {
                let (fs, crashed) = dying;
                *crashed.lock().unwrap() = Some(fs.crash(crash));
                fs.fail_after(0, crate::engine::sim_fs::Failure::FromThenOn);
            }),
        )));
        let compacted = engine.compact();
        crash_point::die_at(None);
        let crashed = crashed.lock().unwrap().take();
        let crashed = crashed.unwrap_or_else(|| {
            panic!("the compaction never reached {point} at hit {hit}: {compacted:?}")
        });
        drop(engine);
        let engine = Engine::open(Arc::new(crashed), NAME, EngineOptions::default()).unwrap();
        engine.check().unwrap();
        assert_eq!(
            everything(&engine).unwrap(),
            expected,
            "a compaction that died at {point}, hit {hit}, in a crash {crash:?}, lost a commit"
        );
    }
}

#[test]
fn a_reader_holding_an_old_snapshot_through_a_compaction_reads_it_whole() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, tiny(CheckpointMode::Inline)).unwrap();
    churn(&engine, 30);
    let pinned = engine.begin_read().unwrap();
    let before = pinned.scan_prefix(Table::Nodes, &[]).unwrap();
    engine.compact().unwrap();
    churn(&engine, 30);
    engine.compact().unwrap();
    assert_eq!(pinned.scan_prefix(Table::Nodes, &[]).unwrap(), before);
    drop(pinned);
    let grown = file_bytes(&fs);
    engine.compact().unwrap();
    assert!(file_bytes(&fs) < grown);
    engine.check().unwrap();
}

#[test]
fn compactions_while_a_snapshot_is_pinned_copy_its_data_at_most_once() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, tiny(CheckpointMode::Inline)).unwrap();
    churn(&engine, 60);
    engine.compact().unwrap();
    let expected = everything(&engine).unwrap();
    let pinned = engine.pin().unwrap();
    engine.compact().unwrap();
    let once = file_bytes(&fs);
    for _ in 0..4 {
        engine.compact().unwrap();
    }
    let held = file_bytes(&fs);
    assert_eq!(
        held, once,
        "compacting again while a snapshot was pinned grew the file from {once} to {held} bytes"
    );
    assert_eq!(everything(&engine).unwrap(), expected);
    drop(pinned);
    engine.compact().unwrap();
    assert!(file_bytes(&fs) < held);
    engine.check().unwrap();
}

#[test]
fn overwriting_the_same_keys_keeps_the_file_bounded() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, tiny(CheckpointMode::Inline)).unwrap();
    churn(&engine, 40);
    let early = file_bytes(&fs);
    churn(&engine, 160);
    let late = file_bytes(&fs);
    assert!(
        late < early * 3,
        "the file grew from {early} to {late} bytes rewriting the same keys"
    );
    engine.check().unwrap();
}

fn load_then_keep_survivors(engine: &Engine<SimFs>, rounds: u32) {
    let key = |round: u32, item: u32| (round * 200 + item).to_be_bytes();
    for round in 0..rounds {
        let mut write = engine.begin_write().unwrap();
        for item in 0..200 {
            write
                .put(Table::Nodes, &key(round, item), &[round as u8; 300])
                .unwrap();
        }
        write.commit().unwrap();
    }
    let mut write = engine.begin_write().unwrap();
    for round in 0..rounds {
        for item in (0..200).filter(|item| item % 50 != 0) {
            write.delete(Table::Nodes, &key(round, item)).unwrap();
        }
    }
    write.commit().unwrap();
    engine.checkpoint().unwrap();
}

fn file_and_live_bytes_after_most_is_deleted(reclaim_slack: u64) -> (u64, u64) {
    let fs = SimFs::new();
    let options = EngineOptions {
        reclaim_slack,
        memtable_limit: 256 << 10,
        wal_limit: 1 << 20,
        ..tiny(CheckpointMode::Inline)
    };
    let engine = Engine::open(Arc::new(fs.clone()), NAME, options).unwrap();
    load_then_keep_survivors(&engine, 400);
    let live = engine.check().unwrap().live_blocks * BLOCK as u64;
    assert_eq!(
        everything(&engine).unwrap().len(),
        400 * 4,
        "every survivor"
    );
    (file_bytes(&fs), live)
}

#[test]
fn checkpoints_compact_a_file_whose_free_space_outgrows_its_live_data() {
    let slack = tiny(CheckpointMode::Inline).reclaim_slack;
    let extent = u64::from(crate::engine::layout::EXTENT_BLOCKS) * BLOCK as u64;
    let bound = |live: u64| 2 * live + slack + 4 * extent;
    let (kept, kept_live) = file_and_live_bytes_after_most_is_deleted(u64::MAX);
    assert!(
        kept > bound(kept_live),
        "without reclaiming, the deletes leave {kept} bytes for {kept_live} live"
    );
    let (reclaimed, live) = file_and_live_bytes_after_most_is_deleted(slack);
    assert!(
        reclaimed <= bound(live),
        "the file holds {reclaimed} bytes for {live} live bytes"
    );
}

#[test]
fn a_database_file_open_on_disk_refuses_a_second_open_until_it_closes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph");
    let first = crate::engine::any_fs::open_path(&path, EngineOptions::default()).unwrap();
    let error = crate::engine::any_fs::open_path(&path, EngineOptions::default()).unwrap_err();
    assert!(
        matches!(&error, EngineError::Io(io) if io.kind() == io::ErrorKind::WouldBlock),
        "{error:?}"
    );
    drop(first);
    crate::engine::any_fs::open_path(&path, EngineOptions::default()).unwrap();
}

#[test]
fn an_empty_file_without_a_log_opens_as_a_new_database_and_a_short_one_does_not() {
    let directory = tempfile::tempdir().unwrap();
    let empty = directory.path().join("empty");
    std::fs::write(&empty, b"").unwrap();
    let engine = crate::engine::any_fs::open_path(&empty, EngineOptions::default()).unwrap();
    let mut tx = engine.begin_write().unwrap();
    tx.put(Table::Metadata, b"k", b"v").unwrap();
    tx.commit().unwrap();
    drop(engine);
    let engine = crate::engine::any_fs::open_path(&empty, EngineOptions::default()).unwrap();
    assert_eq!(
        engine
            .begin_read()
            .unwrap()
            .get(Table::Metadata, b"k")
            .unwrap(),
        Some(b"v".to_vec())
    );
    let short = directory.path().join("short");
    std::fs::write(&short, [7_u8; 100]).unwrap();
    assert!(crate::engine::any_fs::open_path(&short, EngineOptions::default()).is_err());
    assert_eq!(std::fs::read(&short).unwrap(), [7_u8; 100]);
}

fn names_in(directory: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn a_staging_file_left_by_an_interrupted_open_is_reused_or_removed_and_never_replaces_a_database() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph");
    std::fs::write(directory.path().join(".graph.creating"), [9_u8; 5_000]).unwrap();
    let engine = crate::engine::any_fs::open_path(&path, EngineOptions::default()).unwrap();
    let mut tx = engine.begin_write().unwrap();
    tx.put(Table::Metadata, b"k", b"v").unwrap();
    tx.commit().unwrap();
    drop(engine);
    assert_eq!(names_in(directory.path()), ["graph"]);
    std::fs::write(directory.path().join(".graph.creating"), [9_u8; 5_000]).unwrap();
    let engine = crate::engine::any_fs::open_path(&path, EngineOptions::default()).unwrap();
    assert_eq!(
        engine
            .begin_read()
            .unwrap()
            .get(Table::Metadata, b"k")
            .unwrap(),
        Some(b"v".to_vec())
    );
    drop(engine);
    assert_eq!(names_in(directory.path()), ["graph"]);
}

#[test]
fn opens_racing_to_create_a_database_share_one_file_and_lose_no_commit() {
    for _ in 0..50 {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph");
        let opened: Vec<_> = std::thread::scope(|scope| {
            let openers: Vec<_> = (0..8_u8)
                .map(|opener| {
                    let path = &path;
                    scope.spawn(move || {
                        let engine =
                            crate::engine::any_fs::open_path(path, EngineOptions::default())
                                .ok()?;
                        let mut tx = engine.begin_write().unwrap();
                        tx.put(Table::Metadata, &[opener], b"v").unwrap();
                        tx.commit().unwrap();
                        Some(opener)
                    })
                })
                .collect();
            openers
                .into_iter()
                .filter_map(|opener| opener.join().unwrap())
                .collect()
        });
        assert!(!opened.is_empty());
        let engine = crate::engine::any_fs::open_path(&path, EngineOptions::default()).unwrap();
        let read = engine.begin_read().unwrap();
        for opener in opened {
            assert_eq!(
                read.get(Table::Metadata, &[opener]).unwrap(),
                Some(b"v".to_vec())
            );
        }
        drop(read);
        drop(engine);
        assert_eq!(names_in(directory.path()), ["graph"]);
    }
}

fn load_items(engine: &Engine<SimFs>, round: u32) {
    for batch in 0..12u32 {
        let mut write = engine.begin_write().unwrap();
        for item in 0..250u32 {
            let key = batch * 250 + item;
            let length = [40, 400, 1500][(key % 3) as usize];
            write
                .put(Table::Nodes, &key.to_be_bytes(), &vec![round as u8; length])
                .unwrap();
        }
        write.commit().unwrap();
        engine.checkpoint().unwrap();
    }
}

fn delete_items(engine: &Engine<SimFs>) {
    let mut write = engine.begin_write().unwrap();
    write.delete_range(Table::Nodes, &[], &[0xFF; 5]).unwrap();
    write.commit().unwrap();
    engine.checkpoint().unwrap();
}

fn without_compaction() -> EngineOptions {
    EngineOptions {
        reclaim_slack: u64::MAX,
        ..manual(CheckpointMode::Inline)
    }
}

#[test]
fn loading_deleting_and_loading_again_keeps_the_file_near_one_load() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, without_compaction()).unwrap();
    let mut write = engine.begin_write().unwrap();
    write.put(Table::Metadata, b"version", b"1").unwrap();
    write.commit().unwrap();
    load_items(&engine, 0);
    let one_load = file_bytes(&fs);
    let mut largest = 0;
    for round in 1..8 {
        delete_items(&engine);
        engine.check().unwrap();
        load_items(&engine, round);
        engine.check().unwrap();
        largest = largest.max(file_bytes(&fs));
    }
    let extent = u64::from(crate::engine::layout::EXTENT_BLOCKS) * BLOCK as u64;
    assert!(
        largest <= one_load + extent,
        "one load takes {one_load} bytes, but loading again grew the file to {largest}"
    );
    assert_eq!(everything(&engine).unwrap().len(), 3001);
}

#[test]
fn rewriting_a_third_of_the_keys_at_every_checkpoint_keeps_the_file_near_its_live_data() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, without_compaction()).unwrap();
    load_items(&engine, 0);
    let mut sizes = Vec::new();
    for round in 1..40u32 {
        let mut write = engine.begin_write().unwrap();
        for key in (0..3000u32).filter(|key| key % 3 == round % 3) {
            let length = [40, 400, 1500][((key + round) % 3) as usize];
            write
                .put(Table::Nodes, &key.to_be_bytes(), &vec![round as u8; length])
                .unwrap();
        }
        write.commit().unwrap();
        engine.checkpoint().unwrap();
        sizes.push(file_bytes(&fs));
    }
    let live = engine.check().unwrap().live_blocks * BLOCK as u64;
    let extent = u64::from(crate::engine::layout::EXTENT_BLOCKS) * BLOCK as u64;
    let largest = sizes.iter().max().copied().unwrap_or(0);
    assert!(
        largest <= 2 * live + extent,
        "the file reached {largest} bytes for {live} live bytes: {sizes:?}"
    );
}

#[test]
fn a_copy_that_fails_on_a_full_device_leaves_no_log_segment() {
    let source = Engine::open(Arc::new(SimFs::new()), NAME, tiny(CheckpointMode::Inline)).unwrap();
    let mut write = source.begin_write().unwrap();
    for key in 0..1000u32 {
        write
            .put(Table::NodeChunks, &key.to_be_bytes(), &[7; 1000])
            .unwrap();
    }
    write.commit().unwrap();
    let target = SimFs::new();
    target.set_capacity(Some(256 << 10));
    let snapshot = source.begin_read().unwrap();

    let copied = crate::engine::any_fs::write_copy_on(&snapshot, Arc::new(target.clone()), NAME);

    assert!(copied.is_err());
    assert_eq!(target.names().unwrap(), [NAME]);
}

#[test]
fn a_catalog_that_claims_slots_far_past_the_end_of_the_file_opens_without_them() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, manual(CheckpointMode::Inline)).unwrap();
    fill(&engine, 4);
    engine.checkpoint().unwrap();
    let claimed = 1 << 16;
    lock(&engine.shared.durable).extents.next_slot = claimed;
    lock(&engine.shared.quarantine).insert(claimed - 1, u64::MAX);
    fill(&engine, 1);
    engine.checkpoint().unwrap();
    assert_eq!(engine.extents().next_slot, claimed);
    let expected = everything(&engine).unwrap();
    drop(engine);

    let engine = Engine::open(Arc::new(fs.clone()), NAME, manual(CheckpointMode::Inline)).unwrap();

    assert!(
        engine.extents().next_slot < 16,
        "{}",
        engine.extents().next_slot
    );
    fill(&engine, 1);
    engine.checkpoint().unwrap();
    engine.check().unwrap();
    assert!(everything(&engine).unwrap().len() >= expected.len());
}

#[test]
fn a_compaction_that_a_reader_would_hinder_waits_for_it_on_the_checkpoint_thread() {
    let fs = SimFs::new();
    let options = EngineOptions {
        memtable_limit: 256 << 10,
        wal_limit: 1 << 20,
        ..tiny(CheckpointMode::Background)
    };
    let engine = Engine::open(Arc::new(fs.clone()), NAME, options).unwrap();
    let key = |round: u32, item: u32| (round * 200 + item).to_be_bytes();
    for round in 0..400 {
        let mut write = engine.begin_write().unwrap();
        for item in 0..200 {
            write
                .put(Table::Nodes, &key(round, item), &[round as u8; 300])
                .unwrap();
        }
        write.commit().unwrap();
    }
    engine.shared.wait_for_checkpoint();
    let loaded = file_bytes(&fs);
    let pinned = engine.begin_read().unwrap();
    let mut write = engine.begin_write().unwrap();
    for round in 0..400 {
        for item in (0..200).filter(|item| item % 50 != 0) {
            write.delete(Table::Nodes, &key(round, item)).unwrap();
        }
    }
    write.commit().unwrap();
    engine.shared.wait_for_checkpoint();

    assert!(
        file_bytes(&fs) <= loaded + loaded / 8,
        "a compaction under a reader grew the file from {loaded} to {} bytes",
        file_bytes(&fs)
    );
    assert_eq!(
        pinned.scan_prefix(Table::Nodes, &[]).unwrap().len(),
        400 * 200
    );
    drop(pinned);
    let deadline = Instant::now() + Duration::from_secs(10);
    while file_bytes(&fs) > loaded / 4 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        file_bytes(&fs) <= loaded / 4,
        "the file kept {} of {loaded} bytes once the reader was gone",
        file_bytes(&fs)
    );
    assert_eq!(everything(&engine).unwrap().len(), 400 * 4);
    engine.check().unwrap();
}

#[derive(Debug, Default)]
struct Gate {
    state: std::sync::Mutex<(bool, bool, bool)>,
    changed: std::sync::Condvar,
}

impl Gate {
    fn pass(&self) {
        let mut state = self.state.lock().unwrap();
        if !state.0 {
            return;
        }
        state.0 = false;
        state.1 = true;
        self.changed.notify_all();
        while !state.2 {
            state = self.changed.wait(state).unwrap();
        }
    }

    fn arm(&self) {
        *self.state.lock().unwrap() = (true, false, false);
    }

    fn wait_until_held(&self) {
        let mut state = self.state.lock().unwrap();
        while !state.1 {
            state = self.changed.wait(state).unwrap();
        }
    }

    fn open(&self) {
        self.state.lock().unwrap().2 = true;
        self.changed.notify_all();
    }
}

#[derive(Debug)]
struct GatedFile {
    file: <SimFs as FileSystem>::File,
    gate: Arc<Gate>,
}

impl BlockFile for GatedFile {
    fn held_elsewhere(&self) -> io::Result<bool> {
        self.file.held_elsewhere()
    }

    fn identity(&self) -> io::Result<(u64, u128)> {
        self.file.identity()
    }

    fn read(&self, first: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.gate.pass();
        self.file.read(first, buffer)
    }

    fn write(&self, first: u64, buffer: &[u8]) -> io::Result<()> {
        self.file.write(first, buffer)
    }

    fn block_count(&self) -> io::Result<u64> {
        self.file.block_count()
    }

    fn is_empty(&self) -> io::Result<bool> {
        self.file.is_empty()
    }

    fn lock(&self) -> io::Result<()> {
        self.file.lock()
    }

    fn lock_shared(&self) -> io::Result<()> {
        self.file.lock_shared()
    }

    fn set_block_count(&self, count: u64) -> io::Result<()> {
        self.file.set_block_count(count)
    }

    fn sync(&self) -> io::Result<()> {
        self.file.sync()
    }
}

#[derive(Clone, Debug)]
struct GatedFs {
    fs: SimFs,
    gate: Arc<Gate>,
}

impl FileSystem for GatedFs {
    type File = GatedFile;

    fn create(&self, name: &str, size: BlockSize) -> io::Result<GatedFile> {
        Ok(GatedFile {
            file: self.fs.create(name, size)?,
            gate: Arc::clone(&self.gate),
        })
    }

    fn open(&self, name: &str, size: BlockSize) -> io::Result<GatedFile> {
        Ok(GatedFile {
            file: self.fs.open(name, size)?,
            gate: Arc::clone(&self.gate),
        })
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.fs.rename(from, to)
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        self.fs.remove(name)
    }

    fn names(&self) -> io::Result<Vec<String>> {
        self.fs.names()
    }

    fn sync_names(&self) -> io::Result<()> {
        self.fs.sync_names()
    }
}

#[test]
fn a_checkpoint_does_not_wait_for_a_check_that_is_reading_the_file() {
    let gate = Arc::new(Gate::default());
    let fs = GatedFs {
        fs: SimFs::new(),
        gate: Arc::clone(&gate),
    };
    let engine =
        Arc::new(Engine::open(Arc::new(fs), NAME, manual(CheckpointMode::Inline)).unwrap());
    fill(&*engine, 40);
    engine.checkpoint().unwrap();
    let mut cold = engine.begin_write().unwrap();
    cold.put(Table::Nodes, b"cold", b"v").unwrap();
    cold.commit().unwrap();
    gate.arm();
    let checking = {
        let engine = Arc::clone(&engine);
        std::thread::spawn(move || engine.check().map(|report| report.pages))
    };
    gate.wait_until_held();

    let (done, finished) = std::sync::mpsc::channel();
    let checkpointing = {
        let engine = Arc::clone(&engine);
        std::thread::spawn(move || {
            let outcome = engine.checkpoint();
            let _ = done.send(());
            outcome
        })
    };
    let waited = finished.recv_timeout(Duration::from_secs(5));
    gate.open();

    assert!(waited.is_ok(), "the checkpoint waited for the check");
    checkpointing.join().unwrap().unwrap();
    assert!(checking.join().unwrap().unwrap() > 0);
    engine.check().unwrap();
}

fn caching_values(checkpoint: CheckpointMode) -> EngineOptions {
    EngineOptions {
        cache_bytes: 64 << 20,
        ..tiny(checkpoint)
    }
}

#[test]
fn reading_long_values_again_reads_them_from_the_cache() {
    let options = EngineOptions {
        cache_bytes: 16 << 20,
        ..manual(CheckpointMode::Inline)
    };
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, options).unwrap();
    let mut write = engine.begin_write().unwrap();
    for item in 0..50u32 {
        write
            .put(Table::Nodes, &item.to_be_bytes(), &vec![item as u8; 3000])
            .unwrap();
    }
    write.commit().unwrap();
    engine.checkpoint().unwrap();
    let read_all = || {
        let read = engine.begin_read().unwrap();
        for item in 0..50u32 {
            let value = read.get(Table::Nodes, &item.to_be_bytes()).unwrap();
            assert_eq!(value, Some(vec![item as u8; 3000]));
        }
        let mut seen = 0;
        read.visit_prefix(Table::Nodes, &[], |_, value| {
            assert_eq!(value.len(), 3000);
            seen += 1;
            Ok::<_, StorageError>(())
        })
        .unwrap();
        assert_eq!(seen, 50);
    };
    read_all();
    let before = fs.operations();
    read_all();
    assert_eq!(
        fs.operations(),
        before,
        "a second read of the same values read the file"
    );
}

#[test]
fn cached_long_values_follow_overwrites_through_block_reuse_compaction_and_a_crash() {
    let fs = SimFs::new();
    let engine = Engine::open(
        Arc::new(fs.clone()),
        NAME,
        caching_values(CheckpointMode::Inline),
    )
    .unwrap();
    let mut model = std::collections::BTreeMap::new();
    for round in 0..60u32 {
        let mut write = engine.begin_write().unwrap();
        for item in 0..40u32 {
            let key = (item * 13 + round * 7) % 120;
            let length = [1500, 3000, 9000][((item + round) % 3) as usize];
            let value = vec![(round * 3 + item) as u8; length];
            write.put(Table::Nodes, &key.to_be_bytes(), &value).unwrap();
            model.insert(key.to_be_bytes().to_vec(), value);
        }
        write.commit().unwrap();
        if round % 10 == 9 {
            engine.compact().unwrap();
        }
        let read = engine.begin_read().unwrap();
        for (key, value) in &model {
            assert_eq!(
                read.get(Table::Nodes, key).unwrap().as_ref(),
                Some(value),
                "round {round}"
            );
        }
    }
    let expected: Vec<Entry> = model.into_iter().collect();
    assert_eq!(everything(&engine).unwrap(), expected);
    engine.check().unwrap();
    let crashed = fs.crash(Crash::DropUnsynced);
    drop(engine);
    let engine = Engine::open(
        Arc::new(crashed),
        NAME,
        caching_values(CheckpointMode::Inline),
    )
    .unwrap();
    assert_eq!(everything(&engine).unwrap(), expected);
    assert_eq!(everything(&engine).unwrap(), expected);
    engine.check().unwrap();
}

#[test]
fn a_read_only_engine_starts_no_checkpoint_thread_even_with_background_checkpoints() {
    let fs = Arc::new(SimFs::new());
    let options = tiny(CheckpointMode::Background);
    let writer = Engine::open(Arc::clone(&fs), NAME, options).unwrap();
    assert!(writer.worker.is_some());
    let mut write = writer.begin_write().unwrap();
    write.put(Table::Metadata, b"key", b"value").unwrap();
    write.commit().unwrap();
    let crashed = Arc::new(fs.crash(Crash::KeepUnsynced));
    drop(writer);
    for fs in [fs, crashed] {
        let engine = Engine::open_read_only(fs, NAME, options).unwrap();
        assert!(engine.worker.is_none() && engine.jobs.is_none());
        assert_eq!(
            engine
                .begin_read()
                .unwrap()
                .get(Table::Metadata, b"key")
                .unwrap(),
            Some(b"value".to_vec())
        );
    }
}

fn mem_image(fs: &MemFs) -> BTreeMap<String, Vec<u8>> {
    let sector = BlockSize::new(512).unwrap();
    fs.names()
        .unwrap()
        .into_iter()
        .map(|name| {
            let file = fs.open(&name, sector).unwrap();
            let mut bytes = vec![0; file.block_count().unwrap() as usize * 512];
            file.read(0, &mut bytes).unwrap();
            (name, bytes)
        })
        .collect()
}

#[test]
fn a_read_only_engine_writes_nothing_on_a_file_system_that_would_let_it() {
    for unclean in [false, true] {
        let fs = Arc::new(MemFs::default());
        let writer = Engine::open(Arc::clone(&fs), NAME, tiny(CheckpointMode::Inline)).unwrap();
        let mut write = writer.begin_write().unwrap();
        write.put(Table::Metadata, b"key", b"value").unwrap();
        write.commit().unwrap();
        if unclean {
            std::mem::forget(writer);
        } else {
            drop(writer);
        }
        let before = mem_image(&fs);
        let engine =
            Engine::open_read_only(Arc::clone(&fs), NAME, tiny(CheckpointMode::Inline)).unwrap();
        assert_eq!(
            engine
                .begin_read()
                .unwrap()
                .get(Table::Metadata, b"key")
                .unwrap(),
            Some(b"value".to_vec())
        );
        engine.check().unwrap();
        engine.close().unwrap();
        assert_eq!(mem_image(&fs), before, "unclean: {unclean}");
    }
}

#[derive(Clone, Debug)]
struct DiesBeforeSync {
    fs: SimFs,
    dead: Arc<AtomicBool>,
}

#[derive(Debug)]
struct DiesBeforeSyncFile {
    file: crate::engine::sim_fs::SimFile,
    dead: Arc<AtomicBool>,
}

fn died() -> io::Error {
    io::Error::other("the process died before its sync")
}

impl BlockFile for DiesBeforeSyncFile {
    fn held_elsewhere(&self) -> io::Result<bool> {
        self.file.held_elsewhere()
    }

    fn identity(&self) -> io::Result<(u64, u128)> {
        self.file.identity()
    }

    fn read(&self, first: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.file.read(first, buffer)
    }

    fn write(&self, first: u64, buffer: &[u8]) -> io::Result<()> {
        self.file.write(first, buffer)
    }

    fn block_count(&self) -> io::Result<u64> {
        self.file.block_count()
    }

    fn is_empty(&self) -> io::Result<bool> {
        self.file.is_empty()
    }

    fn lock(&self) -> io::Result<()> {
        self.file.lock()
    }

    fn lock_shared(&self) -> io::Result<()> {
        self.file.lock_shared()
    }

    fn set_block_count(&self, count: u64) -> io::Result<()> {
        self.file.set_block_count(count)
    }

    fn sync(&self) -> io::Result<()> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(died());
        }
        self.file.sync()
    }
}

impl FileSystem for DiesBeforeSync {
    type File = DiesBeforeSyncFile;

    fn create(&self, name: &str, size: BlockSize) -> io::Result<DiesBeforeSyncFile> {
        Ok(DiesBeforeSyncFile {
            file: self.fs.create(name, size)?,
            dead: Arc::clone(&self.dead),
        })
    }

    fn open(&self, name: &str, size: BlockSize) -> io::Result<DiesBeforeSyncFile> {
        Ok(DiesBeforeSyncFile {
            file: self.fs.open(name, size)?,
            dead: Arc::clone(&self.dead),
        })
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.fs.rename(from, to)
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        self.fs.remove(name)
    }

    fn names(&self) -> io::Result<Vec<String>> {
        self.fs.names()
    }

    fn sync_names(&self) -> io::Result<()> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(died());
        }
        self.fs.sync_names()
    }
}

#[test]
fn a_read_only_open_shows_no_commit_that_a_power_loss_after_it_would_lose() {
    let options = EngineOptions {
        segment_target: 1 << 20,
        ..tiny(CheckpointMode::Inline)
    };
    let sim = SimFs::new();
    let dead = Arc::new(AtomicBool::new(false));
    let fs = Arc::new(DiesBeforeSync {
        fs: sim.clone(),
        dead: Arc::clone(&dead),
    });
    let writer = Engine::open(fs, NAME, options).unwrap();
    let commit = |key: &[u8]| {
        let mut write = writer.begin_write().unwrap();
        write.put(Table::Metadata, key, b"value").unwrap();
        write.commit()
    };
    commit(b"synced").unwrap();
    dead.store(true, Ordering::SeqCst);
    assert!(commit(b"unsynced").is_err());
    drop(writer);
    let get = |engine: &Engine<SimFs>, key: &[u8]| {
        engine
            .begin_read()
            .unwrap()
            .get(Table::Metadata, key)
            .unwrap()
    };
    let reader = Engine::open_read_only(Arc::new(sim.clone()), NAME, options).unwrap();
    let seen = get(&reader, b"unsynced");
    assert!(get(&reader, b"synced").is_some());
    drop(reader);
    let after_power_loss = Arc::new(sim.crash(Crash::DropUnsynced));
    let recovered = Engine::open(after_power_loss, NAME, options).unwrap();
    assert_eq!(get(&recovered, b"unsynced"), seen);
    assert!(
        seen.is_some(),
        "the read-only open replayed the unsynced commit"
    );
}

// ast-grep-ignore
// Writes a header one generation past the file's newest into its slot without syncing it, as a process that died between a header's write and its sync leaves the file, and returns that generation.
fn write_an_unsynced_newer_header(fs: &SimFs) -> u64 {
    let file = fs.open(NAME, block_size().unwrap()).unwrap();
    let (header, retained) = read_header(&file).unwrap();
    let newer = Header {
        generation: header.generation + 1,
        ..header
    };
    file.write(newer.slot(), &newer.encode_with(&retained))
        .unwrap();
    newer.generation
}

fn newest_generation(fs: &SimFs) -> u64 {
    read_header(&fs.open(NAME, block_size().unwrap()).unwrap())
        .unwrap()
        .0
        .generation
}

#[test]
fn the_first_process_of_a_session_makes_the_header_it_loaded_durable_even_read_only() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    fill(&engine, 3);
    drop(engine);
    let loaded = write_an_unsynced_newer_header(&fs);
    let reader =
        Engine::open_read_only(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    assert!(
        reader.shared.session.is_some(),
        "the reader opened no session"
    );
    let crashed = fs.crash(Crash::DropUnsynced);
    drop(reader);
    assert_eq!(
        newest_generation(&crashed),
        loaded,
        "a power loss after the reader published the header it loaded lost that header"
    );
}

#[test]
fn a_writer_that_opens_alone_makes_the_header_it_loaded_durable() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    fill(&engine, 3);
    drop(engine);
    let loaded = write_an_unsynced_newer_header(&fs);
    let engine = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    let crashed = fs.crash(Crash::DropUnsynced);
    drop(engine);
    assert!(
        newest_generation(&crashed) >= loaded,
        "a power loss after a writer opened lost the header it loaded"
    );
}

// ast-grep-ignore
// A checkpoint in the background writes its header and syncs it a moment later; a release in that moment must hold the log for the peers of the header before it, which is all a crash then keeps.
#[test]
fn a_release_between_a_header_write_and_its_sync_keeps_the_log_the_synced_header_needs() {
    let options = EngineOptions {
        segment_target: 8192,
        memtable_limit: u64::MAX,
        wal_limit: u64::MAX,
        reclaim_slack: u64::MAX,
        checkpoint: CheckpointMode::Inline,
        ..EngineOptions::default()
    };
    let commit = |engine: &Engine<SimFs>, number: u64| {
        let mut write = engine.begin_write().unwrap();
        write
            .put(
                Table::Metadata,
                &(number % 50).to_be_bytes(),
                &[number as u8; 900],
            )
            .unwrap();
        write.commit().unwrap();
    };
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, options).unwrap();
    for number in 1..=20 {
        commit(&engine, number);
    }
    engine.acknowledge(b"peer", 20).unwrap();
    engine.checkpoint().unwrap();
    for number in 21..=40 {
        commit(&engine, number);
    }
    engine.checkpoint().unwrap();
    engine.acknowledge(b"peer", 40).unwrap();
    let synced = lock(&engine.shared.durable).header;
    let unsynced = Header {
        generation: synced.generation + 1,
        ..synced
    };
    let retained = Retained {
        from: engine.shared.log_first.load(Ordering::Relaxed),
        peers: vec![(b"peer".to_vec(), 40)],
    };
    engine
        .shared
        .pages
        .file()
        .write(unsynced.slot(), &unsynced.encode_with(&retained))
        .unwrap();
    commit(&engine, 41);
    let crashed = fs.crash(Crash::DropUnsynced);
    drop(engine);
    let engine = Engine::open(Arc::new(crashed), NAME, options).unwrap();
    for number in 42..=60 {
        commit(&engine, number);
    }
    engine.checkpoint().unwrap();
    commit(&engine, 61);
    let start = engine.log_start();
    assert!(
        start <= 21,
        "a release trusted a header that was never synced, and the log now starts at {start}"
    );
}

// ast-grep-ignore
// A checkpoint holds the durable state through its page writes and its header's sync, so a commit that releases the log after an acknowledgement must read the synced generation without waiting for it.
#[test]
fn a_commit_that_releases_the_log_does_not_wait_for_a_running_checkpoint() {
    let options = EngineOptions {
        segment_target: 8192,
        memtable_limit: u64::MAX,
        wal_limit: u64::MAX,
        reclaim_slack: u64::MAX,
        checkpoint: CheckpointMode::Background,
        ..EngineOptions::default()
    };
    let commit = |engine: &Engine<SimFs>, number: u64| {
        let mut write = engine.begin_write().unwrap();
        write
            .put(
                Table::Metadata,
                &(number % 50).to_be_bytes(),
                &[number as u8; 900],
            )
            .unwrap();
        write.commit().unwrap();
    };
    let engine = Arc::new(Engine::open(Arc::new(SimFs::new()), NAME, options).unwrap());
    for number in 1..=20 {
        commit(&engine, number);
    }
    engine.acknowledge(b"peer", 10).unwrap();
    engine.checkpoint().unwrap();
    for number in 21..=40 {
        commit(&engine, number);
    }
    engine.acknowledge(b"peer", 30).unwrap();
    let held = lock(&engine.shared.durable);
    let (done, finished) = std::sync::mpsc::channel();
    let committer = {
        let engine = Arc::clone(&engine);
        std::thread::spawn(move || {
            commit(&engine, 41);
            let _ = done.send(());
        })
    };
    let waited = finished.recv_timeout(std::time::Duration::from_secs(5));
    drop(held);
    committer.join().unwrap();
    assert!(
        waited.is_ok(),
        "a commit that released the log waited for the checkpoint's durable state"
    );
}

// ast-grep-ignore
// On Windows a read-only first process cannot sync, so it publishes the header it loaded as it found it; a writer that joins takes the published generation as durable, so it must make it so before it relies on it, which the header it writes and syncs at open does when it finds no tail.
#[test]
fn a_writer_that_joins_makes_the_header_a_read_only_first_process_published_durable() {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    fill(&engine, 3);
    drop(engine);
    let reader =
        Engine::open_read_only(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    let published = write_an_unsynced_newer_header(&fs);
    let (header, _) = read_header(&fs.open(NAME, block_size().unwrap()).unwrap()).unwrap();
    assert_eq!(header.generation, published);
    let session = reader.shared.session.as_ref().unwrap();
    session.lock_checkpoint(true).unwrap();
    reader.shared.publish_header(&header);
    session.unlock_checkpoint().unwrap();
    let writer = Engine::open_shared(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    let crashed = fs.crash(Crash::DropUnsynced);
    drop((writer, reader));
    assert!(
        newest_generation(&crashed) >= published,
        "a power loss after a writer joined lost the header the session published"
    );
}

// ast-grep-ignore
// A simulated volume that ignores letter case and keeps the case a file was made with, as macOS and Windows volumes do, so a test on any system can lay a file under another letter case of a name that the name then reaches.
struct IgnoringCase(SimFs);

impl IgnoringCase {
    fn held(&self, name: &str) -> std::io::Result<String> {
        Ok(self
            .0
            .names()?
            .into_iter()
            .find(|held| held.eq_ignore_ascii_case(name))
            .unwrap_or_else(|| name.to_owned()))
    }
}

impl FileSystem for IgnoringCase {
    type File = crate::engine::sim_fs::SimFile;

    fn create(&self, name: &str, size: BlockSize) -> std::io::Result<Self::File> {
        self.0.create(&self.held(name)?, size)
    }

    fn open(&self, name: &str, size: BlockSize) -> std::io::Result<Self::File> {
        self.0.open(&self.held(name)?, size)
    }

    fn rename(&self, from: &str, to: &str) -> std::io::Result<()> {
        self.0.rename(&self.held(from)?, &self.held(to)?)
    }

    fn remove(&self, name: &str) -> std::io::Result<()> {
        self.0.remove(&self.held(name)?)
    }

    fn names(&self) -> std::io::Result<Vec<String>> {
        self.0.names()
    }

    fn sync_names(&self) -> std::io::Result<()> {
        self.0.sync_names()
    }

    fn holds_bytes(&self, name: &str) -> std::io::Result<bool> {
        self.0.holds_bytes(&self.held(name)?)
    }
}

fn starts_its_log_beside_a_case_variant_segment(bytes: &[u8]) {
    let fs = SimFs::new();
    let volume = || Arc::new(IgnoringCase(fs.clone()));
    let engine = Engine::open(volume(), NAME, tiny(CheckpointMode::Inline)).unwrap();
    churn(&engine, 4);
    let expected = everything(&engine).unwrap();
    engine.close().unwrap();
    assert!(
        crate::engine::wal::segment_files(&fs, NAME)
            .unwrap()
            .is_empty()
    );
    let other = NAME.to_uppercase();
    for sequence in 1..=64 {
        let file = fs
            .create(&segment_name(&other, sequence), block_size().unwrap())
            .unwrap();
        if !bytes.is_empty() {
            let mut block = vec![0; BLOCK];
            block[..bytes.len()].copy_from_slice(bytes);
            file.write(0, &block).unwrap();
        }
    }
    let engine =
        Engine::open(volume(), NAME, tiny(CheckpointMode::Inline)).unwrap_or_else(|error| {
            panic!(
                "{} bytes in each case-variant segment: {error}",
                bytes.len()
            )
        });
    assert_eq!(everything(&engine).unwrap(), expected);
    churn(&engine, 2);
    let expected = everything(&engine).unwrap();
    engine.close().unwrap();
    let engine = Engine::open(volume(), NAME, tiny(CheckpointMode::Inline)).unwrap();
    assert_eq!(everything(&engine).unwrap(), expected);
}

#[test]
fn a_new_log_takes_the_number_a_case_variant_segment_holds() {
    starts_its_log_beside_a_case_variant_segment(&[0xab; 37]);
}

#[test]
fn a_new_log_takes_the_number_an_empty_case_variant_segment_holds() {
    starts_its_log_beside_a_case_variant_segment(&[]);
}

#[test]
fn a_compaction_beside_an_idle_peer_shrinks_the_file_as_far_as_one_alone() {
    let fs = SimFs::new();
    let options = EngineOptions {
        segment_target: 4096,
        memtable_limit: 2048,
        wal_limit: 16_384,
        checkpoint: CheckpointMode::Inline,
        ..EngineOptions::default()
    };
    let open = || Engine::open_shared(Arc::new(fs.clone()), NAME, options).unwrap();
    let put = |engine: &Engine<SimFs>, round: u64| {
        let mut write = engine.begin_write().unwrap();
        for key in 0..64u64 {
            write
                .put(Table::Nodes, &key.to_be_bytes(), &[round as u8; 200])
                .unwrap();
        }
        write.commit().unwrap();
    };
    let writer = open();
    for round in 0..40 {
        put(&writer, round);
    }
    writer.compact().unwrap();
    let alone = file_bytes(&fs);
    let peer = Arc::new(open());
    let adopting = Arc::clone(&peer);
    writer.on_adoption_wait(Some(Arc::new(move || {
        let _ = adopting.catch_up();
    })));
    let mut left = Vec::new();
    for round in 40..60 {
        put(&writer, round);
        writer.compact().unwrap();
        left.push(file_bytes(&fs));
        if left.last() == Some(&alone) {
            break;
        }
    }
    assert_eq!(
        left.last(),
        Some(&alone),
        "compactions beside an idle peer left {left:?} bytes where one alone left {alone}"
    );
    writer.on_adoption_wait(None);
    drop(peer);
}
