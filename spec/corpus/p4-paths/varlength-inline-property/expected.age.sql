SELECT * FROM cypher('age_graph', $$ MATCH (a:Person)-[r:KNOWS*1..2 {weight: $__v0}]->(b:Person) WHERE a.name = $__v1 RETURN b.name AS b_name $$, %s) AS ("b_name" agtype)
