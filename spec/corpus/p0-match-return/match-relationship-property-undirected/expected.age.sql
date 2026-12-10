SELECT * FROM cypher('age_graph', $$ MATCH (a)-[r]-(b) WHERE r.name = $__v0 RETURN a, b $$, %s) AS ("a" agtype, "b" agtype)
