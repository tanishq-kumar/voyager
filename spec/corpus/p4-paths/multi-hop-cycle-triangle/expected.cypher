MATCH (a:Person {name: $__v0})-[r1:KNOWS]->(b:Person)-[r2:KNOWS]->(c:Person)-[r3:KNOWS]->(a:Person) RETURN a.name AS a_name, b.name AS b_name, c.name AS c_name
