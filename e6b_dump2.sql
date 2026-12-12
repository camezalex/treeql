-- TreeQL dump
-- Generated (unix): 1797075895

CREATE TABLE users (id INTEGER AUTOINCREMENT, name TEXT);
INSERT INTO users (id, name) VALUES (1, 'alice');
INSERT INTO users (id, name) VALUES (2, 'bob');
CREATE INDEX idx_users_id ON users (id);

