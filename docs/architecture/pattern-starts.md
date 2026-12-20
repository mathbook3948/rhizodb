# Pattern starts

Decides which node of a `MATCH` pattern a match begins at and how it walks the pattern from there.

## Background

A match that always begins at the leftmost node reads every node of its label, or of the graph, even when a later node is already bound or an index finds it directly. Beginning at that node instead turns such a match into a walk from one node.

## Decisions

- A pattern part begins at a node that an earlier clause or part binds, or else at whichever of the leftmost node and the nodes an ID or index lookup serves has the fewest start nodes, chosen when it runs.
- Only lookups and bound nodes move the start, and the label size of a later node never does.
- A path and a variable-length relationship list hold their elements in the order the pattern writes them, whatever the start.
- `MERGE`, `INSERT`, and pattern comprehensions keep their written order.
- Without `ORDER BY`, the rows of a match come in the order its walk finds them, so a moved start may reorder them.
- A value error in a property map is raised only for the elements the walk reaches, so a moved start may raise or skip an error that the leftmost start would not.

## Open

- A pattern with no bound node and no lookup begins at its leftmost node even when a later label holds far fewer nodes, since the engine keeps no relationship counts per node to tell whether that start reads less.
- The order of pattern parts in one `MATCH` stays as written.
