# Pattern starts

Decides which node of a `MATCH` pattern a match begins at and how it walks the pattern from there.

## Background

A match that always begins at the leftmost node reads every node of its label, or of the graph, even when a later node is already bound or an index finds it directly. Beginning at that node instead turns such a match into a walk from one node.

## Decisions

- A pattern part whose leftmost node is unbound begins at its leftmost node that an earlier clause or an earlier part of the same `MATCH` binds.
- Otherwise the match picks its start when it runs: of the leftmost node and each later node that an ID lookup or an index lookup serves, the one with the fewest start nodes, with ties going to the leftmost.
- The start nodes of the leftmost node are those its own lookup finds, else the nodes of its label, else all nodes.
- The start nodes of a later node are those its lookup finds.
- A single relationship that an earlier clause binds serves as an ID lookup of the node it is walked from, so a pattern through it begins at its ends.
- A later node's lookup stops once it finds as many nodes as the best start so far, so trying it reads at most as many index entries as that start has nodes, whether those entries sit in the memtable or in the file.
- The leftmost node's label size, when it decides, is read once per read-only statement, and once per run of reading clauses in a statement that writes, which then sees that statement's earlier writes.
- No later node's lookup is tried once a start has at most one node.
- A lookup serves a node as it serves a leftmost one, by the node's label or the type of the first relationship walked from it.
- The size of a later node's label does not choose the start.
- A part keeps its leftmost start when a property map in it reads an element that the part itself binds.
- A match walks from its start toward the leftmost node with each relationship's direction flipped, then from its start toward the rightmost node.
- A part that keeps only its shortest matches runs a breadth-first search from each start node, and may begin at either end, since the shortest walks between two nodes are the same from both.
- A path and a variable-length relationship list hold their elements in the order the pattern writes them, whatever the start.
- Pattern predicates and `COUNT` patterns begin at a bound node the same way, while pattern comprehensions and `MERGE` and `INSERT` patterns keep their written order.
- A match that begins right of its leftmost node does not split across threads, and a match that a later lookup may serve does not take the column hop aggregate, since both read the leftmost node's label.
- Without `ORDER BY`, the rows of a match come in the order its walk finds them, so a moved start may reorder them.
- A `MATCH` of several pattern parts tests a condition of its `WHERE` once the parts it reads are matched, before it searches the parts after them, when the condition is one of the operands that `AND` joins at the top of the `WHERE` and cannot fail.
- A condition that can fail, or that holds a subquery or a function whose value changes between calls, is tested only on whole matches.
- A pattern part after the first that is a lone node pattern, whose labels and properties read nothing its `MATCH` binds, matches the same nodes after every match of the parts before it, so the second search of the part keeps the nodes it matches, and later ones give those again without testing them.
- Such a part tests the conditions that read only its node before it keeps the node.
- Such a part that a property index may look up from a value an earlier part binds is looked up each time instead.
- A search keeps a bounded number of nodes for a part, and searches a part that matches more each time.
- A part that reads the nodes of a label tests its conditions early from its first match, and a part whose start nodes a lookup finds from its second, so a match whose every part a lookup finds once does no more work than testing its whole `WHERE` once.
- Testing a condition early and keeping the nodes of a part change neither the rows of a match nor their order.
- A match that a condition drops early is never completed, so a value error in another condition or in a later part is raised only for the matches that reach it.
- A value error in a property map is raised only for the elements the walk from the start reaches, so a moved start can raise an error that the leftmost start would not, or skip one it would.

## Open

- A pattern with no bound node and no lookup begins at its leftmost node even when a later label holds far fewer nodes, since the engine keeps no relationship counts per node to tell whether that start reads less.
- The order of pattern parts in one `MATCH` stays as written.
- A part that a condition ties to an earlier part by equality, with no index on its property, is still tested node by node for each match of the parts before it, since no part is hashed by a property.
