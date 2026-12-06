SELECT * FROM GRAPH_TABLE (graph_table MATCH (a IS "Person" WHERE a.name = $__v0) -[r IS "KNOWS" WHERE r.weight = $__v1]->{1,2} (b IS "Person") COLUMNS (b.name AS "b_name"))
