-- Removes only the exact Apache AGE demo records created by the gallery fixtures.
SELECT * FROM cypher('demo', $$ MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE labels(a) = ['Person'] AND labels(b) = ['Person'] AND a.name = "Ada Lovelace" AND a.age = 36 AND b.name = "Grace Hopper" AND b.age = 45 AND r.since = 2020 DELETE r $$) AS (v agtype)
SELECT * FROM cypher('demo', $$ MATCH (n:Person) WHERE labels(n) = ['Person'] AND (n.name = "Ada Lovelace" AND n.age = 36 OR n.name = "Grace Hopper" AND n.age = 45 OR n.name = "Linus Torvalds" AND n.age = 34) DELETE n $$) AS (v agtype)
