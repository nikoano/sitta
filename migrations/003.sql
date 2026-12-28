ALTER TABLE manifests ADD COLUMN touched INTEGER NOT NULL DEFAULT 0;
ALTER TABLE repository_blobs ADD COLUMN touched INTEGER NOT NULL DEFAULT 0;

UPDATE manifests SET touched = unixepoch();
UPDATE repository_blobs SET touched = unixepoch();

CREATE TABLE operations (
	id INTEGER PRIMARY KEY,
	started INTEGER NOT NULL,
	finished INTEGER,
	dry_run INTEGER NOT NULL,
	status TEXT NOT NULL,
	report TEXT,
	error TEXT,
	scheduled INTEGER NOT NULL
);

PRAGMA user_version = 3;
