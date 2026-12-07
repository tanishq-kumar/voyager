SELECT * FROM GRAPH_TABLE (graph_table MATCH ("n" IS "Person") WHERE (("n"."age" >= $__v0) OR ("n"."city" = $__v1)) AND NOT (("n"."age" >= $__v0) AND ("n"."city" = $__v1)) COLUMNS ("n"."name"))
