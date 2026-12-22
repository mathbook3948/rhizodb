use super::*;

fn tree(files: &[(&str, &str)]) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect()
}

fn plain() -> BTreeMap<String, String> {
    tree(&[
        ("crates/reader/src/lib.rs", "mod page;\n"),
        ("crates/xtask/src/systems.rs", "pub fn choose() {}\n"),
        ("crates/reader/build.rs", "fn main() {}\n"),
        ("crates/reader/src/query/build.rs", "pub fn build() {}\n"),
        ("crates/reader/src/page.rs", "pub fn read() {}\n"),
        (
            "crates/reader/src/files.rs",
            "#[cfg(windows)]\nfn open() {}\n#[cfg(test)]\n#[path = \"files.test.rs\"]\nmod tests;\n",
        ),
        (
            "crates/reader/src/files.test.rs",
            "#[test]\nfn opens() {}\n",
        ),
        ("crates/xtask/src/systems.rs", "pub fn choose() {}\n"),
        ("crates/reader/build.rs", "fn main() {}\n"),
        ("crates/reader/src/query/build.rs", "pub fn build() {}\n"),
    ])
}

#[test]
fn a_source_without_a_platform_condition_stays_on_linux() {
    assert!(!needs_every_system(
        &["crates/reader/src/page.rs"],
        &plain()
    ));
}

#[test]
fn a_source_with_a_platform_condition_runs_on_every_system() {
    assert!(needs_every_system(
        &["crates/reader/src/files.rs"],
        &plain()
    ));
}

#[test]
fn one_platform_file_among_plain_ones_is_enough() {
    let changed = [
        "docs/a.md",
        "crates/reader/src/page.rs",
        "crates/reader/src/files.rs",
    ];

    assert!(needs_every_system(&changed, &plain()));
}

#[test]
fn a_test_module_of_a_platform_file_is_not_a_platform_module() {
    assert!(!needs_every_system(
        &["crates/reader/src/files.test.rs"],
        &plain()
    ));
}

#[test]
fn a_module_declared_under_a_platform_condition_runs_on_every_system() {
    let sources = tree(&[
        (
            "crates/reader/src/lib.rs",
            "#[cfg(windows)]\npub(crate) mod pipes;\n#[cfg(unix)]\n#[path = \"nix/open.rs\"]\nmod open;\n",
        ),
        (
            "crates/reader/src/os.rs",
            "const OPEN: &str = \"#[\";\n#[cfg(target_os = \"macos\")]\nmod mac;\n",
        ),
        ("crates/reader/src/pipes.rs", ""),
        ("crates/reader/src/pipes/named.rs", ""),
        ("crates/reader/src/nix/open.rs", ""),
        ("crates/reader/src/os/mac.rs", ""),
    ]);

    for path in [
        "crates/reader/src/pipes.rs",
        "crates/reader/src/pipes/named.rs",
        "crates/reader/src/nix/open.rs",
        "crates/reader/src/os/mac.rs",
    ] {
        assert!(needs_every_system(&[path], &sources), "{path}");
    }
}

#[test]
fn every_way_to_write_a_platform_condition_counts() {
    for text in [
        "#![cfg(unix)]",
        "#[cfg(not(windows))]\nfn a() {}",
        "#[cfg(any(test, all(target_family = \"unix\", debug_assertions)))]\nfn a() {}",
        "#[cfg_attr(target_os = \"windows\", allow(dead_code))]\nfn a() {}",
        "fn a() -> bool { cfg!(target_arch = \"aarch64\") }",
        "fn a() -> bool { cfg! ( windows ) }",
        "fn a() { std::env::var(\"CARGO_CFG_TARGET_OS\"); }",
    ] {
        let sources = tree(&[("crates/reader/src/a.rs", text)]);

        assert!(
            needs_every_system(&["crates/reader/src/a.rs"], &sources),
            "{text}"
        );
    }
}

#[test]
fn a_condition_that_names_no_platform_does_not_count() {
    for text in [
        "#[cfg(test)]\nmod tests;",
        "#[cfg(debug_assertions)]\nfn a() {}",
        "#[cfg(feature = \"windows_like\")]\nfn a() {}",
        "fn windows() {}\nfn unix() {}",
    ] {
        let sources = tree(&[("crates/reader/src/a.rs", text)]);

        assert!(
            !needs_every_system(&["crates/reader/src/a.rs"], &sources),
            "{text}"
        );
    }
}

#[test]
fn a_file_that_can_change_the_build_runs_on_every_system() {
    for path in [
        "Cargo.lock",
        "Cargo.toml",
        "crates/reader/Cargo.toml",
        "crates/reader/build.rs",
        "crates/reader/src/removed.rs",
        ".github/workflows/check.yml",
        "crates/xtask/src/systems.rs",
        ".gitattributes",
        "mise.toml",
    ] {
        assert!(needs_every_system(&[path], &plain()), "{path}");
    }
}

#[test]
fn a_file_every_system_reads_alike_stays_on_linux() {
    for path in [
        "README.md",
        "docs/quality/check-tiers.md",
        "guards/naming.yml",
        "guard-tests/naming-test.yml",
        ".github/workflows/release.yml",
        "crates/reader/README.md",
        "crates/reader/tests/fixtures/page.bin",
    ] {
        assert!(!needs_every_system(&[path], &plain()), "{path}");
    }
}

#[test]
fn an_empty_or_cut_off_list_runs_on_every_system() {
    let many = vec!["crates/reader/src/page.rs"; TOO_MANY_TO_LIST];

    assert!(needs_every_system(&[], &plain()));
    assert!(needs_every_system(&many, &plain()));
}

#[test]
fn a_source_that_calls_the_operating_system_runs_on_every_system() {
    for text in [
        "use std::fs::File;",
        "fn id() -> u32 { std::process::id() }",
        "use std::os::fd::AsFd;",
        "use std::{fs, io};",
        "use std::{\n    collections::BTreeMap,\n    process::{Command, Stdio},\n};",
        "/// let folder = tempfile::tempdir()?;\npub fn open() {}",
        "fn path(folder: &TempDir) {}",
        "fn now() { std::time::SystemTime::now(); }",
    ] {
        let sources = tree(&[("crates/reader/src/a.rs", text)]);

        assert!(
            needs_every_system(&["crates/reader/src/a.rs"], &sources),
            "{text}"
        );
    }
}

#[test]
fn a_source_that_only_computes_stays_on_linux() {
    let text =
        "use std::{fmt, io};\nuse std::collections::BTreeMap;\nfn a(fs: &SimFs, process: u8) {}";
    let sources = tree(&[("crates/reader/src/a.rs", text)]);

    assert!(!needs_every_system(&["crates/reader/src/a.rs"], &sources));
}

#[test]
fn a_source_of_the_storage_engine_runs_on_every_system() {
    for path in [
        "crates/rhizodb/src/engine.rs",
        "crates/rhizodb/src/engine/tree.rs",
        "crates/rhizodb/src/storage/model.rs",
        "crates/shm/src/lib.rs",
    ] {
        assert!(needs_every_system(&[path], &tree(&[(path, "")])), "{path}");
    }
}

#[test]
fn what_only_linux_jobs_build_stays_on_linux() {
    for path in [
        "crates/bench/Cargo.lock",
        "crates/bench/build.rs",
        "crates/differential/src/lib.rs",
        "fuzz/Cargo.toml",
        "fuzz/run.sh",
    ] {
        assert!(!needs_every_system(&[path], &plain()), "{path}");
    }
}
