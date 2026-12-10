SELECT * FROM cypher('age_graph', $$ MATCH (p:Person) WHERE p.name = $__v0 RETURN p $$, %s) AS ("p" agtype)
