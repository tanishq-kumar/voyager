SELECT * FROM ag_catalog.cypher('zz_oracle', $$ MATCH (n) DETACH DELETE n $$) AS (v agtype);
