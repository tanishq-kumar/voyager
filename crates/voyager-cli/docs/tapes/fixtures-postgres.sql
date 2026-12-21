-- PostgreSQL SQL/PGQ demo fixtures for the GIF tapes. One statement per line.
CREATE TABLE person (id int primary key, name text, age int, bio text)
CREATE TABLE company (id int primary key, name text, industry text)
CREATE TABLE knows (id int primary key, source_id int, target_id int, since int)
INSERT INTO person VALUES (1, 'Ada Lovelace', 36, 'Writes the first algorithm intended for a machine.'), (2, 'Grace Hopper', 45, 'Leads the compiler group and keeps the toolchain small.'), (3, 'Linus Torvalds', 34, 'Maintains the kernel and reviews every patch.'), (4, 'Margaret Hamilton', 41, 'Builds the guidance computer software and tests every branch.')
INSERT INTO company VALUES (1, 'Compiler Works', 'software'), (2, 'Analytical Engine Labs', 'computing')
INSERT INTO knows VALUES (1, 1, 2, 2020), (2, 2, 3, 2021), (3, 3, 4, 2022)
CREATE PROPERTY GRAPH demo VERTEX TABLES (person KEY (id) LABEL "Person" PROPERTIES (id, name, age, bio), company KEY (id) LABEL "Company" PROPERTIES (id, name, industry)) EDGE TABLES (knows KEY (id) SOURCE KEY (source_id) REFERENCES person (id) DESTINATION KEY (target_id) REFERENCES person (id) LABEL "KNOWS" PROPERTIES (since))
