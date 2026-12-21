-- Apache AGE demo fixtures for the GIF tapes. One statement per line.
SELECT ag_catalog.create_graph('demo')
SELECT * FROM cypher('demo', $$ CREATE (:Person {name: "Ada Lovelace", age: 36, bio: "Writes the first algorithm intended for a machine."}), (:Person {name: "Grace Hopper", age: 45, bio: "Leads the compiler group and keeps the toolchain small."}), (:Person {name: "Linus Torvalds", age: 34, bio: "Maintains the kernel and reviews every patch."}) $$) AS (v agtype)
SELECT * FROM cypher('demo', $$ MATCH (a:Person {name: "Ada Lovelace", age: 36}), (b:Person {name: "Grace Hopper", age: 45}) CREATE (a)-[:KNOWS {since: 2020}]->(b) $$) AS (v agtype)
