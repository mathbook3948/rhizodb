//! Checks the query budget against the bytes a query really allocates, which a counting
//! allocator for this test binary alone reports, so a query that passes its budget is shown to
//! hold no more than that budget.

use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Value;

struct Counting;

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(bytes: usize) {
    let now = NOW.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            grew(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        NOW.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(pointer, layout, size) };
        if !moved.is_null() {
            if size > layout.size() {
                grew(size - layout.size());
            } else {
                NOW.fetch_sub(layout.size() - size, Ordering::Relaxed);
            }
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const BUDGET: usize = 32 << 20;

// ast-grep-ignore
// One result row of large strings holds each string once, though the row it came from held them first, so the result rows move the values out of it instead of copying them.
#[test]
fn a_result_row_that_passes_the_budget_holds_no_more_than_it() {
    let db = OpenOptions::new()
        .max_query_bytes(BUDGET)
        .in_memory()
        .unwrap();
    for (text, share) in [
        ("RETURN $s AS a, $s AS b", 0.45),
        ("WITH $s AS a RETURN a, a AS b", 0.3),
        ("UNWIND [1, 2] AS i RETURN i, $s AS a", 0.45),
    ] {
        let size = (BUDGET as f64 * share) as usize;
        let parameters = Parameters::new().with("s", Value::String("x".repeat(size)));
        let before = NOW.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let result = db.execute(text, &parameters);
        let held = PEAK.load(Ordering::Relaxed) - before;
        let result =
            result.unwrap_or_else(|error| panic!("{text} at {share} of the budget: {error}"));
        let expected = Value::String("x".repeat(size));
        for row in result.rows() {
            let strings: Vec<&Value> = row
                .iter()
                .filter(|value| !matches!(value, Value::Integer(_)))
                .collect();
            assert!(
                !strings.is_empty() && strings.iter().all(|value| **value == expected),
                "{text} left a column without its value"
            );
        }
        drop(result);
        let unbudgeted = 2 * size;
        assert!(
            held <= BUDGET + unbudgeted,
            "{text} at {share} of the budget passed it but held {held} bytes, past the budget of \
             {BUDGET} and the {unbudgeted} bytes of its parameter and one evaluation"
        );
    }
}
