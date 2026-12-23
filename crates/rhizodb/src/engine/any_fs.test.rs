use super::*;

#[test]
fn a_file_of_the_operating_system_reaches_its_identity_and_locks_through_any_fs() {
    let directory = tempfile::tempdir().unwrap();
    let fs = AnyFs::Os(OsFs::new(directory.path()));
    let size = BlockSize::new(4096).unwrap();
    drop(fs.create("one", size).unwrap());
    drop(fs.create("other", size).unwrap());
    std::fs::hard_link(directory.path().join("one"), directory.path().join("link")).unwrap();
    let one = fs.open("one", size).unwrap();
    let identity = one.identity().unwrap();
    assert_ne!(identity, (0, 0));
    assert_eq!(fs.open("link", size).unwrap().identity().unwrap(), identity);
    assert_ne!(
        fs.open("other", size).unwrap().identity().unwrap(),
        identity
    );
    assert!(!one.held_elsewhere().unwrap());
}

const RACE_DIRECTORY: &str = "RHIZODB_RACE_DIRECTORY";
const RACE_NAME: &str = "RHIZODB_RACE_NAME";

#[test]
#[ignore = "child process of the race of first opens, selected by RHIZODB_RACE_DIRECTORY"]
fn racing_first_open_child() {
    use std::io::BufRead as _;
    use std::io::Read as _;
    use std::io::Write as _;
    let (Ok(directory), Ok(name)) = (std::env::var(RACE_DIRECTORY), std::env::var(RACE_NAME))
    else {
        return;
    };
    let mut stdin = std::io::stdin().lock();
    let mut go = String::new();
    stdin.read_line(&mut go).unwrap();
    let opened = OsFs::read_only(&directory, &name)
        .map_err(EngineError::from)
        .and_then(|fs| {
            Engine::open_read_only(Arc::new(AnyFs::Os(fs)), &name, EngineOptions::default())
        });
    let mut stdout = std::io::stdout();
    writeln!(
        stdout,
        "{}",
        if opened.is_ok() { "opened" } else { "refused" }
    )
    .unwrap();
    stdout.flush().unwrap();
    let mut rest = Vec::new();
    stdin.read_to_end(&mut rest).unwrap();
    drop(opened);
}

struct Racer {
    child: std::process::Child,
    outcome: std::sync::mpsc::Receiver<String>,
}

impl Racer {
    fn spawn(directory: &Path, name: &str) -> Self {
        use std::io::BufRead as _;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "engine::any_fs::tests::racing_first_open_child",
                "--exact",
                "--ignored",
                "--nocapture",
                "--quiet",
            ])
            .env(RACE_DIRECTORY, directory)
            .env(RACE_NAME, name)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let (send, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let line = line.trim().to_owned();
                if (line == "opened" || line == "refused") && send.send(line).is_err() {
                    return;
                }
            }
        });
        Self { child, outcome }
    }

    fn go(&mut self) {
        use std::io::Write as _;
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "go").unwrap();
        stdin.flush().unwrap();
    }

    fn opened(&self) -> bool {
        self.outcome
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("a racing open reported within a minute")
            == "opened"
    }

    fn close(mut self) {
        drop(self.child.stdin.take());
        assert!(self.child.wait().unwrap().success());
    }
}

#[test]
fn first_opens_through_two_names_of_one_file_never_both_start_a_session() {
    let mut once = 0;
    for round in 0..24 {
        let directory = tempfile::tempdir().unwrap();
        let fs = OsFs::new(directory.path());
        Engine::open(
            Arc::new(AnyFs::Os(fs)),
            "a.rhizodb",
            EngineOptions::default(),
        )
        .unwrap()
        .close()
        .unwrap();
        std::fs::hard_link(
            directory.path().join("a.rhizodb"),
            directory.path().join("b.rhizodb"),
        )
        .unwrap();
        let mut a = Racer::spawn(directory.path(), "a.rhizodb");
        let mut b = Racer::spawn(directory.path(), "b.rhizodb");
        a.go();
        b.go();
        let (a_opened, b_opened) = (a.opened(), b.opened());
        assert!(
            !(a_opened && b_opened),
            "round {round}: two sessions hold one file through two names"
        );
        once += usize::from(a_opened || b_opened);
        a.close();
        b.close();
    }
    assert!(once > 0, "no round opened the file at all");
}

