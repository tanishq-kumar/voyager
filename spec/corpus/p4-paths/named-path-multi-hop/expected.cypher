MATCH p = (a:Person {name: $__v0})-[r1:KNOWS]->(b:Person)-[r2:KNOWS]->(c:Person) RETURN c.name AS c_name, length(p) AS len
