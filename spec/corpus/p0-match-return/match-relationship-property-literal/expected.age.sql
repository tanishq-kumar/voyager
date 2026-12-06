SELECT * FROM cypher('age_graph', $$ MATCH (node)-[r:KNOWS {name: $__v0}]->(a) RETURN a $$, %s) AS ("a" agtype)
