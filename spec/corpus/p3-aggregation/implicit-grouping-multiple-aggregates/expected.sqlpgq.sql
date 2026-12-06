SELECT "city", COUNT("age") AS "cnt", CAST(AVG("age") AS DOUBLE PRECISION) AS "avg_age" FROM GRAPH_TABLE (graph_table MATCH (n IS "Person") COLUMNS (n.city AS "city", n.age AS "age")) GROUP BY "city"
