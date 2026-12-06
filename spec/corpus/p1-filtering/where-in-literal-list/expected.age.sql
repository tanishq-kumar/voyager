SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) WHERE n.name IN [$__v0, $__v1, $__v2] RETURN n.name $$, %s) AS ("name" agtype)
