CREATE TABLE network (
	server_guid TEXT PRIMARY KEY NOT NULL REFERENCES server (guid) ON DELETE CASCADE,
	definition TEXT,
	engine TEXT,
	season TEXT
);
