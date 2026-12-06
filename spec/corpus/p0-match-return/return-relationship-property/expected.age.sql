SELECT * FROM cypher('age_graph', $$ MATCH (a)-[r:REL {name: $__v0}]-(b) RETURN r.name $$, %s) AS ("name" agtype)
