CREATE TABLE generic_entries (
	directory TEXT NOT NULL,
	name TEXT NOT NULL,
	digest TEXT REFERENCES blobs,
	PRIMARY KEY (directory, name)
) WITHOUT ROWID;

-- У каталогов digest отсутствует. Один объект может быть доступен по нескольким путям.
CREATE INDEX generic_by_digest ON generic_entries (digest) WHERE digest IS NOT NULL;

ALTER TABLE storage_stats ADD COLUMN generic_files INTEGER NOT NULL DEFAULT 0;
ALTER TABLE storage_stats ADD COLUMN generic_bytes INTEGER NOT NULL DEFAULT 0;

CREATE TRIGGER count_generic AFTER INSERT ON generic_entries WHEN NEW.digest IS NOT NULL BEGIN
	UPDATE storage_stats SET generic_files = generic_files + 1,
		generic_bytes = generic_bytes + (SELECT size FROM blobs WHERE digest = NEW.digest);
END;

CREATE TRIGGER replace_generic AFTER UPDATE OF digest ON generic_entries BEGIN
	UPDATE storage_stats SET generic_bytes = generic_bytes
		- (SELECT size FROM blobs WHERE digest = OLD.digest)
		+ (SELECT size FROM blobs WHERE digest = NEW.digest);
END;

CREATE TRIGGER uncount_generic AFTER DELETE ON generic_entries WHEN OLD.digest IS NOT NULL BEGIN
	UPDATE storage_stats SET generic_files = generic_files - 1,
		generic_bytes = generic_bytes - (SELECT size FROM blobs WHERE digest = OLD.digest);
END;

PRAGMA user_version = 5;
