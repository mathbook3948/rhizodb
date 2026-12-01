//! Opens a database with `OpenOptions::multi_process` beside a `-shm` side file that is shorter
//! or longer than this build maps, left between sessions or truncated under a live session by
//! another program, with real files and real child processes, and with an exclusive open beside
//! the side file of a killed or a live session. Windows refuses to change the length of a file
//! another process maps, so the cases that cut a live session's side file run on Unix alone.

mod support;

use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::ChildStdout;
use std::process::Command;
use std::process::Stdio;

use rhizodb::Database;
use rhizodb::OpenOptions;
use rhizodb::Value;
use support::*;

const DATABASE_ENV: &str = "RHIZODB_SIDE_LENGTH_DATABASE";

/// The bytes this build maps of a side file: 4096 words of 8 bytes.
const MAPPED: u64 = 4096 * 8;

fn shared() -> OpenOptions {
    OpenOptions::new().multi_process(true)
}

fn side(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}-shm", path.display()))
}

fn count(db: &Database) -> i64 {
    let rows = run(db, "MATCH (n:Item) RETURN count(n)");
    let [Value::Integer(found)] = rows[0][..] else {
        panic!("expected an integer, got {rows:?}");
    };
    found
}

/// A database of three items, closed cleanly, so no side file is left.
fn database() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let db = shared().open(&path).unwrap();
    for n in 0..3 {
        run(&db, &format!("INSERT (:Item {{n: {n}}})"));
    }
    drop(db);
    assert!(!side(&path).exists(), "a clean close leaves no side file");
    (directory, path)
}

/// A side file of `len` bytes whose words are `words` from its start and zeros after.
fn leave_side(path: &Path, len: u64, words: &[u64]) {
    let file = std::fs::File::create(side(path)).unwrap();
    let mut bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    bytes.truncate(len as usize);
    (&file).write_all(&bytes).unwrap();
    file.set_len(len).unwrap();
}

#[test]
#[ignore = "child process of the side file length tests, selected by RHIZODB_SIDE_LENGTH_DATABASE"]
fn side_file_length_child() {
    let Ok(path) = std::env::var(DATABASE_ENV) else {
        return;
    };
    let db = shared().open(&path).unwrap();
    let mut stdout = std::io::stdout();
    writeln!(stdout, "ready {}", count(&db)).unwrap();
    stdout.flush().unwrap();
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        if line == "write" {
            run(&db, "INSERT (:Item {n: 100})");
        }
        writeln!(stdout, "count {}", count(&db)).unwrap();
        stdout.flush().unwrap();
    }
    drop(db);
    writeln!(stdout, "closed").unwrap();
    stdout.flush().unwrap();
}

struct Holder {
    child: Child,
    stdout: BufReader<ChildStdout>,
}

