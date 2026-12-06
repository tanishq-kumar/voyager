SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) WHERE n.name CONTAINS $__v0 RETURN n.name $$, %s) AS ("name" agtype)
