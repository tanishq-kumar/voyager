MATCH (a:Person {name: $__v0})-[r:KNOWS*1..3]->(b:Person) RETURN b.name AS b_name
