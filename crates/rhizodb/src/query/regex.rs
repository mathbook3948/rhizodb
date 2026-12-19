use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt::Display;

use regex_automata::meta::Regex;
use regex_syntax::ParserBuilder;
use regex_syntax::hir::Hir;
use regex_syntax::hir::Look;

use crate::error::Error;
use crate::error::ErrorKind;

const COMPILED_SIZE_LIMIT: usize = 10 << 20;
const CACHED_PATTERNS: usize = 8;
const NEST_LIMIT: u32 = 64;

/// The patterns one query compiled, so a pattern that many rows read compiles once.
#[derive(Debug, Default)]
pub(crate) struct Patterns {
    compiled: RefCell<VecDeque<(String, Reach, Regex)>>,
}

/// What part of a string a pattern must match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    Whole,
    Anywhere,
}

impl Patterns {
    /// Whether the regular expression `pattern` matches all of `text`.
    pub(crate) fn matches(&self, text: &str, pattern: &str) -> Result<bool, Error> {
        self.with(pattern, Reach::Whole, |regex| Ok(regex.is_match(text)))
    }

    /// Runs `work` with `pattern` compiled to match as `reach` says.
    #[inline]
    pub(crate) fn with<R>(
        &self,
        pattern: &str,
        reach: Reach,
        work: impl FnOnce(&Regex) -> Result<R, Error>,
    ) -> Result<R, Error> {
        let cached = {
            let mut compiled = self.compiled.borrow_mut();
            compiled
                .iter()
                .position(|(cached, held, _)| *held == reach && cached == pattern)
                .and_then(|position| compiled.remove(position))
        };
        let entry = match cached {
            Some(entry) => entry,
            None => (pattern.to_owned(), reach, compile(pattern, reach)?),
        };
        let result = work(&entry.2);
        let mut compiled = self.compiled.borrow_mut();
        if compiled.len() >= CACHED_PATTERNS {
            compiled.pop_front();
        }
        compiled.push_back(entry);
        result
    }
}

fn compile(pattern: &str, reach: Reach) -> Result<Regex, Error> {
    let hir = ParserBuilder::new()
        .nest_limit(NEST_LIMIT)
        .build()
        .parse(pattern)
        .map_err(|error| invalid(pattern, syntax_reason(&error)))?;
    let hir = match reach {
        Reach::Whole => Hir::concat(vec![Hir::look(Look::Start), hir, Hir::look(Look::End)]),
        Reach::Anywhere => hir,
    };
    Regex::builder()
        .configure(Regex::config().nfa_size_limit(Some(COMPILED_SIZE_LIMIT)))
        .build_from_hir(&hir)
        .map_err(|error| match error.size_limit() {
            Some(limit) => invalid(
                pattern,
                format!("it compiles past the limit of {limit} bytes"),
            ),
            None => invalid(pattern, error),
        })
}

fn syntax_reason(error: &regex_syntax::Error) -> String {
    match error {
        regex_syntax::Error::Parse(error) => error.kind().to_string(),
        regex_syntax::Error::Translate(error) => error.kind().to_string(),
        other => other.to_string(),
    }
}

fn invalid(pattern: &str, reason: impl Display) -> Error {
    Error::new(
        ErrorKind::InvalidRegex,
        format!("invalid regular expression {pattern:?}: {reason}"),
    )
}

#[cfg(test)]
#[path = "regex.test.rs"]
mod tests;
