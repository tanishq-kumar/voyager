SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) WHERE (n.nickname = $__v0) OR (n.age > $__v1) RETURN n.name $$, %s) AS ("name" agtype)
