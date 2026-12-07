//! Hunt harness: databases of several shapes, built by a child that records a fingerprint of
//! the graph after every commit, damaged at random (bit flips in pages, header slots and log
//! segments, truncation, a zeroed page, swapped pages, a garbage side file), and opened in every
//! mode by a child under a time and memory limit, which checks, exports and queries what opens.
//! A probe must end without a panic, abort or hang, fail only with a documented kind, never
//! answer from a file `check` calls clean with a graph no commit left, and never change a file
//! it failed to open. Seeded by `RHIZODB_TEST_SEED`; `RHIZODB_DMG_TRIALS`
//! sets trials per shape, which `RHIZODB_TEST_SCALE` scales otherwise.

mod support;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::hash::Hasher;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

use rhizodb::Database;
use rhizodb::IndexTarget;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Value;
use rhizodb::VectorMetric;
use support::*;

const DIRECTORY_ENV: &str = "RHIZODB_DMG_DIRECTORY";
const ROLE_ENV: &str = "RHIZODB_DMG_ROLE";
const NAME: &str = "graph.rhizodb";
const LIMIT: Duration = Duration::from_secs(30);

fn say(line: &str) {
    let mut stdout = std::io::stdout();
    writeln!(stdout, "{line}").unwrap();
    stdout.flush().unwrap();
}

const QUERIES: &[&str] = &[
    "MATCH (n) RETURN count(n)",
    "MATCH (d:Doc {k: 7}) RETURN d.k, d.text",
    "MATCH (d:Doc) WHERE d.k >= 3 AND d.k < 9 RETURN d.k ORDER BY d.k",
    "MATCH (a:Doc)-[r:NEXT]->(b:Doc) RETURN count(r), sum(r.w)",
    "CALL db.index.keyword.queryNodes('text', 'river', 1000) YIELD node RETURN node.k ORDER BY node.k",
    "CALL db.index.vector.queryNodes('vec', [1.0, 2.0, 3.0], 5) YIELD node RETURN node.k",
];

/// A fingerprint of the graph: its export and every query's answer, or `None` with why a read
/// failed.
fn fingerprint(db: &Database) -> Result<u64, String> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut out = Vec::new();
    db.export(&mut out)
        .map_err(|error| format!("export {:?}", error.kind()))?;
    hasher.write(&out);
    for query in QUERIES {
        match db.execute(query, &Parameters::new()) {
            Ok(result) => hasher.write(format!("{:?}", result.rows()).as_bytes()),
            Err(error) if error.kind() == rhizodb::ErrorKind::IndexNotFound => {
                hasher.write(b"no index")
            }
            Err(error) => return Err(format!("query {:?}: {error}", error.kind())),
        }
    }
    Ok(hasher.finish())
}

fn commit_doc(db: &Database, k: i64, pad: usize) {
    commit_doc_then(db, k, pad, &|_| {});
}

fn commit_doc_then(db: &Database, k: i64, pad: usize, after: &dyn Fn(&Database)) {
    let parameters = Parameters::from([
        ("k".to_owned(), Value::Integer(k)),
        (
            "text".to_owned(),
            Value::String(format!("river {k} {}", "w".repeat(pad))),
        ),
        (
            "vec".to_owned(),
            Value::List(vec![
                Value::Float(k as f64),
                Value::Float(2.0),
                Value::Float((k % 5) as f64),
            ]),
        ),
    ]);
    db.execute("INSERT (:Doc {k: $k, text: $text, vec: $vec})", &parameters)
        .unwrap();
    after(db);
    if k > 0 {
        db.execute(
            "MATCH (a:Doc {k: $k - 1}), (b:Doc {k: $k}) INSERT (a)-[:NEXT {w: $k}]->(b)",
            &parameters,
        )
        .unwrap();
    }
}

