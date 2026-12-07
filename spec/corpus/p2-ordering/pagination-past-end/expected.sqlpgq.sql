SELECT * FROM GRAPH_TABLE (graph_table MATCH ("n" IS "Person") COLUMNS ("n"."name", "n"."age")) ORDER BY "name" ASC NULLS LAST LIMIT 2 OFFSET 10
