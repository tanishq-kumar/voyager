SELECT * FROM cypher('age_graph', $$ MATCH (a)-[r:KNOWS]->(b) WHERE r.since = $since RETURN r $$, %s) AS ("r" agtype)