/// Builds the database of `shape` in the child's directory, printing a fingerprint after every
/// commit, and ends by closing it or, for the shapes that keep a log, by waiting to be killed.
fn build(directory: &Path, shape: &str) {
    let path = directory.join(NAME);
    let print = |db: &Database| say(&format!("fp {}", fingerprint(db).unwrap()));
    match shape {
        "replica" => {
            let writer = Database::in_memory().unwrap();
            writer.promote(1, b"writer").unwrap();
            let replica = OpenOptions::new().replica(true).open(&path).unwrap();
            print(&replica);
            writer
                .create_property_index("by_k", IndexTarget::Label("Doc"), "k")
                .unwrap();
            for k in 0..40 {
                commit_doc(&writer, k, 50);
                loop {
                    let changes = writer.changes_since(&replica.position(), 1).unwrap();
                    if changes.is_empty() {
                        break;
                    }
                    replica.apply(&changes).unwrap();
                    print(&replica);
                }
                if k == 20 {
                    replica.compact().unwrap();
                }
            }
            say("ready");
            std::thread::sleep(Duration::from_secs(3600));
        }
        _ => {
            let db = Database::open(&path).unwrap();
            print(&db);
            if shape != "small" {
                db.create_property_index("by_k", IndexTarget::Label("Doc"), "k")
                    .unwrap();
                print(&db);
            }
            if shape == "indexes" {
                db.create_keyword_index("text", IndexTarget::Label("Doc"), &["text"])
                    .unwrap();
                print(&db);
                db.create_vector_index(
                    "vec",
                    IndexTarget::Label("Doc"),
                    "vec",
                    3,
                    VectorMetric::Euclidean,
                )
                .unwrap();
                print(&db);
            }
            let (count, pad) = match shape {
                "small" => (15, 20),
                "segments" => (300, 6000),
                _ => (60, 300),
            };
            for k in 0..count {
                commit_doc_then(&db, k, pad, &print);
                print(&db);
                if shape == "indexes" && k == 30 {
                    db.compact().unwrap();
                }
            }
            say("ready");
            if shape == "segments" {
                std::thread::sleep(Duration::from_secs(3600));
            }
            drop(db);
            say("closed");
            std::process::exit(0);
        }
    }
}

/// Opens the damaged copy in the child's directory in `mode`, then checks, exports, and
/// queries it, printing one line for each step.
fn probe(directory: &Path, mode: &str) -> ! {
    let path = directory.join(NAME);
    let opened = match mode {
        "read_only" => OpenOptions::new().read_only(true).open(&path),
        "multi_process" => OpenOptions::new().multi_process(true).open(&path),
        "replica" => OpenOptions::new().replica(true).open(&path),
        _ => Database::open(&path),
    };
    let db = match opened {
        Ok(db) => db,
        Err(error) => {
            say(&format!("open {:?} {error}", error.kind()));
            std::process::exit(0);
        }
    };
    say("open ok");
    match db.check() {
        Ok(()) => say("check ok"),
        Err(error) => say(&format!("check {:?} {error}", error.kind())),
    }
    match fingerprint(&db) {
        Ok(fp) => say(&format!("fp {fp}")),
        Err(why) => say(&format!("read {why}")),
    }
    std::process::exit(0);
}

#[test]
#[ignore = "child process of the damage hunt, selected by RHIZODB_DMG_DIRECTORY"]
fn damage_hunt_child() {
    let Ok(directory) = std::env::var(DIRECTORY_ENV) else {
        return;
    };
    let role = std::env::var(ROLE_ENV).unwrap();
    let directory = Path::new(&directory);
    match role.split_once(':') {
        Some(("build", shape)) => build(directory, shape),
        Some(("probe", mode)) => probe(directory, mode),
        _ => panic!("{role}"),
    }
}

struct Built {
    files: BTreeMap<String, Vec<u8>>,
    fingerprints: BTreeSet<u64>,
}

fn build_shape(shape: &str) -> Built {
    let directory = tempfile::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["damage_hunt_child", "--exact", "--ignored", "--nocapture"])
        .env(DIRECTORY_ENV, directory.path())
        .env(ROLE_ENV, format!("build:{shape}"))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut fingerprints = BTreeSet::new();
    let end = if shape == "segments" || shape == "replica" {
        "ready"
    } else {
        "closed"
    };
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        if let Some(fp) = line.strip_prefix("fp ") {
            fingerprints.insert(fp.parse().unwrap());
        }
        if line == end {
            break;
        }
    }
    child.kill().ok();
    child.wait().unwrap();
    let files = read_files(directory.path());
    eprintln!(
        "built {shape}: {} states, files {:?}",
        fingerprints.len(),
        files
            .iter()
            .map(|(name, bytes)| (name.clone(), bytes.len()))
            .collect::<Vec<_>>()
    );
    Built {
        files,
        fingerprints,
    }
}

fn read_files(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().unwrap().is_file())
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

