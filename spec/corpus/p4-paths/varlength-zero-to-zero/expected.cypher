MATCH (a:Person {name: $p0})-[r:KNOWS*0..0]->(b:Person) RETURN b.name AS b_name
