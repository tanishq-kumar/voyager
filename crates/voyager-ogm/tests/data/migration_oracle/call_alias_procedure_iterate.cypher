MATCH (n) WITH n AS CALLé CALL apoc.periodic.iterate('MATCH (n) RETURN n','CREATE (m) RETURN m',{})
