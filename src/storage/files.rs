use super::{Store, blob_path, place_blob, register_blob};
use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use tempfile::TempPath;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileRegistry {
	Generic,
	Maven,
	Pypi,
	Npm,
}

impl FileRegistry {
	pub(crate) fn key(self) -> &'static str {
		match self {
			Self::Generic => "generic",
			Self::Maven => "maven",
			Self::Pypi => "pypi",
			Self::Npm => "npm",
		}
	}
}

pub(crate) struct MavenChecksums {
	pub md5: String,
	pub sha1: String,
	pub sha512: String,
}

pub(crate) struct FileUpload {
	pub temp: TempPath,
	pub digest: String,
	pub size: u64,
	pub maven: Option<MavenChecksums>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Publication {
	Created,
	Updated,
	Conflict,
}

pub(super) fn split(path: &str) -> (&str, &str) {
	path.rsplit_once('/').unwrap_or(("", path))
}

pub(crate) fn insert_file(
	tx: &Transaction<'_>,
	registry: FileRegistry,
	path: &str,
	upload: &FileUpload,
	overwrite: bool,
) -> Result<Publication> {
	let FileUpload {
		temp,
		digest,
		size,
		maven,
	} = upload;
	let registry = registry.key();
	let (dir, name) = split(path);
	let current: Option<Option<String>> = tx
		.query_row(
			"SELECT digest FROM file_entries WHERE registry=?1 AND directory=?2 AND name=?3",
			[registry, dir, name],
			|r| r.get(0),
		)
		.optional()?;
	let result = match current {
		Some(None) => return Ok(Publication::Conflict),
		Some(Some(old)) if old != *digest && !overwrite => return Ok(Publication::Conflict),
		Some(Some(_)) => Publication::Updated,
		None => {
			for (i, _) in path.match_indices('/') {
				let (parent, part) = split(&path[..i]);
				if tx.execute(
					"INSERT INTO file_entries (registry, directory, name) VALUES (?1, ?2, ?3)
					 ON CONFLICT DO NOTHING",
					[registry, parent, part],
				)? == 0
					&& tx.query_row(
						"SELECT digest IS NOT NULL FROM file_entries WHERE registry=?1 AND directory=?2 AND name=?3",
						[registry, parent, part],
						|r| r.get::<_, bool>(0),
					)? {
					return Ok(Publication::Conflict);
				}
			}
			Publication::Created
		}
	};
	register_blob(tx, digest, *size)?;
	if let Some(sums) = maven {
		tx.execute(
			"INSERT INTO maven_checksums (digest, md5, sha1, sha512) VALUES (?1,?2,?3,?4)
			 ON CONFLICT DO NOTHING",
			params![digest, sums.md5, sums.sha1, sums.sha512],
		)?;
	}
	tx.execute(
		"INSERT INTO file_entries (registry, directory, name, digest) VALUES (?1, ?2, ?3, ?4)
		 ON CONFLICT (registry, directory, name) DO UPDATE SET digest=excluded.digest",
		params![registry, dir, name, digest],
	)?;
	// До фиксации пути файл уже должен быть доступен по digest.
	let root = temp
		.parent()
		.and_then(|path| path.parent())
		.context("Неверный каталог загрузки")?;
	place_blob(temp, &blob_path(root, digest))?;
	Ok(result)
}

pub(super) fn prune(tx: &Transaction<'_>, registry: &str, mut dir: &str) -> Result<()> {
	while !dir.is_empty() {
		let (parent, part) = split(dir);
		if tx.execute(
			"DELETE FROM file_entries WHERE registry=?1 AND directory=?2 AND name=?3 AND digest IS NULL
			 AND NOT EXISTS (SELECT 1 FROM file_entries WHERE registry=?1 AND directory=?4)",
			[registry, parent, part, dir],
		)? == 0 {
			break;
		}
		dir = parent;
	}
	Ok(())
}

pub(super) fn remove_file(tx: &Transaction<'_>, registry: &str, path: &str) -> Result<bool> {
	let (dir, name) = split(path);
	if tx.execute(
		"DELETE FROM file_entries WHERE registry=?1 AND directory=?2 AND name=?3 AND digest IS NOT NULL",
		[registry, dir, name],
	)? == 0
	{
		return Ok(false);
	}
	prune(tx, registry, dir)?;
	Ok(true)
}

impl Store {
	pub(crate) async fn file_digest(
		&self,
		registry: FileRegistry,
		path: String,
	) -> Result<Option<String>> {
		self.query(move |db| {
			let (dir, name) = split(&path);
			Ok(db
				.query_row(
					"SELECT digest FROM file_entries WHERE registry=?1 AND directory=?2 AND name=?3 AND digest IS NOT NULL",
					[registry.key(), dir, name],
					|row| row.get(0),
				)
				.optional()?)
		})
		.await
	}

	pub(crate) async fn maven_checksums(
		&self,
		path: String,
	) -> Result<Option<(String, MavenChecksums)>> {
		self.query(move |db| {
			let (dir, name) = split(&path);
			Ok(db.query_row(
				"SELECT digest, md5, sha1, sha512 FROM file_entries JOIN maven_checksums USING (digest)
				 WHERE registry='maven' AND directory=?1 AND name=?2",
				[dir, name],
				|r| {
					let hashes = MavenChecksums {
						md5: r.get(1)?,
						sha1: r.get(2)?,
						sha512: r.get(3)?,
					};
					Ok((r.get(0)?, hashes))
				},
			).optional()?)
		})
		.await
	}

	pub(crate) async fn put_file(
		&self,
		registry: FileRegistry,
		path: String,
		upload: FileUpload,
		overwrite: bool,
	) -> Result<Publication> {
		self.write(move |db| {
			let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
			let result = insert_file(&tx, registry, &path, &upload, overwrite)?;
			if result != Publication::Conflict {
				tx.commit()?;
			}
			Ok(result)
		})
		.await
	}

	pub(crate) async fn delete_generic_file(&self, path: String) -> Result<bool> {
		self.write(move |db| {
			let tx = db.transaction()?;
			let removed = remove_file(&tx, "generic", &path)?;
			tx.commit()?;
			Ok(removed)
		})
		.await
	}
}