const SLOW_CREATOR_PATH: &str = "RHIZODB_SLOW_CREATOR_PATH";

#[test]
#[ignore = "child process of the slow creation test, selected by RHIZODB_SLOW_CREATOR_PATH"]
fn slow_creator_child() {
    let Ok(path) = std::env::var(SLOW_CREATOR_PATH) else {
        return;
    };
    let path = std::path::PathBuf::from(path);
    let held = path.with_extension("held");
    crate::engine::crash_point::die_at(Some((
        "new-database-named",
        1,
        Box::new(move || {
            std::fs::write(&held, b"").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2500));
        }),
    )));
    let engine = open_path_shared(&path, EngineOptions::default()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    drop(engine);
}

// ast-grep-ignore
// One open finds no file, then another process creates it and holds it past the old one-second bound, as a loaded machine or a slow disk stretches a creation; the first must wait for it and join rather than refuse.
#[test]
fn an_open_that_found_no_file_waits_for_a_slow_creator_and_joins() {
    use crate::engine::crash_point;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizo");
    let held = path.with_extension("held");
    let creator = std::sync::Arc::new(std::sync::Mutex::new(None));
    let spawned = std::sync::Arc::clone(&creator);
    let child_path = path.clone();
    crash_point::die_at(Some((
        "shared-open-resolved",
        1,
        Box::new(move || {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "engine::any_fs::tests::slow_creator_child",
                    "--exact",
                    "--ignored",
                    "--quiet",
                ])
                .env(SLOW_CREATOR_PATH, &child_path)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            *spawned.lock().unwrap() = Some(child);
            let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !held.exists() {
                assert!(
                    std::time::Instant::now() < until,
                    "the creator never held the file"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }),
    )));
    let joined = open_path_shared(&path, EngineOptions::default());
    crash_point::die_at(None);
    joined.map(drop).map_err(|error| error.to_string()).unwrap();
    let child = creator.lock().unwrap().take().unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
}

// ast-grep-ignore
// An open that finds the file already named but still held by the process that creates it, before any log lies beside it, must wait for that creator and join as well, since it never computed that it was creating.
#[test]
fn an_open_that_finds_a_new_file_its_creator_still_holds_waits_and_joins() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizo");
    let held = path.with_extension("held");
    let creator = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "engine::any_fs::tests::slow_creator_child",
            "--exact",
            "--ignored",
            "--quiet",
        ])
        .env(SLOW_CREATOR_PATH, &path)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !held.exists() {
        assert!(
            std::time::Instant::now() < until,
            "the creator never held the file"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(path.exists(), "the creator held the file before naming it");
    let joined = open_path_shared(&path, EngineOptions::default());
    joined.map(drop).map_err(|error| error.to_string()).unwrap();
    assert!(creator.wait_with_output().unwrap().status.success());
}

// ast-grep-ignore
// An exclusive read-only holder of a file without a log, such as an older build's reader of a file closed cleanly, looks like a creator to an open that finds it held, so the open waits out the creation bound and then refuses, rather than waiting longer or failing at once.
#[test]
fn an_open_kept_out_by_a_holder_of_a_file_without_a_log_refuses_once_the_bound_passes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizo");
    open_path(&path, EngineOptions::default())
        .unwrap()
        .close()
        .unwrap();
    let real = Resolved::of(&path).unwrap().real;
    assert!(
        real.segments().unwrap().is_empty(),
        "a clean close left a log"
    );
    let holder = std::fs::File::open(&path).unwrap();
    holder.lock_shared().unwrap();
    let started = std::time::Instant::now();
    let error = open_path_shared(&path, EngineOptions::default())
        .map(drop)
        .unwrap_err();
    let waited = started.elapsed();
    drop(holder);
    assert!(is_held(&error), "{error}");
    assert!(
        waited >= CREATION_RACE && waited < CREATION_RACE + std::time::Duration::from_secs(10),
        "the refused open waited {waited:?}"
    );
}

