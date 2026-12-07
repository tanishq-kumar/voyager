SELECT * FROM GRAPH_TABLE (graph_table MATCH ("p" IS "ZzC25501Person") COLUMNS (collect_list("p"."name") AS "names"))
