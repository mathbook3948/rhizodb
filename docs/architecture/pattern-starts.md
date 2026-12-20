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
- A `MATCH` of several pattern parts tests a condition of its `WHERE` once the parts it reads are matched, before it searches the parts after them, when the condition is one of the operands that `AND` joins at the top of the `WHERE` and cannot fail.
- A pattern part after the first that is a lone node pattern, whose labels and properties read nothing its `MATCH` binds, keeps the nodes it matches at its second search and gives those again afterwards, up to a bound, unless an index looks the part up from an earlier part.
- A part whose start nodes a lookup finds tests conditions early only from its second match, so a match whose every part a lookup finds once does no extra work.
- The nodes a part keeps are bounded so that a search holds a fixed amount of memory for it, and a part that matches more is searched each time.
- Only the first sixteen parts of a `MATCH` test conditions early or keep nodes, since the search tracks them in a small set of bits, and the parts after them wait for whole matches.
- Testing a condition early and keeping the nodes of a part change neither the rows of a match nor their order.
- A match that a condition drops early is never completed, so a value error in another condition or in a later part is raised only for the matches that reach it.

## Open

- A pattern with no bound node and no lookup begins at its leftmost node even when a later label holds far fewer nodes, since the engine keeps no relationship counts per node to tell whether that start reads less.
- The order of pattern parts in one `MATCH` stays as written.
- A part that a condition ties to an earlier part by equality, with no index on its property, is still tested node by node for each match of the parts before it, since no part is hashed by a property.
