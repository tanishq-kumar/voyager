MATCH (n:Person) WITH n.city AS city, COUNT(n.age) AS cnt WHERE cnt > $__v0 RETURN city, cnt
