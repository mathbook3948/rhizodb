# Column scans

Decides how a query that reads every node of a label tests, sorts, groups, and returns its properties.

## Background

Node properties are stored as typed columns per row group, but the executor evaluated each node as a row of decoded values. A scan over many nodes spent most of its time building rows and values for nodes it then discarded.

## Decisions

- A scan tests nodes on their stored column values in place and builds a row only for a node that passes.
- A scan answers and fails exactly as testing each row in turn does, whichever columns it reads first.
- Any condition or pattern a scan cannot evaluate leaves the whole clause to the row-at-a-time path rather than splitting it between the two.
- A value read by a scan is the value the transaction sees, its own uncommitted changes included.
- An aggregate over every relationship of a type folds stored chunks only for values whose result no order of rows can change, and leaves anything else to the row-at-a-time path.
- That fold also takes a `WHERE` or a property map that compares properties of the relationship with integers that no row changes, or tests them for null, and leaves the clause to the row-at-a-time path once a compared property holds a value that is not an integer.

## Open

None