// ast-grep-ignore
// An open that resolved the path before another process created the file under another letter case still names the log and the side file after the file as it is stored, since it resolves the name again once the file exists, so it joins that process's session rather than look for a log under the spelling it was given.
#[cfg(any(windows, target_os = "macos"))]
#[test]
fn an_open_that_resolved_before_another_spelling_created_the_file_names_its_files_as_stored() {
    use crate::engine::crash_point;
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let creator = directory.clone();
    crash_point::die_at(Some((
        "shared-open-named",
        1,
        Box::new(move || {
            crate::engine::store::create_database_if_missing(&OsFs::new(&creator), "Graph.rhizodb")
                .unwrap();
        }),
    )));
    let opened = open_path_shared(&directory.join("graph.rhizodb"), EngineOptions::default());
    crash_point::die_at(None);
    let engine = opened.unwrap();
    let names: Vec<String> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    drop(engine);
    assert!(
        names.iter().all(|name| name.starts_with("Graph.rhizodb")),
        "{names:?}"
    );
    assert!(
        names.iter().any(|name| name == "Graph.rhizodb-shm"),
        "{names:?}"
    );
}

const SESSION_HOLDER_PATH: &str = "RHIZODB_SESSION_HOLDER_PATH";

#[test]
#[ignore = "child process of the stale resolution test, selected by RHIZODB_SESSION_HOLDER_PATH"]
fn session_holder_child() {
    use std::io::Read as _;
    let Ok(path) = std::env::var(SESSION_HOLDER_PATH) else {
        return;
    };
    let path = std::path::PathBuf::from(path);
    let engine = open_path_shared(&path, EngineOptions::default()).unwrap();
    std::fs::write(path.with_extension("held"), b"").unwrap();
    let mut rest = Vec::new();
    std::io::stdin().read_to_end(&mut rest).unwrap();
    drop(engine);
}

// ast-grep-ignore
// An open that resolved the path before another process created the file under another name and started a session on it, with its log, joins that session. Its first resolution saw no file, so it never takes the session's own log for a stray to move under the spelling it was given. A symlink stands in for another letter case where the volume keeps letter case apart.
#[test]
fn a_shared_open_that_resolved_before_another_name_started_a_session_joins_it() {
    use crate::engine::crash_point;
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let stored = directory.join("Graph.rhizodb");
    let holder = std::sync::Arc::new(std::sync::Mutex::new(None));
    let spawned = std::sync::Arc::clone(&holder);
    let held = stored.with_extension("held");
    crash_point::die_at(Some((
        "shared-open-named",
        1,
        Box::new(move || {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "engine::any_fs::tests::session_holder_child",
                    "--exact",
                    "--ignored",
                    "--quiet",
                ])
                .env(SESSION_HOLDER_PATH, &stored)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            *spawned.lock().unwrap() = Some(child);
            let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !held.exists() {
                assert!(
                    std::time::Instant::now() < until,
                    "the holder never started its session"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            std::os::unix::fs::symlink(&stored, stored.with_file_name("graph.rhizodb")).unwrap();
        }),
    )));
    let joined = open_path_shared(&directory.join("graph.rhizodb"), EngineOptions::default());
    crash_point::die_at(None);
    let names: Vec<String> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    let joined = joined.map(drop).map_err(|error| error.to_string());
    let mut child = holder.lock().unwrap().take().unwrap();
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    joined.unwrap();
    assert!(
        names
            .iter()
            .any(|name| name.starts_with("Graph.rhizodb-wal-")),
        "the holder started no log: {names:?}"
    );
    assert!(
        names
            .iter()
            .filter(|name| name.contains("-wal-") || name.ends_with("-shm"))
            .all(|name| name.starts_with("Graph.rhizodb")),
        "{names:?}"
    );
}

// ast-grep-ignore
// An exclusive open that resolved the path before another process created the file under another letter case names its log after the file as it is stored, so a crash leaves a log that every spelling finds.
#[cfg(any(windows, target_os = "macos"))]
#[test]
fn an_exclusive_open_that_resolved_before_another_spelling_created_the_file_names_its_log_as_stored()
 {
    use crate::engine::crash_point;
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let creator = directory.clone();
    crash_point::die_at(Some((
        "exclusive-open-named",
        1,
        Box::new(move || {
            crate::engine::store::create_database_if_missing(&OsFs::new(&creator), "Graph.rhizodb")
                .unwrap();
        }),
    )));
    let opened = open_path(&directory.join("graph.rhizodb"), EngineOptions::default());
    crash_point::die_at(None);
    let engine = opened.unwrap();
    let names: Vec<String> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    drop(engine);
    assert!(
        names.iter().all(|name| name.starts_with("Graph.rhizodb")),
        "{names:?}"
    );
    assert!(
        names
            .iter()
            .any(|name| name.starts_with("Graph.rhizodb-wal-")),
        "{names:?}"
    );
}

