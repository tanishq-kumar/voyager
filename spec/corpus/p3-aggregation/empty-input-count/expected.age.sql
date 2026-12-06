SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) WHERE $__v0 RETURN COUNT(n.age) AS cnt $$, %s) AS ("cnt" agtype)
