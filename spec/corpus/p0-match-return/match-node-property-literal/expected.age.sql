SELECT * FROM cypher('age_graph', $$ MATCH (n) WHERE n.name = $__v0 RETURN n $$, %s) AS ("n" agtype)
