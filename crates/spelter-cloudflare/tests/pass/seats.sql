CREATE TABLE seats (
    id INTEGER PRIMARY KEY,
    who TEXT
);
CREATE INDEX taken ON seats (who);
INSERT INTO seats (id) VALUES (1), (2), (3);