// ast-grep-ignore
// An exclusive open that resolved the path before another name of the file came to exist names its log after the file as it is stored, whoever created the file. A symlink stands in for another letter case where the volume keeps letter case apart, so it does not run on macOS, whose volume would take the symlink's name for the file's own.
#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn an_exclusive_open_that_resolved_before_another_name_of_the_file_existed_names_its_log_as_stored()
{
    use crate::engine::crash_point;
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let creator = directory.clone();
    crash_point::die_at(Some((
        "exclusive-open-named",
        1,
        Box::new(move || {
            crate::engine::store::create_database_if_missing(&OsFs::new(&creator), "Graph.rhizodb")
                .unwrap();
            std::os::unix::fs::symlink("Graph.rhizodb", creator.join("graph.rhizodb")).unwrap();
        }),
    )));
    let opened = open_path(&directory.join("graph.rhizodb"), EngineOptions::default());
    crash_point::die_at(None);
    let engine = opened.unwrap();
    let names: Vec<String> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    drop(engine);
    assert!(
        names
            .iter()
            .filter(|name| name.contains("-wal-"))
            .all(|name| name.starts_with("Graph.rhizodb-wal-")),
        "{names:?}"
    );
    assert!(
        names
            .iter()
            .any(|name| name.starts_with("Graph.rhizodb-wal-")),
        "{names:?}"
    );
}

// ast-grep-ignore
// A log whose oldest segments are kept for a peer from an older log, under that log's salt, is still the file's log once it lies under another name of the file, so it is neither called stale nor removed. It copies the file while an engine holds it, which a Windows lock refuses, so there the letter-case test of a log kept for a peer covers this through a crashed process.
#[cfg(unix)]
#[test]
fn a_log_that_keeps_an_older_logs_segments_for_a_peer_is_the_files_log_under_another_name() {
    use crate::storage::Storage as _;
    use crate::storage::Table;
    use crate::storage::WriteTransaction as _;
    let options = EngineOptions {
        segment_target: 8192,
        ..EngineOptions::default()
    };
    let commit = |engine: &Engine<AnyFs>, number: u64| {
        let mut write = engine.begin_write().unwrap();
        write
            .put(Table::Metadata, &number.to_be_bytes(), &[1; 900])
            .unwrap();
        write.commit().unwrap();
    };
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let path = directory.join("graph.rhizodb");
    let engine = open_path(&path, options).unwrap();
    for number in 1..=20 {
        commit(&engine, number);
    }
    engine.acknowledge(b"peer", 2).unwrap();
    engine.close().unwrap();
    let engine = open_path(&path, options).unwrap();
    for number in 21..=40 {
        commit(&engine, number);
    }
    let image = tempfile::tempdir().unwrap();
    let image = std::fs::canonicalize(image.path()).unwrap();
    for entry in std::fs::read_dir(&directory).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let name = name.replace("graph.rhizodb-wal-", "other.rhizodb-wal-");
        std::fs::copy(entry.path(), image.join(name)).unwrap();
    }
    drop(engine);
    let real = Place {
        directory: image.clone(),
        name: "graph.rhizodb".into(),
    };
    let stray = Place {
        directory: image,
        name: "other.rhizodb".into(),
    };
    let segments = stray.segments().unwrap();
    assert!(segments.len() > 1, "{segments:?}");
    assert_ne!(
        stray_log::holds_the_log(&real, &stray).unwrap(),
        stray_log::Verdict::Stale
    );
    stray_log::remove_stale(&real, &stray).unwrap();
    assert_eq!(stray.segments().unwrap(), segments);
}

