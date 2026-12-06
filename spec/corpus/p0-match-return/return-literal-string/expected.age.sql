SELECT * FROM cypher('age_graph', $$ MATCH (n) RETURN $__v0 AS greeting $$, %s) AS ("greeting" agtype)
