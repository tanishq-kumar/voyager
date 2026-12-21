// Memgraph demo fixtures for the GIF tapes. One statement per line.
CREATE (:Person {name: "Ada Lovelace", age: 36, active: true, score: 98.5, email: "ada@example.com", bio: "Writes the first algorithm intended for a machine and documents every step for others to reproduce."})
CREATE (:Person {name: "Grace Hopper", age: 45, active: true, score: 91.2, email: "grace@example.com", bio: "Leads the compiler group and keeps the toolchain small, fast and easy to inspect."})
CREATE (:Person {name: "Linus Torvalds", age: 34, active: false, score: 76.8, email: "linus@example.com", bio: "Maintains the kernel and reviews every patch before it reaches the release branch."})
CREATE (:Person {name: "Margaret Hamilton", age: 41, active: true, score: 88.0, email: "margaret@example.com", bio: "Builds the guidance computer software and tests every branch before flight."})
CREATE (:Company {name: "Compiler Works", industry: "software", founded: 1952})
MATCH (a:Person {email: "ada@example.com"}), (b:Person {email: "grace@example.com"}) CREATE (a)-[:KNOWS {since: 2020}]->(b)
MATCH (a:Person {email: "grace@example.com"}), (b:Person {email: "linus@example.com"}) CREATE (a)-[:KNOWS {since: 2021}]->(b)
MATCH (a:Person {email: "ada@example.com"}), (c:Company {name: "Compiler Works"}) CREATE (a)-[:WORKS_AT {since: 2019}]->(c)