/// Damages `files` once, at random, and says how.
fn damage(files: &mut BTreeMap<String, Vec<u8>>, rng: &mut Rng) -> String {
    let wals: Vec<String> = files
        .keys()
        .filter(|name| name.contains("-wal-"))
        .cloned()
        .collect();
    let kind = rng.below(8);
    let (name, what) = match kind {
        0 | 1 => (NAME.to_owned(), "page flips"),
        2 => (NAME.to_owned(), "header flips"),
        3 if !wals.is_empty() => (rng.pick(&wals).clone(), "wal flips"),
        4 => (
            if !wals.is_empty() && rng.chance(1, 2) {
                rng.pick(&wals).clone()
            } else {
                NAME.to_owned()
            },
            "truncate",
        ),
        5 => (NAME.to_owned(), "zero page"),
        6 => (NAME.to_owned(), "swap pages"),
        _ => (format!("{NAME}-shm"), "garbage side file"),
    };
    if what == "garbage side file" {
        let len = [0usize, 7, 4096, 32 << 10, 64 << 10][rng.below(5) as usize];
        let bytes: Vec<u8> = (0..len).map(|_| rng.next_u64() as u8).collect();
        files.insert(name.clone(), bytes);
        return format!("{what} of {len} bytes");
    }
    let file = files.get_mut(&name).unwrap();
    let pages = (file.len() / 4096).max(1) as u64;
    match what {
        "page flips" | "header flips" | "wal flips" => {
            let flips = 1 + rng.below(4);
            let mut at = Vec::new();
            for _ in 0..flips {
                let offset = match what {
                    "header flips" => rng.below(2 * 4096) as usize,
                    "page flips" => (rng.below(pages) * 4096 + rng.below(4096)) as usize,
                    _ => rng.below(file.len() as u64) as usize,
                };
                if offset < file.len() {
                    file[offset] ^= 1 << rng.below(8);
                    at.push(offset);
                }
            }
            format!("{what} in {name} at {at:?}")
        }
        "truncate" => {
            let to = rng.below(file.len() as u64 + 1) as usize;
            file.truncate(to);
            format!("truncate {name} to {to}")
        }
        "zero page" => {
            let page = rng.below(pages) as usize;
            let end = ((page + 1) * 4096).min(file.len());
            file[page * 4096..end].fill(0);
            format!("zero page {page} of {pages}")
        }
        _ => {
            let a = rng.below(pages) as usize;
            let b = rng.below(pages) as usize;
            if a != b && (a.max(b) + 1) * 4096 <= file.len() {
                let (low, high) = (a.min(b), a.max(b));
                let (head, tail) = file.split_at_mut(high * 4096);
                head[low * 4096..(low + 1) * 4096].swap_with_slice(&mut tail[..4096]);
            }
            format!("swap pages {a} and {b} of {pages}")
        }
    }
}

const DOCUMENTED: &[&str] = &[
    "CorruptData",
    "Storage",
    "Io",
    "DatabaseAlreadyOpen",
    "NotReplica",
    "UnsupportedFormatVersion",
    "DatabaseNotFound",
    "ReadOnly",
];

