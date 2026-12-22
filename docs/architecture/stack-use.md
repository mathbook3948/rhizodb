# Stack use

Decides how RhizoDB keeps every query within a bounded thread stack, whatever its input.

## Background

A host calls RhizoDB on threads of its own, often with the 2 MiB stack Rust gives a spawned thread, and a stack overflow aborts the whole host process. Query text, parameters, procedure results, and the shape of the graph all come from outside RhizoDB.

## Decisions

- A query, from parsing its text to returning its last value, fits in 1 MiB of thread stack in both debug and release builds, so a thread with the 2 MiB default keeps half of it for the host.
- No input can overflow the stack: each recursion is either bounded by a limit that fails with an error kind or replaced by a loop over a stack on the heap.
- The parser bounds how deeply query text nests, and every pass after it recurses no deeper than the parser allowed.
- A long chain of operators of one precedence spends one nesting level, not one per operator, so the nesting limit never caps the length of a flat expression.
- Conditions that a later pass joins from a flat list in the text, such as the `WHERE`s inside the elements of a pattern, are joined in a balanced tree, and the parser counts that tree's depth toward its limit.
- Values a query handles have a nesting limit of their own, and a host value of any depth is refused without recursing over it.
- Streamed clause execution and pattern matching keep their state on heap stacks, so neither the number of clauses nor the length of a path deepens the call stack.
- Stored property values keep their own, lower nesting limit.
- Tests check the budget on release builds, since inlining changes frame sizes from one target and toolchain to the next.

## Open

- How to give debug builds, whose frames are unoptimized, the same room to spare at the parser's limit as release builds.
