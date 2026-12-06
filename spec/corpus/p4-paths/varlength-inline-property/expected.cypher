MATCH (a:Person {name: $__v0})-[r:KNOWS*1..2 {weight: $__v1}]->(b:Person) RETURN b.name AS b_name
