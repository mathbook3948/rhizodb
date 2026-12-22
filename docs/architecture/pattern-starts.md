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
- A part whose start node an equality ties to a value that differs from row to row, with no index or ID lookup to serve it, finds its start nodes in a hash table of those properties, which the statement builds from the nodes of the label and drops when it ends.
- A table is built only once the part was searched before and the statement tested about as many nodes as the label holds, so a statement never spends much more on a table than on the tests it already did.
- A table holds hashes and node IDs but no values, so its size does not depend on what the properties hold, and a node it gives is tested in full like any other.
- A lookup gives nodes in ID order and is used only where nothing the clause evaluates on a node can fail, so the rows of the match, their order, and its errors are those of testing every node.
- A part that keeps its nodes looks them up in a table only for a match where the table gives fewer nodes than it keeps.
- The tables of a statement take at most a quarter of its memory budget and do not count toward the rows it holds, and a part whose table would pass that tests every node.
- Threads that share a read share its tables.
- A `MERGE` finds the start nodes of its pattern in such a table too, which lives while the clause is applied to its rows and no longer, since other clauses write in between.
- A node the `MERGE` creates joins each table that would have held it, so a later row finds it without the table being built again.
- A write of the `MERGE` that a table cannot follow, which is a property the table hashes or a label gained while a table holds the nodes of one label, drops the tables, and they are built again once enough nodes were tested since.
- The nodes a part keeps are bounded so that a search holds a fixed amount of memory for it, and a part that matches more is searched each time.
- Only the first sixteen parts of a `MATCH` test conditions early or keep nodes, since the search tracks them in a small set of bits, and the parts after them wait for whole matches.
- Testing a condition early and keeping the nodes of a part change neither the rows of a match nor their order.
- A match that a condition drops early is never completed, so a value error in another condition or in a later part is raised only for the matches that reach it.
- A variable-length relationship with no upper bound tries each relationship once and gives each end node once where the query cannot tell two walks to the same node apart: its `MATCH` holds no other relationship, names neither the walk nor a path, and feeds `DISTINCT`, aggregates that each ignore repeats, or a test that a match exists.
- Those end nodes come in the order that walking every trail first reaches them, so the rows and their order are those of walking every trail.
- A search for the shortest walks to one end node, which is bound already or is the only node a lookup of the end's pattern finds, also searches from that end once it has read more than a short search reads, and then begins again among the nodes on the shortest walks between the two, which gives the walks of the search from the start alone in the same order.
- The search from both ends reads no more than the search from the start has read so far, and the two take turns, since the end may have far more relationships than the start and nothing says so before they are read.
- A search whose one end is its own start runs from the start alone, since the two sides would begin on the same node and meet before any relationship is read.
- The search for the circuits of an undirected `ALL SHORTEST` reaches a node once for each relationship of the start, so its time and memory grow with the start's degree times the nodes within the circuit's length, and the query's limits stop it.
- A hop to a node that is bound already reads the relationships at that node instead when the node it comes from has more than a few dozen and the bound node has fewer, since the relationships between two nodes are listed under both in the same order.

## Open

- A pattern with no bound node and no lookup begins at its leftmost node even when a later label holds far fewer nodes, since the engine keeps no relationship counts per node to tell whether that start reads less.
- The order of pattern parts in one `MATCH` stays as written.
- A part tied by equality is still tested node by node for each match before it when another condition can fail, such as `b.k % 7 = 1`, when only a node after the leftmost one or a relationship is tied, since beginning there would reorder the rows, and when `IN` ties it.
- A variable-length relationship with an upper bound, or with another relationship in its `MATCH`, walks every trail even when the query reads only its distinct end nodes.
