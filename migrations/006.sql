CREATE TABLE file_entries (
	registry TEXT NOT NULL,
	directory TEXT NOT NULL,
	name TEXT NOT NULL,
	digest TEXT REFERENCES blobs,
	PRIMARY KEY (registry, directory, name)
) WITHOUT ROWID;

-- Меняются только ключи каталога в SQLite. Файлы остаются по прежним путям.
INSERT INTO file_entries (registry, directory, name, digest)
SELECT 'generic', directory, name, digest FROM generic_entries;
CREATE INDEX files_by_digest ON file_entries (digest) WHERE digest IS NOT NULL;

CREATE TABLE file_stats (
	registry TEXT PRIMARY KEY NOT NULL,
	files INTEGER NOT NULL,
	bytes INTEGER NOT NULL
) WITHOUT ROWID;

INSERT INTO file_stats SELECT 'generic', generic_files, generic_bytes FROM storage_stats;
INSERT INTO file_stats VALUES ('maven', 0, 0);
DROP TABLE generic_entries;
ALTER TABLE storage_stats DROP COLUMN generic_files;
ALTER TABLE storage_stats DROP COLUMN generic_bytes;

CREATE TRIGGER count_file AFTER INSERT ON file_entries WHEN NEW.digest IS NOT NULL BEGIN
	UPDATE file_stats SET files = files + 1,
		bytes = bytes + (SELECT size FROM blobs WHERE digest = NEW.digest)
	WHERE registry = NEW.registry;
END;

CREATE TRIGGER replace_file AFTER UPDATE OF digest ON file_entries WHEN OLD.digest <> NEW.digest BEGIN
	UPDATE file_stats SET bytes = bytes
		- (SELECT size FROM blobs WHERE digest = OLD.digest)
		+ (SELECT size FROM blobs WHERE digest = NEW.digest)
	WHERE registry = NEW.registry;
END;

CREATE TRIGGER uncount_file AFTER DELETE ON file_entries WHEN OLD.digest IS NOT NULL BEGIN
	UPDATE file_stats SET files = files - 1,
		bytes = bytes - (SELECT size FROM blobs WHERE digest = OLD.digest)
	WHERE registry = OLD.registry;
END;

-- Контрольные суммы привязаны к содержимому, а не к изменяемому пути метаданных.
CREATE TABLE maven_checksums (
	digest TEXT PRIMARY KEY NOT NULL REFERENCES blobs ON DELETE CASCADE,
	md5 TEXT NOT NULL,
	sha1 TEXT NOT NULL,
	sha512 TEXT NOT NULL
) WITHOUT ROWID;

PRAGMA user_version = 6;
