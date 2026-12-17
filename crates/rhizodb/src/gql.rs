pub(crate) mod ast;
pub(crate) mod error;
pub(crate) mod lexer;
pub(crate) mod parser;
pub(crate) mod visit;

#[cfg(test)]
mod testing;

#[cfg(test)]
#[path = "gql/corpus.test.rs"]
mod corpus_tests;

/// Parses `input` as a query for the fuzzer, and returns whether it parsed.
#[cfg(fuzzing)]
#[doc(hidden)]
pub fn parse_for_fuzzing(input: &str) -> bool {
    parser::parse_statement(input).is_ok()
}
