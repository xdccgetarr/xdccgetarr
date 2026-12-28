CREATE TABLE grab (
	network TEXT NOT NULL,
	bot TEXT NOT NULL,
	name TEXT NOT NULL,
	date INTEGER NOT NULL,
	PRIMARY KEY (network, bot, name)
);
