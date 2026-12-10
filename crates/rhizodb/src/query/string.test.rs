use super::*;
use crate::graph::Cell;
use crate::graph::Text;

fn long(byte: char) -> String {
    byte.to_string().repeat(COPIED_BYTES + 1)
}

#[test]
fn a_value_takes_no_more_room_for_its_two_kinds_of_string() {
    assert_eq!(size_of::<Datum>(), 56);
}

#[test]
fn a_string_is_shared_only_past_the_length_a_copy_costs_less_up_to() {
    let short = "s".repeat(COPIED_BYTES);
    assert!(matches!(Datum::string(short.clone()), Datum::String(_)));
    assert!(matches!(
        Datum::of_cell(Cell::Str(Text::of(&short))),
        Ok(Datum::String(_))
    ));
    assert!(matches!(Datum::string(long('s')), Datum::LongString(_)));
    assert!(matches!(
        Datum::of_cell(Cell::Str(Text::of(&long('s')))),
        Ok(Datum::LongString(_))
    ));
}

#[test]
fn a_long_string_counts_once_while_held_and_gives_its_bytes_back_as_it_drops() {
    let ledger = Arc::new(Ledger::default());
    let StringValue::Shared(read) = StringValue::from(long('r').as_str()) else {
        panic!("a long string is shared");
    };
    let StringValue::Shared(built) = StringValue::from(long('b')) else {
        panic!("a long string is shared");
    };
    assert!(matches!(read, Shared::Read(_)));
    assert!(matches!(built, Shared::Built(_)));
    {
        let _entered = ledger.enter();
        for text in [&read, &built, &read.clone(), &built.clone()] {
            assert!(text.hold());
        }
    }
    assert_eq!(ledger.live(), 2 * (COPIED_BYTES + 1));
    drop(read);
    assert_eq!(ledger.live(), COPIED_BYTES + 1);
    assert_eq!(StringValue::Shared(built).into_string(), long('b'));
    assert_eq!(ledger.live(), 0);
}

#[test]
fn a_long_string_held_on_a_thread_that_entered_no_ledger_counts_nowhere() {
    let StringValue::Shared(text) = StringValue::from(long('n').as_str()) else {
        panic!("a long string is shared");
    };
    assert!(!text.hold());
}
