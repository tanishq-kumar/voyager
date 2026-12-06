MATCH p = (a:Person {name: $__v0}) RETURN a.name AS a_name, length(p) AS len
