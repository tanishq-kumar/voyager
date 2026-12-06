SELECT * FROM cypher('age_graph', $$ MATCH (n) RETURN $__v0 AS flag $$, %s) AS ("flag" agtype)
