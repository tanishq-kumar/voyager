MATCH (a:Person {name: $p0})-[r:KNOWS*1..2 {weight: $p1}]->(b:Person) RETURN b.name AS b_name