fn probe_mode(files: &BTreeMap<String, Vec<u8>>, mode: &str, built: &Built) -> Option<String> {
    let directory = tempfile::tempdir().unwrap();
    for (name, bytes) in files {
        std::fs::write(directory.path().join(name), bytes).unwrap();
    }
    let Some((status, out, err)) = finish_within(&mut probe_child(directory.path(), mode), LIMIT)
    else {
        return Some(format!("{mode}: HANG past {LIMIT:?}"));
    };
    if !status.success() {
        let tail: String = err
            .lines()
            .filter(|line| line.contains("panicked") || line.contains("memory"))
            .take(3)
            .collect::<Vec<_>>()
            .join(" | ");
        return Some(format!("{mode}: child {status}: {tail} :: {}", out.trim()));
    }
    let lines: Vec<&str> = out
        .lines()
        .filter(|line| {
            ["open ", "check ", "fp ", "read "]
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
        .collect();
    let open = lines
        .iter()
        .find(|line| line.starts_with("open "))
        .copied()
        .unwrap_or("open ?");
    if open != "open ok" {
        let kind = open.split(' ').nth(1).unwrap_or("?");
        if !DOCUMENTED.contains(&kind) {
            return Some(format!("{mode}: undocumented open kind: {open}"));
        }
        let after = read_files(directory.path());
        for (name, bytes) in files {
            if name.ends_with("-shm") {
                continue;
            }
            if after.get(name) != Some(bytes) {
                let changed: Vec<usize> = match after.get(name) {
                    Some(now) => (0..bytes.len().div_ceil(4096))
                        .filter(|page| {
                            let range = page * 4096..((page + 1) * 4096).min(bytes.len());
                            now.get(range.clone()) != Some(&bytes[range])
                        })
                        .collect(),
                    None => Vec::new(),
                };
                return Some(format!(
                    "{mode}: a failed open ({open}) changed {name}: {} -> {:?} bytes, pages changed in place {changed:?}",
                    bytes.len(),
                    after.get(name).map(Vec::len)
                ));
            }
        }
        return None;
    }
    let clean = lines.contains(&"check ok");
    if let Some(fp) = lines.iter().find_map(|line| line.strip_prefix("fp ")) {
        let fp: u64 = fp.parse().unwrap();
        if clean && !built.fingerprints.contains(&fp) {
            return Some(format!(
                "{mode}: WRONG ANSWER from a file check calls clean: {lines:?}"
            ));
        }
    } else if clean {
        let read = lines
            .iter()
            .find(|line| line.starts_with("read "))
            .copied()
            .unwrap_or("?");
        let documented = DOCUMENTED.iter().any(|kind| read.contains(kind));
        if !documented {
            return Some(format!(
                "{mode}: read failed with an undocumented kind after a clean check: {read}"
            ));
        }
        eprintln!("NOTE {mode}: check passed but a read failed: {read}");
    }
    None
}

/// Starts the child that probes the damaged copy in `directory` in `mode`, under a shell that caps
/// its address space at about 4 GB, so damage that makes an open allocate without bound fails the
/// child rather than the machine.
#[cfg(unix)]
fn probe_child(directory: &Path, mode: &str) -> Child {
    Command::new("sh")
        .args([
            "-c",
            "ulimit -v 4000000; exec \"$0\" damage_hunt_child --exact --ignored --nocapture",
        ])
        .arg(std::env::current_exe().unwrap())
        .env(DIRECTORY_ENV, directory)
        .env(ROLE_ENV, format!("probe:{mode}"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Starts the child that probes the damaged copy in `directory` in `mode`. Windows has no `ulimit`
/// for a native program, and a shell there costs tens of milliseconds a child, so it starts the
/// test binary itself without a cap.
#[cfg(not(unix))]
fn probe_child(directory: &Path, mode: &str) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["damage_hunt_child", "--exact", "--ignored", "--nocapture"])
        .env(DIRECTORY_ENV, directory)
        .env(ROLE_ENV, format!("probe:{mode}"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn hunt(shape: &str, trials: u64, seed: u64) -> Vec<String> {
    let built = build_shape(shape);
    let modes: &[&str] = &["plain", "read_only", "multi_process", "replica"];
    let mut failures = Vec::new();
    let mut rng = Rng::new(seed ^ (shape.len() as u64 * 0x9e37_79b9));
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for trial in 0..trials {
        let mut files = built.files.clone();
        let mut how = Vec::new();
        for _ in 0..1 + rng.below(2) {
            how.push(damage(&mut files, &mut rng));
        }
        for mode in modes {
            *kinds
                .entry(
                    how[0]
                        .split(" in ")
                        .next()
                        .unwrap()
                        .split(" of ")
                        .next()
                        .unwrap()
                        .split(" at ")
                        .next()
                        .unwrap()
                        .to_owned(),
                )
                .or_default() += 1;
            if let Some(found) = probe_mode(&files, mode, &built) {
                failures.push(format!("{shape} trial {trial} {how:?}: {found}"));
            }
        }
    }
    eprintln!("hunted {shape}: {trials} trials, damage {kinds:?}");
    failures
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn damaged_files_fail_with_documented_kinds_in_every_open_mode() {
    let seed = seed();
    let trials: u64 = std::env::var("RHIZODB_DMG_TRIALS")
        .ok()
        .and_then(|trials| trials.parse().ok())
        .unwrap_or_else(|| cases(8));
    let shapes = std::env::var("RHIZODB_DMG_SHAPES")
        .unwrap_or_else(|_| "small,segments,indexes,replica".to_owned());
    let mut failures = Vec::new();
    for shape in shapes.split(',') {
        failures.extend(hunt(shape, trials, seed));
    }
    for failure in &failures {
        eprintln!("FINDING {failure}");
    }
    assert!(
        failures.is_empty(),
        "seed {seed}: {} findings",
        failures.len()
    );
}
