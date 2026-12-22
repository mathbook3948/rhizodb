use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use libtest_mimic::Arguments;
use libtest_mimic::Failed;
use libtest_mimic::Trial;

use crate::engine::Engine;
use crate::ratchet::Ratchet;
use crate::suite::Verdict;
use crate::suite::evaluate;
use crate::suite::load_cases;

/// Runs a whole scenario suite against `engine` as a libtest-style binary.
///
/// `suite` holds `features` and `graphs` laid out like the vendored TCK, and `ratchet_path` is
/// the suite's `passing.txt`. With `TCK_BLESS=1` every scenario runs and the ratchet is rewritten
/// with the ones that pass, so a run of only part of the suite is refused.
pub fn main(engine: Arc<dyn Engine>, suite: &Path, ratchet_path: &Path) -> ExitCode {
    let args = Arguments::from_args();
    let bless = std::env::var("TCK_BLESS").is_ok_and(|value| value == "1");
    if bless && let Some(reason) = bless_refusal(&args) {
        eprintln!("tck: refusing to bless with {reason}, it would drop scenarios from passing.txt");
        return ExitCode::FAILURE;
    }
    let vendor = suite.to_path_buf();
    let cases = match load_cases(&vendor) {
        Ok(cases) => cases,
        Err(error) => {
            eprintln!("tck: {error}");
            return ExitCode::FAILURE;
        }
    };
    let trials = cases
        .into_iter()
        .map(|case| {
            let engine = Arc::clone(&engine);
            let vendor = vendor.clone();
            Ratcheted {
                name: case.name.clone(),
                ignored: case.tags.contains("ignore"),
                verdict: Box::new(move || evaluate(engine.as_ref(), &case, &vendor)),
            }
        })
        .collect();
    ratcheted("tck", "scenario", &args, bless, ratchet_path, trials)
}

/// One case of a suite that a ratchet judges.
pub(crate) struct Ratcheted {
    pub(crate) name: String,
    pub(crate) ignored: bool,
    pub(crate) verdict: Box<dyn FnOnce() -> Verdict + Send>,
}

/// Runs `cases` as libtest trials judged by the ratchet at `ratchet_path`, or with `bless`
/// rewrites that ratchet with the cases that pass. `tag` starts every line this prints and
/// `noun` names one case in them.
pub(crate) fn ratcheted(
    tag: &str,
    noun: &str,
    args: &Arguments,
    bless: bool,
    ratchet_path: &Path,
    cases: Vec<Ratcheted>,
) -> ExitCode {
    let ratchet = match fs::read_to_string(ratchet_path) {
        Ok(text) => Ratchet::parse(&text),
        Err(error) => {
            eprintln!("{tag}: cannot read {}: {error}", ratchet_path.display());
            return ExitCode::FAILURE;
        }
    };
    let existing: BTreeSet<&str> = cases.iter().map(|case| case.name.as_str()).collect();
    let stale = ratchet.stale(&existing);
    if !bless && !stale.is_empty() {
        for name in stale {
            eprintln!("{tag}: passing.txt lists a {noun} that does not exist: {name}");
        }
        return ExitCode::FAILURE;
    }

    let total = cases.len();
    let ratchet = Arc::new(ratchet);
    let passing = Arc::new(Mutex::new(BTreeSet::new()));
    let trials: Vec<Trial> = cases
        .into_iter()
        .map(|case| {
            let ratchet = Arc::clone(&ratchet);
            let passing = Arc::clone(&passing);
            Trial::test(case.name.clone(), move || {
                let verdict = (case.verdict)();
                if verdict == Verdict::Passed {
                    passing
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(case.name.clone());
                }
                if bless {
                    return match verdict {
                        Verdict::HarnessError(message) => Err(Failed::from(message)),
                        Verdict::Passed | Verdict::Failed(_) => Ok(()),
                    };
                }
                ratchet.judge(&case.name, &verdict).map_err(Failed::from)
            })
            .with_ignored_flag(case.ignored)
        })
        .collect();

    let conclusion = libtest_mimic::run(args, trials);
    let passing = passing
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    println!("{tag}: {}/{total} {noun}s passing", passing.len());
    if !bless {
        return conclusion.exit_code();
    }
    if conclusion.has_failed() {
        eprintln!("{tag}: not writing passing.txt because of harness errors");
        return ExitCode::FAILURE;
    }
    match fs::write(ratchet_path, Ratchet::from_passing(passing).render()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{tag}: cannot write {}: {error}", ratchet_path.display());
            ExitCode::FAILURE
        }
    }
}

fn bless_refusal(args: &Arguments) -> Option<&'static str> {
    [
        (args.filter.is_some(), "a name filter"),
        (!args.skip.is_empty(), "--skip"),
        (args.ignored, "--ignored"),
        (args.include_ignored, "--include-ignored"),
        (args.exact, "--exact"),
        (args.list, "--list"),
    ]
    .into_iter()
    .find(|(set, _)| *set)
    .map(|(_, reason)| reason)
}

#[cfg(test)]
#[path = "cli.test.rs"]
mod tests;
