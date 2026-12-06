SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) WHERE n.nickname = $__v0 RETURN n.name $$, %s) AS ("name" agtype)