// ast-grep-ignore
// An open of a session or a read-only open holds the file with classic fcntl locks off Linux, which a process loses when it closes any descriptor of the file, so while this process holds the file the checks of a stray log refuse rather than open and close one; a classic whole-file lock on the holder's descriptor stands in for those locks. The stand-in waits for its lock, since a child that another test spawns keeps a copy of every descriptor of this process, a closed writer's among them, until it runs its program.
#[cfg(target_os = "linux")]
#[test]
fn the_checks_of_a_stray_log_keep_the_processs_classic_locks_on_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let path = directory.join("graph.rhizodb");
    open_path(&path, EngineOptions::default())
        .unwrap()
        .close()
        .unwrap();
    std::fs::write(
        directory.join("other.rhizodb-wal-0000000000000001"),
        [0; 4096],
    )
    .unwrap();
    let held = OsFs::read_only(&directory, "graph.rhizodb").unwrap();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    rustix::fs::fcntl_lock(&file, rustix::fs::FlockOperation::LockShared).unwrap();
    let other = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let locked =
        || rhizodb_shm::held_elsewhere(&other, 0, 1, rhizodb_shm::Lock::Exclusive).unwrap();
    assert!(
        locked(),
        "the classic lock is visible from another description"
    );
    let real = Place {
        directory: directory.clone(),
        name: "graph.rhizodb".into(),
    };
    let stray = Place {
        directory,
        name: "other.rhizodb".into(),
    };
    let refused = |error: EngineError| matches!(&error, EngineError::Io(io) if io.kind() == io::ErrorKind::WouldBlock);
    assert!(refused(
        stray_log::holds_the_log(&real, &stray).unwrap_err()
    ));
    assert!(locked(), "holds_the_log closed a descriptor of the file");
    assert!(refused(stray_log::remove_stale(&real, &stray).unwrap_err()));
    assert!(locked(), "remove_stale closed a descriptor of the file");
    assert!(refused(
        stray_log::adopt(&real, &stray, EngineOptions::default()).unwrap_err()
    ));
    assert!(locked(), "adopt closed a descriptor of the file");
    assert_eq!(stray.segments().unwrap(), vec![1]);
    drop(held);
}

// ast-grep-ignore
// An open that holds the file alone, of a file a read-only open or a session of this process holds, is refused, and must be refused before it opens a descriptor of the file, since off Linux the read-only open holds classic fcntl locks that closing any descriptor drops. A classic whole-file lock on another descriptor stands in for those locks on Linux, where `held_elsewhere` sees a lock of this process. A read-only open stands for both, since it joins a session on Linux, while a process of a session that writes keeps that whole-file range lock out, as it keeps out a reader whose mount forwards one. The stand-in waits for its lock, since a child that another test spawns keeps a copy of every descriptor of this process, a closed writer's among them, until it runs its program.
#[cfg(target_os = "linux")]
#[test]
fn an_exclusive_open_refused_by_an_open_of_this_process_keeps_its_classic_locks() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    open_path(&path, EngineOptions::default())
        .unwrap()
        .close()
        .unwrap();
    let held = open_path_read_only(&path, EngineOptions::default()).unwrap();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    rustix::fs::fcntl_lock(&file, rustix::fs::FlockOperation::LockShared).unwrap();
    let other = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let locked =
        || rhizodb_shm::held_elsewhere(&other, 0, 1, rhizodb_shm::Lock::Exclusive).unwrap();
    assert!(
        locked(),
        "the classic lock is visible from another description"
    );
    for (what, refused) in [
        (
            "an exclusive open",
            open_path(&path, EngineOptions::default()).err(),
        ),
        (
            "an install",
            install_path(&path, io::empty(), EngineOptions::default(), true).err(),
        ),
    ] {
        let refused =
            refused.unwrap_or_else(|| panic!("{what} opened a file a read-only open holds"));
        assert!(
            is_held(&refused),
            "{what} beside a read-only open: {refused}"
        );
        assert!(
            locked(),
            "{what} beside a read-only open closed a descriptor of the file"
        );
    }
    drop(held);
}

