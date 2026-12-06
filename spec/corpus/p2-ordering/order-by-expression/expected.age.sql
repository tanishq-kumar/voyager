SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) RETURN n.name, n.age ORDER BY n.age + $__v0 ASC $$, %s) AS ("name" agtype, "age" agtype)
