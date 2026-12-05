SELECT * FROM cypher('age_graph', $$ MATCH (n:ZzC25501Person) WHERE label(n) = 'ZzC25501Person' RETURN n.name AS name ORDER BY n.name ASC $$) AS ("name" agtype)
