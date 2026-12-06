SELECT * FROM cypher('age_graph', $$ MATCH (a:Person)-[r:KNOWS*0..2]->(b:Person) WHERE a.name = $__v0 RETURN b.name AS b_name $$, %s) AS ("b_name" agtype)
