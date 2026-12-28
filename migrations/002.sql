CREATE TABLE referrers (
	repository TEXT NOT NULL,
	digest TEXT NOT NULL,
	subject TEXT NOT NULL,
	artifact_type TEXT,
	annotations TEXT,
	PRIMARY KEY (repository, digest),
	FOREIGN KEY (repository, digest) REFERENCES manifests
);

CREATE INDEX referrers_by_subject ON referrers (repository, subject, digest);

PRAGMA user_version = 2;
