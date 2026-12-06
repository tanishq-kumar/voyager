SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) WHERE n.age >= $__v0 RETURN n.name $$, %s) AS ("name" agtype)
