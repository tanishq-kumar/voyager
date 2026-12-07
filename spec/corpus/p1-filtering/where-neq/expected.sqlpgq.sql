SELECT * FROM GRAPH_TABLE (graph_table MATCH ("n" IS "Person") WHERE "n"."age" <> $__v0 COLUMNS ("n"."name"))
