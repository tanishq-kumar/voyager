SELECT * FROM cypher('age_graph', $$ MATCH (a)-[r {name: $__v0}]-(b) RETURN a, b $$, %s) AS ("a" agtype, "b" agtype)
