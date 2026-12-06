SELECT * FROM cypher('age_graph', $$ MATCH p = (a:Person) WHERE a.name = $__v0 RETURN nodes(p) AS ns $$, %s) AS ("ns" agtype)
