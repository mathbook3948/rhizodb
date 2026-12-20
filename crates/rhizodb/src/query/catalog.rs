//! The functions that `SHOW FUNCTIONS` lists, with their signatures as Neo4j writes them.

/// Each function the engine provides, as its category, its signature, and its description, one
/// entry for each number of arguments it takes, ordered by name.
pub(crate) const FUNCTIONS: [(&str, &str, &str); 189] = [
    (
        "Numeric",
        "abs(input :: INTEGER | FLOAT) :: INTEGER | FLOAT",
        "Returns the absolute value of a number.",
    ),
    (
        "Trigonometric",
        "acos(input :: FLOAT) :: FLOAT",
        "Returns the arccosine of a number in radians.",
    ),
    (
        "Predicate",
        "all(variable :: VARIABLE IN list :: LIST<ANY> WHERE predicate :: ANY) :: BOOLEAN",
        "Returns true if the predicate holds for all elements of the list.",
    ),
    (
        "Predicate",
        "allReduce(accumulator :: VARIABLE = initial :: ANY, stepVariable :: VARIABLE IN list :: LIST<ANY> | reductionFunction :: ANY, predicate :: BOOLEAN) :: BOOLEAN",
        "Returns true if the predicate holds for the accumulated value after each element of the list.",
    ),
    (
        "Predicate",
        "any(variable :: VARIABLE IN list :: LIST<ANY> WHERE predicate :: ANY) :: BOOLEAN",
        "Returns true if the predicate holds for at least one element of the list.",
    ),
    (
        "Trigonometric",
        "asin(input :: FLOAT) :: FLOAT",
        "Returns the arcsine of a number in radians.",
    ),
    (
        "Trigonometric",
        "atan(input :: FLOAT) :: FLOAT",
        "Returns the arctangent of a number in radians.",
    ),
    (
        "Trigonometric",
        "atan2(y :: FLOAT, x :: FLOAT) :: FLOAT",
        "Returns the arctangent of a set of coordinates in radians.",
    ),
    (
        "Aggregating",
        "avg(input :: INTEGER | FLOAT) :: FLOAT",
        "Returns the average of a set of numbers, skipping nulls.",
    ),
    (
        "String",
        "btrim(original :: STRING) :: STRING",
        "Returns a string without leading and trailing whitespace.",
    ),
    (
        "String",
        "btrim(original :: STRING, trimCharacterString :: STRING) :: STRING",
        "Returns a string without the given leading and trailing characters.",
    ),
    (
        "String",
        "byte_length(input :: STRING) :: INTEGER",
        "Returns the number of bytes of a string in UTF-8.",
    ),
    (
        "Scalar",
        "cardinality(input :: LIST<ANY>) :: INTEGER",
        "Returns the number of elements of a list.",
    ),
    (
        "Numeric",
        "ceil(input :: FLOAT) :: FLOAT",
        "Returns the smallest whole number not less than the input.",
    ),
    (
        "Numeric",
        "ceiling(input :: FLOAT) :: FLOAT",
        "Returns the smallest whole number not less than the input.",
    ),
    (
        "Scalar",
        "char_length(input :: STRING) :: INTEGER",
        "Returns the number of Unicode characters in a string.",
    ),
    (
        "Scalar",
        "character_length(input :: STRING) :: INTEGER",
        "Returns the number of Unicode characters in a string.",
    ),
    (
        "Scalar",
        "coalesce(input :: ANY) :: ANY",
        "Returns the first of its arguments that is not null.",
    ),
    (
        "List",
        "coll.distinct(list :: LIST<ANY>) :: LIST<ANY>",
        "Returns a list without its duplicate values, in the order each value first appears.",
    ),
    (
        "List",
        "coll.flatten(list :: LIST<ANY>, depth = 1 :: INTEGER) :: LIST<ANY>",
        "Returns a list with its nested lists flattened into it, down to the given depth.",
    ),
    (
        "List",
        "coll.hasAllOf(list :: LIST<ANY>, subset :: LIST<ANY>) :: BOOLEAN",
        "Returns true if every value of the subset is in the list, false if one is missing, and null if a null leaves it unknown.",
    ),
    (
        "List",
        "coll.hasAnyOf(list1 :: LIST<ANY>, list2 :: LIST<ANY>) :: BOOLEAN",
        "Returns true if a value of the second list is in the first, false if none is, and null if a null leaves it unknown.",
    ),
    (
        "List",
        "coll.hasNoneOf(list1 :: LIST<ANY>, list2 :: LIST<ANY>) :: BOOLEAN",
        "Returns true if no value of the second list is in the first, false if one is, and null if a null leaves it unknown.",
    ),
    (
        "List",
        "coll.indexOf(list :: LIST<ANY>, value :: ANY) :: INTEGER",
        "Returns the zero-based index of the first item of a list equal to a value, or -1 when there is none.",
    ),
    (
        "List",
        "coll.insert(list :: LIST<ANY>, index :: INTEGER, value :: ANY) :: LIST<ANY>",
        "Returns a list with a value inserted at a zero-based index.",
    ),
    (
        "List",
        "coll.max(list :: LIST<ANY>) :: ANY",
        "Returns the largest value of a list in the order ORDER BY uses, skipping nulls.",
    ),
    (
        "List",
        "coll.min(list :: LIST<ANY>) :: ANY",
        "Returns the smallest value of a list in the order ORDER BY uses, skipping nulls.",
    ),
    (
        "List",
        "coll.remove(list :: LIST<ANY>, index :: INTEGER) :: LIST<ANY>",
        "Returns a list without the item at a zero-based index.",
    ),
    (
        "List",
        "coll.sort(list :: LIST<ANY>) :: LIST<ANY>",
        "Returns a list sorted in the order ORDER BY uses.",
    ),
    (
        "List",
        "coll.zip(list1 :: LIST<ANY>, list2 :: LIST<ANY>) :: LIST<ANY>",
        "Returns a list of lists that each hold the items at one index of the given lists, padded with nulls to the longest.",
    ),
    (
        "Aggregating",
        "collect(input :: ANY) :: LIST<ANY>",
        "Returns a list of the values of a set, skipping nulls.",
    ),
    (
        "Aggregating",
        "collect_list(input :: ANY) :: LIST<ANY>",
        "Returns a list of the values of a set, skipping nulls.",
    ),
    (
        "Trigonometric",
        "cos(input :: FLOAT) :: FLOAT",
        "Returns the cosine of an angle in radians.",
    ),
    (
        "Trigonometric",
        "cosh(input :: FLOAT) :: FLOAT",
        "Returns the hyperbolic cosine of a number.",
    ),
    (
        "Trigonometric",
        "cot(input :: FLOAT) :: FLOAT",
        "Returns the cotangent of an angle in radians.",
    ),
    (
        "Trigonometric",
        "coth(input :: FLOAT) :: FLOAT",
        "Returns the hyperbolic cotangent of a number.",
    ),
    (
        "Aggregating",
        "count(input :: ANY) :: INTEGER",
        "Returns the number of values or rows of a set, skipping nulls.",
    ),
    (
        "Temporal",
        "date(input = DEFAULT_TEMPORAL_ARGUMENT :: ANY, pattern = null :: STRING) :: DATE",
        "Creates a date from a string, read by an optional pattern, a map, or another temporal value, or gives today's date.",
    ),
    (
        "Temporal",
        "date.realtime(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: DATE",
        "Returns the current date by the real-time clock.",
    ),
    (
        "Temporal",
        "date.statement(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: DATE",
        "Returns the date when the statement started.",
    ),
    (
        "Temporal",
        "date.transaction(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: DATE",
        "Returns the date when the transaction started.",
    ),
    (
        "Temporal",
        "date.truncate(unit :: STRING, input :: ANY, fields = null :: MAP) :: DATE",
        "Truncates a temporal value to a date at the given unit.",
    ),
    (
        "Temporal",
        "datetime(input = DEFAULT_TEMPORAL_ARGUMENT :: ANY, pattern = null :: STRING) :: ZONED DATETIME",
        "Creates a zoned datetime from a string, read by an optional pattern, a map, or another temporal value, or gives the current one.",
    ),
    (
        "Temporal",
        "datetime.fromepoch(seconds :: INTEGER, nanoseconds :: INTEGER) :: ZONED DATETIME",
        "Creates a zoned datetime from the seconds and nanoseconds since the Unix epoch.",
    ),
    (
        "Temporal",
        "datetime.fromepochmillis(milliseconds :: INTEGER) :: ZONED DATETIME",
        "Creates a zoned datetime from the milliseconds since the Unix epoch.",
    ),
    (
        "Temporal",
        "datetime.realtime(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: ZONED DATETIME",
        "Returns the current zoned datetime by the real-time clock.",
    ),
    (
        "Temporal",
        "datetime.statement(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: ZONED DATETIME",
        "Returns the zoned datetime when the statement started.",
    ),
    (
        "Temporal",
        "datetime.transaction(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: ZONED DATETIME",
        "Returns the zoned datetime when the transaction started.",
    ),
    (
        "Temporal",
        "datetime.truncate(unit :: STRING, input :: ANY, fields = null :: MAP) :: ZONED DATETIME",
        "Truncates a temporal value to a zoned datetime at the given unit.",
    ),
    (
        "Trigonometric",
        "degrees(input :: FLOAT) :: FLOAT",
        "Converts radians to degrees.",
    ),
    (
        "Temporal",
        "duration(input :: ANY) :: DURATION",
        "Creates a duration from a map of its components or an ISO 8601 string.",
    ),
    (
        "Temporal",
        "duration.between(from :: ANY, to :: ANY) :: DURATION",
        "Returns the duration from one temporal value to another, in months, days, seconds, and nanoseconds.",
    ),
    (
        "Temporal",
        "duration.inDays(from :: ANY, to :: ANY) :: DURATION",
        "Returns the duration from one temporal value to another in whole days.",
    ),
    (
        "Temporal",
        "duration.inMonths(from :: ANY, to :: ANY) :: DURATION",
        "Returns the duration from one temporal value to another in whole months.",
    ),
    (
        "Temporal",
        "duration.inSeconds(from :: ANY, to :: ANY) :: DURATION",
        "Returns the duration from one temporal value to another in seconds and nanoseconds.",
    ),
    (
        "Temporal",
        "duration_between(from :: ANY, to :: ANY) :: DURATION",
        "Returns the duration from one temporal value to another, in months, days, seconds, and nanoseconds.",
    ),
    (
        "Logarithmic",
        "e() :: FLOAT",
        "Returns the base of the natural logarithm, e.",
    ),
    (
        "Scalar",
        "elementId(input :: NODE | RELATIONSHIP) :: STRING",
        "Returns the element id of a node or relationship.",
    ),
    (
        "Scalar",
        "endNode(input :: RELATIONSHIP) :: NODE",
        "Returns the end node of a relationship.",
    ),
    (
        "Predicate",
        "exists(input :: ANY) :: BOOLEAN",
        "Returns true if the value is not null.",
    ),
    (
        "Logarithmic",
        "exp(input :: FLOAT) :: FLOAT",
        "Returns e raised to the input.",
    ),
    (
        "Numeric",
        "floor(input :: FLOAT) :: FLOAT",
        "Returns the largest whole number not greater than the input.",
    ),
    (
        "Temporal",
        "format(value :: ANY, pattern = null :: STRING) :: STRING",
        "Returns a temporal value as text, in its ISO form or by a Java DateTimeFormatter pattern.",
    ),
    (
        "Trigonometric",
        "haversin(input :: FLOAT) :: FLOAT",
        "Returns half the versine of an angle in radians.",
    ),
    (
        "Scalar",
        "head(list :: LIST<ANY>) :: ANY",
        "Returns the first element of a list.",
    ),
    (
        "Scalar",
        "id(input :: NODE | RELATIONSHIP) :: INTEGER",
        "Returns the id of a node or relationship.",
    ),
    (
        "Predicate",
        "isEmpty(input :: LIST<ANY> | MAP | STRING) :: BOOLEAN",
        "Returns true if the list, map, or string has no elements, keys, or characters.",
    ),
    (
        "Numeric",
        "isNaN(input :: INTEGER | FLOAT) :: BOOLEAN",
        "Returns true if the number is NaN.",
    ),
    (
        "List",
        "keys(input :: MAP | NODE | RELATIONSHIP) :: LIST<STRING>",
        "Returns the property keys of a node or relationship, or the keys of a map.",
    ),
    (
        "List",
        "labels(input :: NODE) :: LIST<STRING>",
        "Returns the labels of a node.",
    ),
    (
        "Scalar",
        "last(list :: LIST<ANY>) :: ANY",
        "Returns the last element of a list.",
    ),
    (
        "String",
        "left(original :: STRING, length :: INTEGER) :: STRING",
        "Returns the first characters of a string, up to the length.",
    ),
    (
        "Scalar",
        "length(input :: PATH) :: INTEGER",
        "Returns the number of relationships in a path.",
    ),
    (
        "Logarithmic",
        "ln(base :: FLOAT, input :: FLOAT) :: FLOAT",
        "Returns the logarithm of a number to the given base.",
    ),
    (
        "Logarithmic",
        "ln(input :: FLOAT) :: FLOAT",
        "Returns the natural logarithm of a number.",
    ),
    (
        "Temporal",
        "local_datetime(input = DEFAULT_TEMPORAL_ARGUMENT :: ANY, pattern = null :: STRING) :: LOCAL DATETIME",
        "Creates a local datetime from a string, read by an optional pattern, a map, or another temporal value, or gives the current one.",
    ),
    (
        "Temporal",
        "local_time(input = DEFAULT_TEMPORAL_ARGUMENT :: ANY, pattern = null :: STRING) :: LOCAL TIME",
        "Creates a local time from a string, read by an optional pattern, a map, or another temporal value, or gives the current one.",
    ),
    (
        "Temporal",
        "localdatetime(input = DEFAULT_TEMPORAL_ARGUMENT :: ANY, pattern = null :: STRING) :: LOCAL DATETIME",
        "Creates a local datetime from a string, read by an optional pattern, a map, or another temporal value, or gives the current one.",
    ),
    (
        "Temporal",
        "localdatetime.realtime(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: LOCAL DATETIME",
        "Returns the current local datetime by the real-time clock.",
    ),
    (
        "Temporal",
        "localdatetime.statement(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: LOCAL DATETIME",
        "Returns the local datetime when the statement started.",
    ),
    (
        "Temporal",
        "localdatetime.transaction(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: LOCAL DATETIME",
        "Returns the local datetime when the transaction started.",
    ),
    (
        "Temporal",
        "localdatetime.truncate(unit :: STRING, input :: ANY, fields = null :: MAP) :: LOCAL DATETIME",
        "Truncates a temporal value to a local datetime at the given unit.",
    ),
    (
        "Temporal",
        "localtime(input = DEFAULT_TEMPORAL_ARGUMENT :: ANY, pattern = null :: STRING) :: LOCAL TIME",
        "Creates a local time from a string, read by an optional pattern, a map, or another temporal value, or gives the current one.",
    ),
    (
        "Temporal",
        "localtime.realtime(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: LOCAL TIME",
        "Returns the current local time by the real-time clock.",
    ),
    (
        "Temporal",
        "localtime.statement(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: LOCAL TIME",
        "Returns the local time when the statement started.",
    ),
    (
        "Temporal",
        "localtime.transaction(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: LOCAL TIME",
        "Returns the local time when the transaction started.",
    ),
    (
        "Temporal",
        "localtime.truncate(unit :: STRING, input :: ANY, fields = null :: MAP) :: LOCAL TIME",
        "Truncates a temporal value to a local time at the given unit.",
    ),
    (
        "Logarithmic",
        "log(base :: FLOAT, input :: FLOAT) :: FLOAT",
        "Returns the logarithm of a number to the given base.",
    ),
    (
        "Logarithmic",
        "log(input :: FLOAT) :: FLOAT",
        "Returns the natural logarithm of a number.",
    ),
    (
        "Logarithmic",
        "log10(input :: FLOAT) :: FLOAT",
        "Returns the common logarithm, base 10, of a number.",
    ),
    (
        "String",
        "lower(input :: STRING) :: STRING",
        "Returns a string in lowercase.",
    ),
    (
        "String",
        "ltrim(original :: STRING) :: STRING",
        "Returns a string without leading whitespace.",
    ),
    (
        "String",
        "ltrim(original :: STRING, trimCharacterString :: STRING) :: STRING",
        "Returns a string without the given leading characters.",
    ),
    (
        "Aggregating",
        "max(input :: ANY) :: ANY",
        "Returns the largest value of a set, skipping nulls.",
    ),
    (
        "Aggregating",
        "min(input :: ANY) :: ANY",
        "Returns the smallest value of a set, skipping nulls.",
    ),
    (
        "Numeric",
        "mod(dividend :: INTEGER | FLOAT, divisor :: INTEGER | FLOAT) :: INTEGER | FLOAT",
        "Returns the remainder of dividing the dividend by the divisor.",
    ),
    (
        "List",
        "nodes(input :: PATH) :: LIST<NODE>",
        "Returns the nodes of a path.",
    ),
    (
        "Predicate",
        "none(variable :: VARIABLE IN list :: LIST<ANY> WHERE predicate :: ANY) :: BOOLEAN",
        "Returns true if the predicate holds for no element of the list.",
    ),
    (
        "String",
        "normalize(input :: STRING) :: STRING",
        "Returns a string in Unicode normal form NFC.",
    ),
    (
        "String",
        "normalize(input :: STRING, normalForm :: STRING) :: STRING",
        "Returns a string in the given Unicode normal form.",
    ),
    (
        "Scalar",
        "nullIf(v1 :: ANY, v2 :: ANY) :: ANY",
        "Returns null if the two values are equal, and otherwise the first value.",
    ),
    (
        "String",
        "octet_length(input :: STRING) :: INTEGER",
        "Returns the number of bytes of a string in UTF-8.",
    ),
    (
        "Scalar",
        "path_length(input :: PATH) :: INTEGER",
        "Returns the number of relationships in a path.",
    ),
    (
        "Aggregating",
        "percentile_cont(input :: FLOAT, percentile :: FLOAT) :: FLOAT",
        "Returns the percentile of a set of numbers, interpolating between the two nearest values.",
    ),
    (
        "Aggregating",
        "percentile_disc(input :: INTEGER | FLOAT, percentile :: FLOAT) :: INTEGER | FLOAT",
        "Returns the value of a set of numbers nearest to the percentile.",
    ),
    (
        "Aggregating",
        "percentileCont(input :: FLOAT, percentile :: FLOAT) :: FLOAT",
        "Returns the percentile of a set of numbers, interpolating between the two nearest values.",
    ),
    (
        "Aggregating",
        "percentileDisc(input :: INTEGER | FLOAT, percentile :: FLOAT) :: INTEGER | FLOAT",
        "Returns the value of a set of numbers nearest to the percentile.",
    ),
    (
        "Trigonometric",
        "pi() :: FLOAT",
        "Returns the mathematical constant pi.",
    ),
    (
        "Spatial",
        "point(input :: MAP) :: POINT",
        "Returns a 2D or 3D point object, given two or respectively three coordinate values in the Cartesian coordinate system or WGS 84 geographic coordinate system.",
    ),
    (
        "Spatial",
        "point.distance(from :: POINT, to :: POINT) :: FLOAT",
        "Returns a FLOAT representing the distance between any two points in the same CRS. If the points are in the WGS 84 CRS, the function returns the geodesic distance (i.e., the shortest path along the curved surface of the Earth). If the points are in a Cartesian CRS, the function returns the Euclidean distance (i.e., the shortest straight-line distance in a flat, planar space).",
    ),
    (
        "Spatial",
        "point.withinBBox(point :: POINT, lowerLeft :: POINT, upperRight :: POINT) :: BOOLEAN",
        "Returns true if the provided point is within the bounding box defined by the two provided points, lowerLeft and upperRight.",
    ),
    (
        "Numeric",
        "power(base :: INTEGER | FLOAT, exponent :: INTEGER | FLOAT) :: FLOAT",
        "Returns the base raised to the exponent.",
    ),
    (
        "Scalar",
        "properties(input :: MAP | NODE | RELATIONSHIP) :: MAP",
        "Returns a map of the properties of a node or relationship, or the map itself.",
    ),
    (
        "Trigonometric",
        "radians(input :: FLOAT) :: FLOAT",
        "Converts degrees to radians.",
    ),
    (
        "Numeric",
        "rand() :: FLOAT",
        "Returns a random float from 0, included, to 1, excluded.",
    ),
    (
        "Scalar",
        "randomUUID() :: STRING",
        "Returns a random UUID string.",
    ),
    (
        "List",
        "range(start :: INTEGER, end :: INTEGER) :: LIST<INTEGER>",
        "Returns the integers from start to end, both included.",
    ),
    (
        "List",
        "range(start :: INTEGER, end :: INTEGER, step :: INTEGER) :: LIST<INTEGER>",
        "Returns the integers from start to end, both included, a step apart.",
    ),
    (
        "List",
        "reduce(accumulator :: VARIABLE = initial :: ANY, variable :: VARIABLE IN list :: LIST<ANY> | expression :: ANY) :: ANY",
        "Evaluates the expression for each element of the list, carrying the result in the accumulator.",
    ),
    (
        "List",
        "relationships(input :: PATH) :: LIST<RELATIONSHIP>",
        "Returns the relationships of a path.",
    ),
    (
        "String",
        "replace(original :: STRING, search :: STRING, replace :: STRING) :: STRING",
        "Returns a string with every occurrence of the search string replaced.",
    ),
    (
        "List",
        "reverse(input :: STRING | LIST<ANY>) :: STRING | LIST<ANY>",
        "Returns a list or string in reverse order.",
    ),
    (
        "String",
        "right(original :: STRING, length :: INTEGER) :: STRING",
        "Returns the last characters of a string, up to the length.",
    ),
    (
        "Numeric",
        "round(input :: FLOAT) :: FLOAT",
        "Returns a number rounded to the nearest whole number, with halves rounded toward positive infinity.",
    ),
    (
        "Numeric",
        "round(value :: FLOAT, precision :: INTEGER) :: FLOAT",
        "Returns a number rounded to the given number of decimal places, with halves rounded away from zero.",
    ),
    (
        "Numeric",
        "round(value :: FLOAT, precision :: INTEGER, mode :: STRING) :: FLOAT",
        "Returns a number rounded to the given number of decimal places with the given rounding mode.",
    ),
    (
        "String",
        "rtrim(original :: STRING) :: STRING",
        "Returns a string without trailing whitespace.",
    ),
    (
        "String",
        "rtrim(original :: STRING, trimCharacterString :: STRING) :: STRING",
        "Returns a string without the given trailing characters.",
    ),
    (
        "Numeric",
        "sign(input :: INTEGER | FLOAT) :: INTEGER",
        "Returns -1, 0, or 1 for a negative number, zero, or a positive number.",
    ),
    (
        "Trigonometric",
        "sin(input :: FLOAT) :: FLOAT",
        "Returns the sine of an angle in radians.",
    ),
    (
        "Predicate",
        "single(variable :: VARIABLE IN list :: LIST<ANY> WHERE predicate :: ANY) :: BOOLEAN",
        "Returns true if the predicate holds for exactly one element of the list.",
    ),
    (
        "Trigonometric",
        "sinh(input :: FLOAT) :: FLOAT",
        "Returns the hyperbolic sine of a number.",
    ),
    (
        "Scalar",
        "size(input :: STRING | LIST<ANY> | VECTOR) :: INTEGER",
        "Returns the number of elements of a list, characters of a string, or coordinates of a vector.",
    ),
    (
        "String",
        "split(original :: STRING, splitDelimiter :: STRING) :: LIST<STRING>",
        "Returns the parts of a string between each occurrence of the delimiter.",
    ),
    (
        "Logarithmic",
        "sqrt(input :: FLOAT) :: FLOAT",
        "Returns the square root of a number.",
    ),
    (
        "Scalar",
        "startNode(input :: RELATIONSHIP) :: NODE",
        "Returns the start node of a relationship.",
    ),
    (
        "Aggregating",
        "stdDev_pop(input :: FLOAT) :: FLOAT",
        "Returns the standard deviation of a whole population of numbers.",
    ),
    (
        "Aggregating",
        "stdDev_samp(input :: FLOAT) :: FLOAT",
        "Returns the standard deviation of a sample of a set of numbers.",
    ),
    (
        "Aggregating",
        "stDev(input :: FLOAT) :: FLOAT",
        "Returns the standard deviation of a sample of a set of numbers.",
    ),
    (
        "Aggregating",
        "stdev_pop(input :: FLOAT) :: FLOAT",
        "Returns the standard deviation of a whole population of numbers.",
    ),
    (
        "Aggregating",
        "stdev_samp(input :: FLOAT) :: FLOAT",
        "Returns the standard deviation of a sample of a set of numbers.",
    ),
    (
        "Aggregating",
        "stDevP(input :: FLOAT) :: FLOAT",
        "Returns the standard deviation of a whole population of numbers.",
    ),
    (
        "String",
        "string.indexOf(input :: STRING, value :: STRING) :: INTEGER",
        "Returns the position of the first occurrence of a string in another, counted in characters, or -1 if it does not occur.",
    ),
    (
        "String",
        "string.join(input :: LIST<STRING>, delimiter :: STRING) :: STRING",
        "Returns the strings of a list joined with a delimiter between each two.",
    ),
    (
        "String",
        "string.regexReplace(original :: STRING, regex :: STRING, replacement :: STRING) :: STRING",
        "Returns a string with every match of a regular expression replaced.",
    ),
    (
        "String",
        "substring(original :: STRING, start :: INTEGER) :: STRING",
        "Returns the part of a string from a zero-based index to its end.",
    ),
    (
        "String",
        "substring(original :: STRING, start :: INTEGER, length :: INTEGER) :: STRING",
        "Returns the part of a string from a zero-based index, up to the length.",
    ),
    (
        "Aggregating",
        "sum(input :: INTEGER | FLOAT) :: INTEGER | FLOAT",
        "Returns the sum of a set of numbers, skipping nulls.",
    ),
    (
        "List",
        "tail(input :: LIST<ANY>) :: LIST<ANY>",
        "Returns a list without its first element.",
    ),
    (
        "Trigonometric",
        "tan(input :: FLOAT) :: FLOAT",
        "Returns the tangent of an angle in radians.",
    ),
    (
        "Trigonometric",
        "tanh(input :: FLOAT) :: FLOAT",
        "Returns the hyperbolic tangent of a number.",
    ),
    (
        "Temporal",
        "time(input = DEFAULT_TEMPORAL_ARGUMENT :: ANY, pattern = null :: STRING) :: ZONED TIME",
        "Creates a zoned time from a string, read by an optional pattern, a map, or another temporal value, or gives the current one.",
    ),
    (
        "Temporal",
        "time.realtime(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: ZONED TIME",
        "Returns the current zoned time by the real-time clock.",
    ),
    (
        "Temporal",
        "time.statement(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: ZONED TIME",
        "Returns the zoned time when the statement started.",
    ),
    (
        "Temporal",
        "time.transaction(timezone = DEFAULT_TEMPORAL_ARGUMENT :: ANY) :: ZONED TIME",
        "Returns the zoned time when the transaction started.",
    ),
    (
        "Temporal",
        "time.truncate(unit :: STRING, input :: ANY, fields = null :: MAP) :: ZONED TIME",
        "Truncates a temporal value to a zoned time at the given unit.",
    ),
    (
        "Scalar",
        "timestamp() :: INTEGER",
        "Returns the milliseconds since midnight, January 1, 1970 UTC, when the statement started.",
    ),
    (
        "Scalar",
        "toBoolean(input :: STRING | INTEGER | BOOLEAN) :: BOOLEAN",
        "Converts a string, integer, or boolean to a boolean, failing on other values.",
    ),
    (
        "List",
        "toBooleanList(input :: LIST<ANY>) :: LIST<BOOLEAN>",
        "Converts each value of a list to a boolean, or to null when it cannot.",
    ),
    (
        "Scalar",
        "toBooleanOrNull(input :: ANY) :: BOOLEAN",
        "Converts a value to a boolean, or gives null when it cannot.",
    ),
    (
        "Scalar",
        "toFloat(input :: STRING | INTEGER | FLOAT) :: FLOAT",
        "Converts a string, integer, or float to a float, failing on other values.",
    ),
    (
        "List",
        "toFloatList(input :: VECTOR | LIST<ANY>) :: LIST<FLOAT>",
        "Converts each value of a list or coordinate of a vector to a float, or to null when it cannot.",
    ),
    (
        "Scalar",
        "toFloatOrNull(input :: ANY) :: FLOAT",
        "Converts a value to a float, or gives null when it cannot.",
    ),
    (
        "Scalar",
        "toInteger(input :: STRING | INTEGER | FLOAT | BOOLEAN) :: INTEGER",
        "Converts a string, number, or boolean to an integer, failing on other values.",
    ),
    (
        "List",
        "toIntegerList(input :: VECTOR | LIST<ANY>) :: LIST<INTEGER>",
        "Converts each value of a list or coordinate of a vector to an integer, or to null when it cannot.",
    ),
    (
        "Scalar",
        "toIntegerOrNull(input :: ANY) :: INTEGER",
        "Converts a value to an integer, or gives null when it cannot.",
    ),
    (
        "String",
        "toLower(input :: STRING) :: STRING",
        "Returns a string in lowercase.",
    ),
    (
        "String",
        "toString(input :: ANY) :: STRING",
        "Converts a number, boolean, string, temporal value, or point to a string, failing on other values.",
    ),
    (
        "List",
        "toStringList(input :: LIST<ANY>) :: LIST<STRING>",
        "Converts each value of a list to a string, or to null when it cannot.",
    ),
    (
        "String",
        "toStringOrNull(input :: ANY) :: STRING",
        "Converts a value to a string, or gives null when it cannot.",
    ),
    (
        "String",
        "toUpper(input :: STRING) :: STRING",
        "Returns a string in uppercase.",
    ),
    (
        "String",
        "trim(original :: STRING) :: STRING",
        "Returns a string without leading and trailing whitespace.",
    ),
    (
        "String",
        "trim(original :: STRING, trimCharacterString :: STRING) :: STRING",
        "Returns a string without the given leading and trailing characters.",
    ),
    (
        "Scalar",
        "type(input :: RELATIONSHIP) :: STRING",
        "Returns the type of a relationship.",
    ),
    (
        "String",
        "upper(input :: STRING) :: STRING",
        "Returns a string in uppercase.",
    ),
    (
        "UUID",
        "uuid() :: UUID",
        "Returns a randomly generated UUID.",
    ),
    (
        "UUID",
        "uuid(mostSigBits :: INTEGER, leastSigBits :: INTEGER) :: UUID",
        "Converts two INTEGER values to a UUID.",
    ),
    (
        "UUID",
        "uuid(name :: STRING) :: UUID",
        "Converts a STRING value to a UUID.",
    ),
    (
        "UUID",
        "uuid.leastSignificantBits(uuid :: UUID) :: INTEGER",
        "Returns the least significant bits from the given UUID.",
    ),
    (
        "UUID",
        "uuid.mostSignificantBits(uuid :: UUID) :: INTEGER",
        "Returns the most significant bits from the given UUID.",
    ),
    (
        "Scalar",
        "valueType(input :: ANY) :: STRING",
        "Returns the name of the type of a value, such as \"INTEGER NOT NULL\".",
    ),
    (
        "Vector",
        "vector(vectorValue :: STRING | LIST<INTEGER | FLOAT>, dimension :: INTEGER, coordinateType :: [INTEGER64, INTEGER32, INTEGER16, INTEGER8, FLOAT64, FLOAT32]) :: VECTOR",
        "Constructs a VECTOR value.",
    ),
    (
        "Vector",
        "vector.similarity.cosine(a :: VECTOR | LIST<INTEGER | FLOAT>, b :: VECTOR | LIST<INTEGER | FLOAT>) :: FLOAT",
        "Returns the cosine similarity of two vectors, from 0 to 1.",
    ),
    (
        "Vector",
        "vector.similarity.euclidean(a :: VECTOR | LIST<INTEGER | FLOAT>, b :: VECTOR | LIST<INTEGER | FLOAT>) :: FLOAT",
        "Returns a similarity from 0 to 1 that falls as the Euclidean distance of two vectors grows.",
    ),
    (
        "Vector",
        "vector_dimension_count(vector :: VECTOR) :: INTEGER",
        "Returns the dimension of a VECTOR.",
    ),
    (
        "Vector",
        "vector_distance(vector1 :: VECTOR, vector2 :: VECTOR, vectorDistanceMetric :: [EUCLIDEAN, EUCLIDEAN_SQUARED, MANHATTAN, COSINE, DOT, HAMMING]) :: FLOAT",
        "Returns a FLOAT representing the distance between the two vector values based on the selected vectorDistanceMetric algorithm.",
    ),
    (
        "Vector",
        "vector_norm(vector :: VECTOR, vectorDistanceMetric :: [EUCLIDEAN, MANHATTAN]) :: FLOAT",
        "Returns a FLOAT representing the distance between the given vector and an origin vector, which is a vector with the same dimension with all coordinates set to zero, calculated using the specified vectorDistanceMetric.",
    ),
    (
        "Temporal",
        "zoned_datetime(input = DEFAULT_TEMPORAL_ARGUMENT :: ANY, pattern = null :: STRING) :: ZONED DATETIME",
        "Creates a zoned datetime from a string, read by an optional pattern, a map, or another temporal value, or gives the current one.",
    ),
    (
        "Temporal",
        "zoned_time(input = DEFAULT_TEMPORAL_ARGUMENT :: ANY, pattern = null :: STRING) :: ZONED TIME",
        "Creates a zoned time from a string, read by an optional pattern, a map, or another temporal value, or gives the current one.",
    ),
];

/// The functions Neo4j lists as deprecated, each with the function that replaces it.
pub(crate) const DEPRECATED: [(&str, &str); 3] = [
    ("id", "elementId"),
    ("stdev_pop", "stdDev_pop"),
    ("stdev_samp", "stdDev_samp"),
];
