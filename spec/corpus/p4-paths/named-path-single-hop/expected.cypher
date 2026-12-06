MATCH p = (a:Person {name: $__v0})-[r:KNOWS]->(b:Person) RETURN b.name AS b_name, length(p) AS len
