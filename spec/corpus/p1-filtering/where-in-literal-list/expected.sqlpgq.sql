SELECT * FROM GRAPH_TABLE (graph_table MATCH ("n" IS "Person") WHERE "n"."name" IN ($__v0, $__v1, $__v2) COLUMNS ("n"."name"))
