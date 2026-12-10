SELECT * FROM cypher('age_graph', $$ MATCH (a)-[r:REL]-(b) WHERE r.name = $__v0 RETURN r.name $$, %s) AS ("name" agtype)
