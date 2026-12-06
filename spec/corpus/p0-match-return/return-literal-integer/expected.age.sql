SELECT * FROM cypher('age_graph', $$ MATCH (n) RETURN $__v0 AS one $$, %s) AS ("one" agtype)
