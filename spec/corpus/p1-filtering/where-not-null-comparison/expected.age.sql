SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) WHERE NOT (n.nickname = $__v0) RETURN n.name $$, %s) AS ("name" agtype)