impl Holder {
    fn spawn(path: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "side_file_length_child",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env(DATABASE_ENV, path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut holder = Self { child, stdout };
        loop {
            let mut line = String::new();
            assert!(
                holder.stdout.read_line(&mut line).unwrap() > 0,
                "the child exited before it opened the database"
            );
            if line.starts_with("ready ") {
                break;
            }
        }
        holder
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        line.trim_end().to_owned()
    }

    /// Asks the child to read, or to write and read, and returns its reply, or the empty string
    /// when it died first.
    fn ask(&mut self, what: &str) -> String {
        let stdin = self.child.stdin.as_mut().unwrap();
        if writeln!(stdin, "{what}")
            .and_then(|()| stdin.flush())
            .is_err()
        {
            return String::new();
        }
        self.line()
    }

    /// Closes the child's input and returns how it exited.
    fn close(mut self) -> std::process::ExitStatus {
        drop(self.child.stdin.take());
        let _ = self.line();
        self.child.wait().unwrap()
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

#[test]
fn a_side_file_left_short_or_long_between_sessions_is_reset_by_the_next_open() {
    let magic = u64::from_le_bytes(*b"rhizoshm");
    let lengths = [0, 3, 8, 4095, 4096, 16_384, MAPPED - 1, MAPPED, MAPPED * 4];
    for len in lengths {
        for words in [&[][..], &[magic, 3][..], &[magic, 4, 7, 7, 7, 7, 7, 7][..]] {
            let (_directory, path) = database();
            leave_side(&path, len, words);
            let mut holder = Holder::spawn(&path);
            let joined = shared().open(&path).unwrap_or_else(|error| {
                panic!(
                    "join after len {len}, words {words:?}: {error} ({:?})",
                    error.kind()
                )
            });
            assert_eq!(count(&joined), 3);
            assert_eq!(holder.ask("write"), "count 4", "len {len}");
            assert_eq!(count(&joined), 4);
            drop(joined);
            assert!(holder.close().success());
            assert!(!side(&path).exists());
            let alone = OpenOptions::new().read_only(true).open(&path).unwrap();
            assert_eq!(count(&alone), 4);
        }
    }
}

#[test]
fn a_side_file_left_by_a_first_process_killed_before_it_reset_it_is_reset_by_the_next_open() {
    for len in [0, MAPPED] {
        let (_directory, path) = database();
        leave_side(&path, len, &[0]);
        let mut holder = Holder::spawn(&path);
        assert_eq!(holder.ask("write"), "count 4");
        let db = shared().open(&path).unwrap();
        assert_eq!(count(&db), 4);
        drop(db);
        assert!(holder.close().success());
        assert!(!side(&path).exists());
    }
}

#[test]
fn an_exclusive_open_removes_the_side_file_a_killed_session_left_and_keeps_a_live_ones() {
    let (_directory, path) = database();
    let mut holder = Holder::spawn(&path);
    assert_eq!(holder.ask("write"), "count 4");
    let refused = Database::open(&path).map(drop).unwrap_err();
    assert_eq!(refused.kind(), rhizodb::ErrorKind::DatabaseAlreadyOpen);
    assert!(
        side(&path).exists(),
        "a refused exclusive open keeps a live side file"
    );
    drop(holder);
    assert!(
        side(&path).exists(),
        "a killed session leaves its side file"
    );
    let alone = Database::open(&path).unwrap();
    assert!(
        !side(&path).exists(),
        "the exclusive open removed the side file"
    );
    assert_eq!(count(&alone), 4);
    drop(alone);
    let mut holder = Holder::spawn(&path);
    assert_eq!(holder.ask("write"), "count 5");
    assert!(holder.close().success());
    assert!(!side(&path).exists());
}

// Windows may refuse to rename a file that another process holds open, so the case runs on Unix.
#[cfg(unix)]
#[test]
fn an_exclusive_open_of_a_file_put_in_a_live_sessions_place_keeps_that_sessions_side_file() {
    let (directory, path) = database();
    let mut holder = Holder::spawn(&path);
    std::fs::rename(&path, directory.path().join("moved.rhizodb")).unwrap();
    let replacing = Database::open(&path).unwrap();
    assert_eq!(count(&replacing), 0);
    assert!(side(&path).exists(), "the live session's side file stayed");
    assert_eq!(holder.ask("write"), "count 4");
    drop(replacing);
    assert!(side(&path).exists(), "the live session's side file stayed");
    assert!(holder.close().success());
    assert!(!side(&path).exists());
}

/// A live session's side file cut to `len`: the open that joins next must refuse cleanly, and
/// once the live process is gone, by whatever means, the next session must open the file.
#[cfg(unix)]
fn truncated_under_a_live_session(len: u64) -> String {
    let (_directory, path) = database();
    let mut holder = Holder::spawn(&path);
    assert_eq!(holder.ask("write"), "count 4");
    std::fs::OpenOptions::new()
        .write(true)
        .open(side(&path))
        .unwrap()
        .set_len(len)
        .unwrap();
    let joined = match shared().open(&path) {
        Ok(db) => format!("joined, count {}", count(&db)),
        Err(error) => format!("join refused: {:?}", error.kind()),
    };
    let reply = holder.ask("read");
    let status = holder.close();
    let after = shared().open(&path).map(|db| count(&db));
    let after = match after {
        Ok(found) => format!("next session count {found}"),
        Err(error) => format!("next session refused: {error} ({:?})", error.kind()),
    };
    format!("{joined}; live read {reply:?}; live exit {status}; {after}")
}

// A process of the session dies of SIGBUS once it touches a word past the new end, which a truncation by another program, outside the engine's contract, causes, and the next session must still open.
#[cfg(unix)]
#[test]
fn the_session_after_a_live_side_file_cut_past_its_header_opens_the_file() {
    let outcome = truncated_under_a_live_session(16_384);
    assert!(outcome.ends_with("next session count 4"), "{outcome}");
}

#[cfg(unix)]
#[test]
fn the_session_after_a_live_side_file_cut_to_nothing_opens_the_file() {
    let outcome = truncated_under_a_live_session(0);
    assert!(outcome.ends_with("next session count 4"), "{outcome}");
}

/// Changes a live session's side file as a first process of another build would have left it,
/// and returns how an open that joins it fails, read-write and read-only alike.
#[cfg(unix)]
fn join_beside(change: impl FnOnce(&std::fs::File)) -> rhizodb::ErrorKind {
    let (_directory, path) = database();
    let mut holder = Holder::spawn(&path);
    assert_eq!(holder.ask("write"), "count 4");
    change(
        &std::fs::OpenOptions::new()
            .write(true)
            .open(side(&path))
            .unwrap(),
    );
    let kind = shared().open(&path).map(drop).unwrap_err().kind();
    let read_only = OpenOptions::new()
        .read_only(true)
        .open(&path)
        .map(drop)
        .unwrap_err()
        .kind();
    assert_eq!(kind, read_only);
    kind
}

#[cfg(unix)]
#[test]
fn a_join_of_a_side_file_of_another_layout_fails_as_database_already_open() {
    let kind = join_beside(|file| {
        use std::os::unix::fs::FileExt;
        file.write_all_at(&3u64.to_le_bytes(), 8).unwrap();
    });
    assert_eq!(kind, rhizodb::ErrorKind::DatabaseAlreadyOpen);
}

// A build with a smaller word area grows the side file only as far as its own words.
#[cfg(unix)]
#[test]
fn a_join_of_a_side_file_shorter_than_this_build_maps_fails_as_database_already_open() {
    let kind = join_beside(|file| file.set_len(MAPPED / 2).unwrap());
    assert_eq!(kind, rhizodb::ErrorKind::DatabaseAlreadyOpen);
}

#[cfg(unix)]
#[test]
fn a_first_process_whose_growth_of_the_side_file_fails_leaves_a_file_the_next_open_uses() {
    use std::os::unix::process::ExitStatusExt;

    let (_directory, path) = database();
    let status = Command::new("sh")
        .args([
            "-c",
            "ulimit -f 16; exec \"$0\" side_file_length_child --exact --ignored",
        ])
        .arg(std::env::current_exe().unwrap())
        .env(DATABASE_ENV, &path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(
        !status.success(),
        "the growth past the file size limit failed"
    );
    let left = std::fs::metadata(side(&path)).map(|m| m.len()).ok();
    if status.signal().is_some() {
        assert!(
            matches!(left, None | Some(0)),
            "a growth that a signal stops leaves an empty side file, or none where the growth \
             failed and the file was removed before the signal arrived"
        );
    } else {
        assert_eq!(left, None, "a growth that fails removes the side file");
    }
    let mut holder = Holder::spawn(&path);
    assert_eq!(holder.ask("write"), "count 4");
    assert!(holder.close().success());
    assert!(!side(&path).exists());
}