// ast-grep-ignore
// Once the creation step names the new file, its staging descriptor is a descriptor of the database, whose close would drop the classic fcntl locks of any open of the file in this process off Linux, so until it has closed it, both right after the name and right after the close, every other open of the file in this process is refused.
#[test]
fn a_new_database_admits_no_other_open_of_this_process_until_its_creator_closed_it() {
    use std::cell::RefCell;
    use std::rc::Rc;
    for point in ["new-database-named", "new-database-closed"] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph.rhizodb");
        let claimed: Rc<RefCell<Option<io::Result<()>>>> = Rc::new(RefCell::new(None));
        let attempt = Rc::clone(&claimed);
        let target = path.clone();
        crate::engine::crash_point::die_at(Some((
            point,
            1,
            Box::new(move || {
                *attempt.borrow_mut() = Some(crate::engine::os_fs::Claim::take(target).map(drop));
            }),
        )));
        crate::engine::store::create_database_if_missing(
            &OsFs::new(directory.path()),
            "graph.rhizodb",
        )
        .unwrap();
        crate::engine::crash_point::die_at(None);
        let claimed = claimed
            .borrow_mut()
            .take()
            .unwrap_or_else(|| panic!("the creation never reached {point}"));
        assert_eq!(
            claimed.map_err(|error| error.kind()).unwrap_err(),
            io::ErrorKind::WouldBlock,
            "{point}"
        );
        drop(crate::engine::os_fs::Claim::take(path).unwrap());
    }
}

// ast-grep-ignore
// A file at the name of the next segment a writer that holds the file alone rolls over to, which on a volume that ignores letter case a damaged stray set under another letter case of the name can leave until an open judges it, is removed before the segment is created, so the roll-over never fails on it.
#[test]
fn a_roll_over_takes_a_number_a_file_already_holds() {
    use crate::storage::Storage as _;
    use crate::storage::Table;
    use crate::storage::WriteTransaction as _;
    let options = EngineOptions {
        segment_target: 8192,
        ..EngineOptions::default()
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let engine = open_path(&path, options).unwrap();
    let real = Place {
        directory: directory.path().to_path_buf(),
        name: "graph.rhizodb".into(),
    };
    let first = *real.segments().unwrap().last().unwrap();
    std::fs::write(
        directory
            .path()
            .join(segment_name("graph.rhizodb", first + 1)),
        [0xab; 37],
    )
    .unwrap();
    for number in 0..40_u64 {
        let mut write = engine.begin_write().unwrap();
        write
            .put(Table::Metadata, &number.to_be_bytes(), &[1; 900])
            .unwrap();
        write.commit().unwrap();
    }
    assert!(real.segments().unwrap().len() > 1, "{:?}", real.segments());
    engine.close().unwrap();
    let engine = open_path(&path, options).unwrap();
    let read = engine.begin_read().unwrap();
    assert!(
        crate::storage::ReadTransaction::get(&read, Table::Metadata, &39_u64.to_be_bytes())
            .unwrap()
            .is_some()
    );
}

// ast-grep-ignore
// An install renames its new file over the one the path named, so the open it returns claims the new file, and the replaced file's identity, which the file system may give the next file it creates, stays free.
#[test]
fn an_install_over_a_database_claims_the_file_it_installed_and_frees_the_one_it_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.rhizodb");
    let source = open_path(&source, EngineOptions::default()).unwrap();
    let export = source.export(&[]).unwrap();
    let mut bytes = vec![0; usize::try_from(export.len()).unwrap()];
    assert_eq!(export.read_at(0, &mut bytes).unwrap(), bytes.len());
    drop(export);
    drop(source);
    let target = directory.path().join("target.rhizodb");
    let identity = || rhizodb_shm::file_id(&std::fs::File::open(&target).unwrap()).unwrap();
    install_path(&target, bytes.as_slice(), EngineOptions::default(), false)
        .unwrap()
        .close()
        .unwrap();
    let replaced = identity();
    let installed =
        install_path(&target, bytes.as_slice(), EngineOptions::default(), false).unwrap();
    assert_ne!(
        identity(),
        replaced,
        "the install kept the file it replaced"
    );
    assert!(
        crate::engine::os_fs::is_claimed(&identity()),
        "no open of this process claims the installed file"
    );
    assert!(
        !crate::engine::os_fs::is_claimed(&replaced),
        "the open still claims the file the install replaced"
    );
    drop(installed);
}

