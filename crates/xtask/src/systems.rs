//! Whether a pull request's checks run on macOS and Windows besides Linux.
//!
//! macOS runners are the scarce ones, so a pull request waits for one only when a file it changes
//! can behave differently there. A Rust source cannot when it is no part of the storage engine or
//! the shared memory crate, calls no file, process, or operating system module of the standard
//! library, opens nothing in a temporary folder, does not read the system clock, and has no build
//! condition that names a platform, neither inside the file nor on the `mod` line that brings it in.
//! The benchmark and differential crates are checked on Linux alone. Fixtures, data files, docs, and
//! guard rules are checked out byte for byte on every system. Every other file, such as a manifest,
//! a tool version, or the check workflow, counts as able to. The main branch runs every system on
//! every push, so what this lets through is seen there.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::error::Error;
use std::io::Read;
use std::path::Path;

const PLATFORM_WORDS: [&str; 9] = [
    "target_os",
    "target_family",
    "target_vendor",
    "target_env",
    "target_arch",
    "target_endian",
    "target_pointer_width",
    "windows",
    "unix",
];
const SYSTEM_MODULES: [&str; 3] = ["fs", "os", "process"];
const SYSTEM_WORDS: [&str; 4] = ["tempfile", "TempDir", "temp_dir", "SystemTime"];
const SYSTEM_SOURCES: [&str; 3] = [
    "crates/rhizodb/src/engine",
    "crates/rhizodb/src/storage",
    "crates/shm/",
];
const CHECKED_ON_LINUX_ALONE: [&str; 3] = ["crates/bench/", "crates/differential/", "fuzz/"];
const BUILD_SCRIPT_CONDITION: &str = "CARGO_CFG_";
const DECIDES_THE_SYSTEMS: [&str; 2] =
    [".github/workflows/check.yml", "crates/xtask/src/systems.rs"];
const SAME_ON_EVERY_SYSTEM: [&str; 6] = [
    ".claude/",
    ".github/",
    "crates/",
    "docs/",
    "guard-tests/",
    "guards/",
];
const MANIFESTS: [&str; 2] = ["Cargo.toml", "Cargo.lock"];
const TOO_MANY_TO_LIST: usize = 3000;

#[derive(Debug, Default, PartialEq, Eq)]
struct Platform {
    files: BTreeSet<String>,
    folders: Vec<String>,
}

impl Platform {
    fn of(sources: &BTreeMap<String, String>) -> Self {
        let mut platform = Self::default();
        for (path, text) in sources {
            if names_a_platform(text) || uses_the_system(text) {
                platform.files.insert(path.clone());
            }
            let Some((folder, file)) = path.rsplit_once('/') else {
                continue;
            };
            let stem = file.split('.').next().unwrap_or_default();
            for module in platform_modules(text) {
                if let Some(file) = module.path {
                    platform.files.insert(format!("{folder}/{file}"));
                    continue;
                }
                for home in [folder.to_owned(), format!("{folder}/{stem}")] {
                    platform.files.insert(format!("{home}/{}.rs", module.name));
                    platform.folders.push(format!("{home}/{}/", module.name));
                }
            }
        }
        platform
    }

    fn holds(&self, path: &str) -> bool {
        self.files.contains(path) || self.folders.iter().any(|folder| path.starts_with(folder))
    }
}

fn needs_every_system(changed: &[&str], sources: &BTreeMap<String, String>) -> bool {
    if changed.is_empty() || changed.len() >= TOO_MANY_TO_LIST {
        return true;
    }
    let platform = Platform::of(sources);
    changed.iter().any(|path| {
        let file = path.rsplit('/').next().unwrap_or_default();
        if CHECKED_ON_LINUX_ALONE
            .iter()
            .any(|folder| path.starts_with(folder))
        {
            false
        } else if DECIDES_THE_SYSTEMS.contains(path) || MANIFESTS.contains(&file) {
            true
        } else if path.ends_with(".rs") {
            let build_script = file == "build.rs" && !path.contains("/src/");
            build_script
                || !sources.contains_key(*path)
                || platform.holds(path)
                || SYSTEM_SOURCES.iter().any(|start| path.starts_with(start))
        } else {
            !path.ends_with(".md")
                && !SAME_ON_EVERY_SYSTEM
                    .iter()
                    .any(|folder| path.starts_with(folder))
        }
    })
}

