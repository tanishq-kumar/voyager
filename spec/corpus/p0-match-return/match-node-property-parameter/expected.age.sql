SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) WHERE n.name = $name RETURN n $$, %s) AS ("n" agtype)
