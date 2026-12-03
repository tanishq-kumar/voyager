MATCH p = (a:Person {name: $p0})-[r:KNOWS]->(b:Person) RETURN relationships(p) AS rs
