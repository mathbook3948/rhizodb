# Stack use

Decides how RhizoDB keeps every query within a bounded thread stack, whatever its input.

## Background

A host calls RhizoDB on threads of its own, often with the 2 MiB stack Rust gives a spawned thread, and a stack overflow aborts the whole host process. Query text, parameters, procedure results, and the shape of the graph all come from outside RhizoDB.

## Decisions

- A query, from parsing its text to returning its last value, fits in 1 MiB of thread stack in both debug and release builds, so a thread with the 2 MiB default keeps half of it for the host.
- No input can overflow the stack: each recursion is either bounded by a limit that fails with an error kind or replaced by a loop over a stack on the heap.
- The parser bounds how deeply query text nests and fails past that with `SyntaxErrorKind::NestingTooDeep`.
- A chain of one of `AND`, `OR`, and `XOR` is parsed into a balanced tree, and a chain of comparisons is kept flat, so neither spends a nesting level per operator.
- A chain of arithmetic or concatenating operators of one precedence is kept flat from the parser to evaluation and applied from the left, and so spends one nesting level whatever its length, while every other infix operator spends one per operator.
- A pass after parsing reads the start of such a chain as an expression of its own wherever the nested form would, so the start can name a projected item or grouping key and, when it reads no row, be checked before any row is read.
- A list the query text spells flat, such as the tests of a simple `CASE` branch or the conditions of a column scan, is joined into a balanced tree wherever a later pass turns it into a tree.
- Every pass after parsing, from binding and type checks to evaluation and dropping the plan, recurses no deeper than the parser allowed.
- A function that recurses over the query keeps its frame small, so a large `match` hands each case to a function of its own, marked `#[inline(never)]` so the compiler cannot merge the cases back into one frame, and large syntax tree variants are boxed.
- Tests run queries nested to the parser's limit on half of that 1 MiB in release builds, since inlining changes frame sizes from one target and toolchain to the next.
- A value in a query nests lists and maps at most 128 levels deep.
- A parameter, a procedure result, or a list or map a query builds past that depth fails with `ErrorKind::NestingTooDeep`.
- A parameter's depth is checked with a loop before it is converted, and a procedure result that is too deep is dropped with a loop, so a host value of any depth is refused without recursing over it.
- The streamed runs on one thread hold a bounded number of clauses between them, nested runs included, since each keeps frames on the stack while a row passes through it, and a run that would pass the bound applies its clauses one at a time instead, so a long run of clauses costs memory for its rows rather than stack.
- Pattern matching keeps its search on a stack on the heap, so neither the number of steps in a pattern nor the length of a variable-length path deepens the call stack.
- A regular expression nests its syntax at most 64 levels deep, each group, repetition, alternation, and class adding a level, and fails past that with `ErrorKind::InvalidRegex`.
- Stored property values keep their own, lower nesting limit.

## Open

- How to give debug builds, whose frames are unoptimized, the same room to spare at the parser's limit as release builds.
