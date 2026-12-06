MATCH p = (a:Person {name: $__v0})-[r:KNOWS]->(b:Person) RETURN relationships(p) AS rs
