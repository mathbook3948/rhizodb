use super::*;
use crate::Database;
use crate::Parameters;
use crate::query::functions::Function;

const FORMS: [&str; 7] = [
    "all",
    "any",
    "none",
    "single",
    "reduce",
    "allReduce",
    "exists",
];

fn counts(arguments: &[Argument<'_>]) -> std::ops::RangeInclusive<usize> {
    let required = arguments
        .iter()
        .filter(|argument| argument.default.is_none())
        .count();
    required..=arguments.len()
}

#[test]
fn a_signature_gives_its_arguments_and_return_type() {
    let (name, arguments, returns) =
        parsed("round(value :: FLOAT, precision :: INTEGER | FLOAT) :: INTEGER | FLOAT");
    assert_eq!(name, "round");
    assert_eq!(returns, "INTEGER | FLOAT");
    assert_eq!(
        arguments,
        [
            Argument {
                name: "value",
                default: None,
                kind: "FLOAT"
            },
            Argument {
                name: "precision",
                default: None,
                kind: "INTEGER | FLOAT"
            },
        ]
    );
    let (_, arguments, _) =
        parsed("date.truncate(unit :: STRING, input :: ANY, fields = null :: MAP) :: DATE");
    assert_eq!(
        arguments[2],
        Argument {
            name: "fields",
            default: Some("null"),
            kind: "MAP"
        }
    );
    let (_, arguments, _) = parsed("date(input = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: DATE");
    assert_eq!(arguments[0].default, Some("DEFAULT_TEMPORAL_ARGUMENT"));
    let (_, arguments, _) = parsed(
        "reduce(accumulator :: VARIABLE = initial :: ANY, variable :: VARIABLE IN list :: LIST<ANY> | expression :: ANY) :: ANY",
    );
    let names: Vec<_> = arguments.iter().map(|argument| argument.name).collect();
    assert_eq!(
        names,
        ["accumulator", "initial", "variable", "list", "expression"]
    );
    assert_eq!(arguments[3].kind, "LIST<ANY>");
    let (_, arguments, _) = parsed("pi() :: FLOAT");
    assert!(arguments.is_empty());
}

#[test]
fn every_listed_function_binds_with_each_number_of_arguments_it_lists() {
    let db = Database::in_memory().unwrap();
    for (_, signature, _) in FUNCTIONS {
        let (name, arguments, returns) = parsed(signature);
        assert!(
            !returns.is_empty() && arguments.iter().all(|argument| !argument.kind.is_empty()),
            "{signature} lacks a type"
        );
        if FORMS.contains(&name) {
            continue;
        }
        for count in counts(&arguments) {
            let mut nulls = vec!["null"; count];
            match name {
                "vector" => nulls[2] = "INTEGER",
                "vector_distance" => nulls[2] = "COSINE",
                "vector_norm" => nulls[1] = "EUCLIDEAN",
                _ => {}
            }
            let nulls = nulls.join(", ");
            let query = format!("EXPLAIN RETURN {name}({nulls})");
            assert!(
                db.execute(&query, &Parameters::new()).is_ok(),
                "{query} does not bind"
            );
        }
    }
}

#[test]
fn every_function_of_the_engine_is_listed_for_each_number_of_arguments() {
    for (engine_name, min, max) in Function::arities() {
        let rows: Vec<_> = FUNCTIONS
            .iter()
            .map(|(_, signature, _)| parsed(signature))
            .filter(|(name, ..)| name.eq_ignore_ascii_case(engine_name))
            .collect();
        assert!(!rows.is_empty(), "{engine_name} is not listed");
        let last = if max == usize::MAX { min } else { max };
        for count in min..=last {
            assert!(
                rows.iter()
                    .any(|(_, arguments, _)| counts(arguments).contains(&count)),
                "{engine_name} with {count} arguments is not listed"
            );
        }
    }
}

#[test]
fn the_functions_are_listed_once_each_in_order_of_name() {
    let signatures: Vec<_> = FUNCTIONS
        .iter()
        .map(|(_, signature, _)| *signature)
        .collect();
    let mut sorted = signatures.clone();
    sorted.sort_by_key(|signature| {
        (
            signature.split('(').next().unwrap().to_ascii_lowercase(),
            *signature,
        )
    });
    sorted.dedup();
    assert_eq!(signatures, sorted);
}

#[test]
fn each_deprecated_function_and_its_replacement_are_listed() {
    let names: Vec<&str> = FUNCTIONS
        .iter()
        .map(|(_, signature, _)| parsed(signature).0)
        .collect();
    for (deprecated, replacement) in DEPRECATED {
        assert!(names.contains(&deprecated), "{deprecated}");
        assert!(names.contains(&replacement), "{replacement}");
    }
}
