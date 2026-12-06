SELECT * FROM cypher('age_graph', $$ MATCH (n {name: $__v0}) RETURN n $$, %s) AS ("n" agtype)
