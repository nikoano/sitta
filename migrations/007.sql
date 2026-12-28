INSERT INTO file_stats VALUES ('npm', 0, 0);

CREATE TABLE npm_versions (
	name TEXT NOT NULL,
	version TEXT NOT NULL,
	manifest TEXT NOT NULL,
	published TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
	PRIMARY KEY (name, version)
) WITHOUT ROWID;

CREATE TABLE npm_tags (
	name TEXT NOT NULL,
	tag TEXT NOT NULL,
	version TEXT NOT NULL,
	PRIMARY KEY (name, tag),
	FOREIGN KEY (name, version) REFERENCES npm_versions
) WITHOUT ROWID;

PRAGMA user_version = 7;
