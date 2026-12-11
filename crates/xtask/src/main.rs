mod commits;
mod docs;
mod failures;
mod forbidden_chars;
mod hooks;
mod readme;
mod scaled;
mod tasks;

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut args = std::env::args().skip(1);
    let guard = args.next().unwrap_or_default();
    let argument = args.next();
    let rest: Vec<String> = args.collect();

    let violations = match guard.as_str() {
        "commit-msg" => commits::check_message(&workspace_root, argument.as_deref()),
        "commits" => commits::check_range(&workspace_root, argument.as_deref()),
        "forbidden-chars" => forbidden_chars::run(&workspace_root),
        "docs" => docs::check(&workspace_root),
        "docs-write" => docs::write(&workspace_root),
        "hooks" => hooks::check(&workspace_root),
        "failures" => failures::run(
            argument.as_deref(),
            rest.first().map(String::as_str),
            rest.get(1).map(String::as_str),
        ),
        "readme" => readme::check(&workspace_root),
        "scaled" => scaled::check(&workspace_root),
        "tasks" => tasks::check(&workspace_root),
        _ => {
            eprintln!(
                "usage: xtask <commit-msg|commits|forbidden-chars|docs|docs-write|hooks|failures|readme|scaled|tasks>"
            );
            return ExitCode::from(2);
        }
    };

    match violations {
        Ok(violations) if violations.is_empty() => ExitCode::SUCCESS,
        Ok(violations) => {
            for violation in violations {
                eprintln!("{guard}: {violation}");
            }
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("{guard}: {error}");
            ExitCode::FAILURE
        }
    }
}
