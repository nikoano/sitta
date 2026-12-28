CREATE TABLE blobs (
	digest TEXT PRIMARY KEY NOT NULL,
	size INTEGER NOT NULL CHECK (size >= 0)
);

CREATE TABLE repository_blobs (
	repository TEXT NOT NULL,
	digest TEXT NOT NULL REFERENCES blobs,
	PRIMARY KEY (repository, digest)
);

CREATE TABLE manifests (
	repository TEXT NOT NULL,
	digest TEXT NOT NULL,
	media_type TEXT NOT NULL,
	body BLOB NOT NULL,
	PRIMARY KEY (repository, digest)
);

CREATE TABLE tags (
	repository TEXT NOT NULL,
	tag TEXT NOT NULL,
	digest TEXT NOT NULL,
	PRIMARY KEY (repository, tag),
	FOREIGN KEY (repository, digest) REFERENCES manifests
);

PRAGMA user_version = 1;