fn uses_the_system(text: &str) -> bool {
    words(text).any(|word| SYSTEM_WORDS.contains(&word))
        || text.split("std::").skip(1).any(|used| {
            let used = enclosed(used, '{', '}')
                .unwrap_or_else(|| used.split(|letter| !in_a_word(letter)).next().unwrap_or(""));
            words(used).any(|word| SYSTEM_MODULES.contains(&word))
        })
}

fn names_a_platform(text: &str) -> bool {
    if text.contains(BUILD_SCRIPT_CONDITION) {
        return true;
    }
    let mut rest = text;
    while let Some(at) = rest.find("cfg") {
        rest = &rest[at + "cfg".len()..];
        let condition = rest
            .strip_prefix("_attr")
            .unwrap_or(rest)
            .trim_start_matches('!')
            .trim_start();
        if enclosed(condition, '(', ')').is_some_and(has_platform_word) {
            return true;
        }
    }
    false
}

fn has_platform_word(condition: &str) -> bool {
    words(condition).any(|word| PLATFORM_WORDS.contains(&word))
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|letter| !in_a_word(letter))
}

fn in_a_word(letter: char) -> bool {
    letter.is_alphanumeric() || letter == '_'
}

fn enclosed(text: &str, open: char, close: char) -> Option<&str> {
    let inner = text.strip_prefix(open)?;
    let mut depth = 1_usize;
    for (at, letter) in inner.char_indices() {
        if letter == open {
            depth += 1;
        } else if letter == close {
            depth -= 1;
            if depth == 0 {
                return Some(&inner[..at]);
            }
        }
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
struct Module {
    name: String,
    path: Option<String>,
}

fn platform_modules(text: &str) -> Vec<Module> {
    let mut modules = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("#[") {
        rest = &rest[at..];
        let mut on_platform = false;
        let mut path = None;
        while let Some(attribute) = rest
            .trim_start()
            .strip_prefix('#')
            .and_then(|bracket| enclosed(bracket, '[', ']'))
        {
            on_platform |= names_a_platform(attribute);
            if attribute.trim_start().starts_with("path") {
                path = attribute.split('"').nth(1).map(str::to_owned);
            }
            rest = &rest.trim_start()[attribute.len() + "#[]".len()..];
        }
        if rest.starts_with("#[") {
            rest = &rest["#[".len()..];
        } else if on_platform && let Some(name) = declared_module(rest) {
            modules.push(Module { name, path });
        }
    }
    modules
}

fn declared_module(item: &str) -> Option<String> {
    let item = item.trim_start();
    let item = item.strip_prefix("pub").map_or(item, |visible| {
        let scope = enclosed(visible, '(', ')').map_or(0, |scope| scope.len() + "()".len());
        visible[scope..].trim_start()
    });
    let (name, _) = item.strip_prefix("mod ")?.split_once(';')?;
    let name = name.trim();
    name.chars()
        .all(|letter| letter.is_alphanumeric() || letter == '_')
        .then(|| name.to_owned())
}

fn read_sources(
    folder: &Path,
    root: &Path,
    sources: &mut BTreeMap<String, String>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            read_sources(&path, root, sources)?;
        } else if path.extension().is_some_and(|extension| extension == "rs")
            && let Ok(relative) = path.strip_prefix(root)
        {
            let relative = relative.to_string_lossy().replace('\\', "/");
            sources.insert(relative, std::fs::read_to_string(&path)?);
        }
    }
    Ok(())
}

pub fn run(workspace_root: &Path) -> Result<Vec<String>, Box<dyn Error>> {
    let mut listing = String::new();
    std::io::stdin().read_to_string(&mut listing)?;
    let changed: Vec<&str> = listing.lines().filter(|path| !path.is_empty()).collect();
    let mut sources = BTreeMap::new();
    read_sources(&workspace_root.join("crates"), workspace_root, &mut sources)?;
    println!("every={}", needs_every_system(&changed, &sources));
    Ok(Vec::new())
}

#[cfg(test)]
#[path = "systems.test.rs"]
mod tests;
