MATCH (a:Person {name: $p0})-[r:KNOWS*1..3]->(b:Person) RETURN b.name AS b_name
