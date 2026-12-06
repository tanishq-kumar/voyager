SELECT * FROM cypher('age_graph', $$ MATCH (p:Person {name: $__v0}) RETURN p $$, %s) AS ("p" agtype)
