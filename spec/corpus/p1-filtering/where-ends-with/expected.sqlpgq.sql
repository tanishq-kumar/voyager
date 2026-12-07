SELECT * FROM GRAPH_TABLE (graph_table MATCH ("n" IS "Person") WHERE right("n"."name", length($__v0)) = $__v0 COLUMNS ("n"."name"))
