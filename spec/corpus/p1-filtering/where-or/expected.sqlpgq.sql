SELECT * FROM GRAPH_TABLE (graph_table MATCH ("n" IS "Person") WHERE ("n"."city" = $__v0) OR ("n"."age" > $__v1) COLUMNS ("n"."name"))
