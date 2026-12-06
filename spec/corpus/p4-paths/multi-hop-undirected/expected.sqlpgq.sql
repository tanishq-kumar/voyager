SELECT * FROM GRAPH_TABLE (graph_table MATCH (a IS "Person" WHERE a.name = $__v0) -[r1 IS "KNOWS"]- (b IS "Person") -[r2 IS "KNOWS"]- (c IS "Person") COLUMNS (b.name AS "b_name", c.name AS "c_name"))
