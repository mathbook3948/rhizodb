# Query language

Decides which query syntax RhizoDB accepts and in what order features arrive.

## Background

GQL is the reference language, but the only public conformance suite is the openCypher TCK, and its setup queries use Cypher syntax. The accepted syntax decides how much of that suite can run unchanged.

## Decisions

- Where GQL and Cypher differ, the GQL form is canonical.
- Cypher's `CREATE` is accepted as an extension with the meaning of GQL `INSERT`, so TCK setup queries run unchanged.
- Cypher names and forms are accepted next to the GQL ones wherever they do not conflict, so queries written for either run.
- Where GQL and openCypher say nothing, a feature follows Neo4j's documented behavior, including Cypher 25 additions, so queries written for Neo4j run unchanged.
- Schema commands take Neo4j's syntax and accept Neo4j-only tuning options without effect, so scripts Neo4j exports run unchanged.
- Further features are ordered by how many TCK scenarios they unlock.
- A feature that is not supported fails as a syntax error of kind unsupported feature, never by being ignored or approximated.
- A type error that the query text alone determines fails the query before it reads data, wherever it appears in the query.
- An error that depends on values, such as overflow, division by zero, or the type of stored data, fails only when a row reaches it.
- Parameters are data and never take part in the type checks made on the query text.
- A procedure is a Rust function the host registers, and it sees only its arguments, never the graph.
- Only the engine's built-in procedures, in the reserved `db` namespace, read the graph, and no procedure writes it.
- `IN TRANSACTIONS` runs only in a query that `Database::execute` runs on its own, since it commits transactions of its own.
- `IN CONCURRENT TRANSACTIONS` runs its batches one after another, since a database commits one write transaction at a time.
- Every stored relationship is directed, so the undirected edge forms with `~` match no relationship.
- Which of several equally short matches `ANY SHORTEST` keeps is left unspecified.
- A shortest-path selector treats a node as its own end like any other pair: it keeps the empty path where the pattern takes it, and otherwise the shortest path of at least one relationship that comes back to the node.
- `EXPLAIN` picks each step by calling the functions the run calls, so it never describes a plan the run does not take.
- A value a query builds is bounded in list items, map entries, and string bytes, so no single value can exhaust memory.
- Regular expressions run in linear time, so they accept no lookaround or backreferences.
- Floats convert to strings in the same form as the openCypher reference implementation.
- Temporal values follow openCypher and the string forms the TCK expects, and a value built without a time zone gets UTC.
- A temporal constructor reads text by a `format()` pattern as Java's `DateTimeFormatter.ofPattern(pattern, Locale.US)` parses it with its smart resolver, so text Neo4j reads by a pattern reads the same here.
- A text that Java's parser rejects is read again with every offset taken at its full length, so an offset `format()` printed reads back by the same pattern.
- Points follow Cypher's `POINT` type.
- UUIDs follow Cypher's `UUID` type and, as in Neo4j, compare only for equality, so `<` and `>` give null and `<=` and `>=` hold only for equal UUIDs.
- Vectors follow Cypher 25's `VECTOR` type, and as in Neo4j a vector can be stored as a property while a list that holds one cannot.
- `vector_distance` and `vector_norm` compute in single precision, as Neo4j documents, and a metric must be a bare name in the query text, so a string, parameter, or variable there fails as a syntax error.
- A vector measure whose single-precision sums leave the single-precision range takes those sums in double precision and rounds the result, so a result that fits is not lost to a step on the way.

## Open

- Whether a variable, alias, or `YIELD` name that is a reserved word fails where it is bound, as in Cypher, rather than where the query reads it back.
- What `TRUE`, `FALSE`, `NULL`, `DISTINCT`, and `NOT` mean when bound as a variable, since reading one back now gives the literal, the modifier, or the operator instead of the variable.
