SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) WHERE (n.age >= $__v0) XOR (n.city = $__v1) RETURN n.name $$, %s) AS ("name" agtype)
