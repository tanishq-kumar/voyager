MATCH (n:Person) WHERE $__v0 RETURN MIN(n.age) AS min_age, MAX(n.age) AS max_age
