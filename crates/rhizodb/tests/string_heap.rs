//! A query that reads one long string in many rows allocates its bytes no more than a few times,
//! however many rows read or hold it. The scenarios run in one test, since other tests on other
//! threads would move the count.

use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Value;

struct Counting;

static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCATED.fetch_add(size.saturating_sub(layout.size()), Ordering::Relaxed);
        unsafe { System.realloc(pointer, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn rows_that_read_or_hold_one_long_string_share_its_bytes() {
    let text = 1 << 20;
    let rows = 1000;
    let db = OpenOptions::new().threads(1).in_memory().unwrap();
    let mut parameters = Parameters::new();
    parameters.insert("text", Value::String("t".repeat(text)));
    db.execute("CREATE (:S {text: $text})", &parameters)
        .unwrap();
    for query in [
        "WITH $text AS s UNWIND range(1, $rows) AS i WITH s, i RETURN count(s)",
        "WITH $text AS s UNWIND range(1, $rows) AS i RETURN count(coalesce(s, ''))",
        "WITH $text AS s UNWIND range(1, $rows) AS i WITH s, i ORDER BY i DESC RETURN count(s)",
        "WITH $text AS s UNWIND range(1, $rows) AS i RETURN count(DISTINCT [s, i])",
        "MATCH (n:S) WITH n.text AS s UNWIND range(1, $rows) AS i WITH s, i RETURN count(s)",
        "WITH $text AS s UNWIND range(1, $rows) AS i RETURN count(substring(s, 0))",
    ] {
        parameters.insert("rows", Value::Integer(rows));
        let before = ALLOCATED.load(Ordering::Relaxed);
        let result = db.execute(query, &parameters).unwrap();
        let allocated = ALLOCATED.load(Ordering::Relaxed) - before;
        assert_eq!(result.rows(), [vec![Value::Integer(rows)]], "{query}");
        assert!(allocated < 8 * text, "{query}: {allocated} bytes");
    }
}
