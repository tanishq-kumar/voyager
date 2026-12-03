SELECT * FROM GRAPH_TABLE (graph_table MATCH (a IS "Person" WHERE a.name = $p0) -[r IS "KNOWS"]->{1,3} (b IS "Person") COLUMNS (b.name AS "b_name"))
