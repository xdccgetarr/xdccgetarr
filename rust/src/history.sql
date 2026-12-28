CREATE TABLE download (
	id INTEGER PRIMARY KEY,
	nzo_id TEXT,
	name TEXT,
	manual INTEGER NOT NULL,
	client TEXT,
	category TEXT,
	bot TEXT,
	network TEXT,
	size INTEGER NOT NULL,
	started INTEGER,
	finished INTEGER NOT NULL,
	completed INTEGER NOT NULL,
	message TEXT,
	path TEXT
);
CREATE INDEX download_finished ON download (finished);