// ast-grep-ignore
// Two opens that each found no file can create a database and a database at its side file's name at once, as neither saw the other, so an open that creates its file looks again once the file is there and refuses before it opens it, which leaves the other database whole. The new file it leaves is its own to move away, as it cannot tell that no other open took it meanwhile.
#[test]
fn an_open_whose_side_file_name_took_a_database_while_it_created_its_file_refuses() {
    type Open = fn(&Path, EngineOptions) -> Result<Engine<AnyFs>, EngineError>;
    let opens: [(&str, Open); 2] = [
        ("exclusive-open-named", open_path),
        ("shared-open-resolved", open_path_shared),
    ];
    for (point, open) in opens {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph");
        let other = directory.path().join("graph-shm");
        let racing = other.clone();
        crate::engine::crash_point::die_at(Some((
            point,
            1,
            Box::new(move || {
                open_path(&racing, EngineOptions::default())
                    .unwrap()
                    .close()
                    .unwrap();
            }),
        )));
        let refused = open(&path, EngineOptions::default())
            .err()
            .unwrap_or_else(|| panic!("{point}: the open took the other database's name"));
        assert!(
            matches!(&refused, EngineError::Io(error) if error.kind() == io::ErrorKind::InvalidInput),
            "{point}: {refused}"
        );
        std::fs::remove_file(&path).unwrap();
        open_path(&other, EngineOptions::default())
            .unwrap_or_else(|error| panic!("{point}: the other database: {error}"))
            .close()
            .unwrap();
    }
}

// ast-grep-ignore
// The look that tells whether a file beside the path holds a database opens and closes a descriptor of it, which off Linux drops the classic fcntl locks this process holds on the file, so it reads neither a file an open of this process holds nor that open's side file. A classic whole-file lock on another descriptor stands in for those locks on Linux, as in the tests above, and the side file holds a database's bytes, so only an open of it could tell.
#[cfg(target_os = "linux")]
#[test]
fn the_look_for_a_database_beside_a_path_keeps_the_processs_classic_locks() {
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let path = directory.join("graph");
    open_path(&path, EngineOptions::default())
        .unwrap()
        .close()
        .unwrap();
    std::fs::copy(&path, directory.join("graph-shm")).unwrap();
    let held = OsFs::read_only(&directory, "graph").unwrap();
    let lock = |name: &str| {
        let open = || {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(directory.join(name))
                .unwrap()
        };
        let file = open();
        rustix::fs::fcntl_lock(&file, rustix::fs::FlockOperation::LockShared).unwrap();
        (file, open())
    };
    let (_database, database) = lock("graph");
    let (_side, side) = lock("graph-shm");
    let locked = |other: &std::fs::File| {
        rhizodb_shm::held_elsewhere(other, 0, 1, rhizodb_shm::Lock::Exclusive).unwrap()
    };
    assert!(locked(&database) && locked(&side));
    let place = |name: &str| Place {
        directory: directory.clone(),
        name: name.into(),
    };
    refuse_a_name_two_databases_take(&place("graph-shm"), true)
        .expect_err("the side file's name beside an open database");
    refuse_a_name_two_databases_take(&place("graph"), true)
        .expect("an open database beside its side file");
    refuse_a_name_two_databases_take(&place("graph-shm-shm"), false)
        .expect("a name after the side file of an open database");
    assert!(locked(&database), "the look closed the database file");
    assert!(locked(&side), "the look closed the side file");
    drop(held);
}

// ast-grep-ignore
// Threads that open one path at once each look at the files beside it, the log of the open that won among them, so a look that meets another thread's look at the same segment must not take it for an open that holds a database there. The second look runs in the middle of the first, on its thread, which stands in for the other thread.
#[test]
fn two_looks_at_one_log_segment_at_once_refuse_neither_open() {
    use std::cell::Cell;
    use std::rc::Rc;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph");
    let open = open_path(&path, EngineOptions::default()).unwrap();
    let met = Rc::new(Cell::new(false));
    let (racing, meets) = (path.clone(), Rc::clone(&met));
    crate::engine::crash_point::die_at(Some((
        "beside-file-looked-at",
        1,
        Box::new(move || {
            meets.set(true);
            Resolved::of(&racing).expect("the look within the other look");
        }),
    )));
    Resolved::of(&path).expect("the look around the other look");
    crate::engine::crash_point::die_at(None);
    assert!(met.get(), "the open looked at no file beside the path");
    open.close().unwrap();
}
