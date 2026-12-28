CREATE INDEX tags_by_name ON tags (repository, tag COLLATE NOCASE, tag);
CREATE INDEX tags_by_digest ON tags (repository, digest, tag COLLATE NOCASE, tag);
CREATE INDEX repository_blobs_by_digest ON repository_blobs (digest);

CREATE TABLE repository_stats (
	repository TEXT PRIMARY KEY NOT NULL,
	blobs INTEGER NOT NULL DEFAULT 0,
	blob_bytes INTEGER NOT NULL DEFAULT 0,
	manifests INTEGER NOT NULL DEFAULT 0,
	tags INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

INSERT INTO repository_stats (repository, blobs, blob_bytes, manifests, tags)
SELECT repository, sum(blobs), sum(blob_bytes), sum(manifests), sum(tags)
FROM (
	SELECT repository, count(*) AS blobs, sum(size) AS blob_bytes, 0 AS manifests, 0 AS tags
	FROM repository_blobs JOIN blobs USING (digest) GROUP BY repository
	UNION ALL
	SELECT repository, 0, 0, count(*), 0 FROM manifests GROUP BY repository
	UNION ALL
	SELECT repository, 0, 0, 0, count(*) FROM tags GROUP BY repository
)
GROUP BY repository;

CREATE INDEX repositories_by_size ON repository_stats (blob_bytes DESC, repository);

CREATE TABLE storage_stats (
	id INTEGER PRIMARY KEY CHECK (id = 1),
	blobs INTEGER NOT NULL,
	blob_bytes INTEGER NOT NULL,
	manifests INTEGER NOT NULL,
	tags INTEGER NOT NULL,
	repositories INTEGER NOT NULL
);

-- Общий размер учитывает каждый слой один раз, даже если его используют несколько репозиториев.
INSERT INTO storage_stats (id, blobs, blob_bytes, manifests, tags, repositories)
SELECT 1, count(*), coalesce(sum(size), 0), (SELECT count(*) FROM manifests),
	(SELECT count(*) FROM tags), (SELECT count(*) FROM repository_stats)
FROM blobs;

CREATE TRIGGER count_repository AFTER INSERT ON repository_stats BEGIN
	UPDATE storage_stats SET repositories = repositories + 1;
END;

CREATE TRIGGER remove_empty_repository AFTER UPDATE OF blobs, manifests ON repository_stats
WHEN NEW.blobs = 0 AND NEW.manifests = 0 BEGIN
	DELETE FROM repository_stats WHERE repository = NEW.repository;
	UPDATE storage_stats SET repositories = repositories - 1;
END;

CREATE TRIGGER count_blob AFTER INSERT ON blobs BEGIN
	UPDATE storage_stats SET blobs = blobs + 1, blob_bytes = blob_bytes + NEW.size;
END;

CREATE TRIGGER uncount_blob AFTER DELETE ON blobs BEGIN
	UPDATE storage_stats SET blobs = blobs - 1, blob_bytes = blob_bytes - OLD.size;
END;

CREATE TRIGGER count_repository_blob AFTER INSERT ON repository_blobs BEGIN
	INSERT INTO repository_stats (repository, blobs, blob_bytes)
	VALUES (NEW.repository, 1, (SELECT size FROM blobs WHERE digest = NEW.digest))
	ON CONFLICT (repository) DO UPDATE SET blobs = blobs + 1, blob_bytes = blob_bytes + excluded.blob_bytes;
END;

CREATE TRIGGER uncount_repository_blob AFTER DELETE ON repository_blobs BEGIN
	UPDATE repository_stats SET blobs = blobs - 1,
		blob_bytes = blob_bytes - (SELECT size FROM blobs WHERE digest = OLD.digest)
	WHERE repository = OLD.repository;
END;

CREATE TRIGGER count_manifest AFTER INSERT ON manifests BEGIN
	INSERT INTO repository_stats (repository, manifests) VALUES (NEW.repository, 1)
	ON CONFLICT (repository) DO UPDATE SET manifests = manifests + 1;
	UPDATE storage_stats SET manifests = manifests + 1;
END;

CREATE TRIGGER uncount_manifest AFTER DELETE ON manifests BEGIN
	UPDATE repository_stats SET manifests = manifests - 1 WHERE repository = OLD.repository;
	UPDATE storage_stats SET manifests = manifests - 1;
END;

CREATE TRIGGER count_tag AFTER INSERT ON tags BEGIN
	UPDATE repository_stats SET tags = tags + 1 WHERE repository = NEW.repository;
	UPDATE storage_stats SET tags = tags + 1;
END;

CREATE TRIGGER uncount_tag AFTER DELETE ON tags BEGIN
	UPDATE repository_stats SET tags = tags - 1 WHERE repository = OLD.repository;
	UPDATE storage_stats SET tags = tags - 1;
END;

PRAGMA user_version = 4;
