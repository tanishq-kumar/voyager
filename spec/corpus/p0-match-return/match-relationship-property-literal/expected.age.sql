SELECT * FROM cypher('age_graph', $$ MATCH (node)-[r:KNOWS]->(a) WHERE r.name = $__v0 RETURN a $$, %s) AS ("a" agtype)
