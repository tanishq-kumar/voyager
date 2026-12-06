MATCH (a:Person {name: $__v0})-[r:KNOWS]->(b:Person) RETURN b.name AS b_name
