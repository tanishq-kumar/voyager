MATCH (n:Person) WHERE $__v0 RETURN n.city AS city, COUNT(n.age) AS cnt
