MATCH p = (a:Person {name: $p0}) RETURN a.name AS a_name, length(p) AS len
