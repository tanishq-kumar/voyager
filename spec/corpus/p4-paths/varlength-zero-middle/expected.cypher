MATCH (a:Person {name: $__v0})-[:CONTAINS*0..1]->(b:Person)-[:FRIEND*0..1]->(c:Person) RETURN a.name AS a_name, b.name AS b_name, c.name AS c_name
