CREATE TABLE seats (
    id INTEGER PRIMARY KEY,
    who TEXT
);
CREATE INDEX taken ON seats (who);
