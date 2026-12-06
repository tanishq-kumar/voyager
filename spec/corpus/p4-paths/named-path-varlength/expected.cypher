MATCH p = (a:Person {name: $__v0})-[r:KNOWS*1..2]->(b:Person) RETURN b.name AS b_name, length(p) AS len
