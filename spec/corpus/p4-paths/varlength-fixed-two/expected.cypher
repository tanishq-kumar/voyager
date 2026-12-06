MATCH (a:Person {name: $__v0})-[r:KNOWS*2..2]->(b:Person) RETURN b.name AS b_name
