INSERT INTO file_stats VALUES ('pypi', 0, 0);

CREATE TABLE pypi_distributions (
	project TEXT NOT NULL,
	filename TEXT NOT NULL,
	version TEXT NOT NULL,
	requires_python TEXT,
	PRIMARY KEY (project, filename)
) WITHOUT ROWID;

PRAGMA user_version = 8;
