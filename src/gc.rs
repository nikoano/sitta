use crate::{registry, storage::Store};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
	fs::{self, File, TryLockError},
	io::ErrorKind,
	path::Path,
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Report {
	pub manifests: u64,
	pub blobs: u64,
	pub uploads: u64,
	pub bytes: u64,
}

impl Store {
	pub(crate) async fn collect(&self, grace: Duration, dry_run: bool) -> Result<Report> {
		let root = self.path().to_owned();
		tokio::task::spawn_blocking(move || collect(&root, grace, dry_run)).await?
	}
}

fn collect(root: &Path, grace: Duration, dry_run: bool) -> Result<Report> {
	let mut db =
		Connection::open_with_flags(root.join("sitta.db"), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
	db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")?;
	let tx = db.transaction_with_behavior(if dry_run {
		TransactionBehavior::Deferred
	} else {
		TransactionBehavior::Immediate
	})?;
	let now = SystemTime::now();
	let cutoff = if grace.is_zero() {
		i64::MAX
	} else {
		now.duration_since(UNIX_EPOCH)?
			.saturating_sub(grace)
			.as_secs() as i64
	};
	let blobs = root.join("blobs/sha256");
	let uploads = root.join("uploads");
	for dir in [root.join("blobs"), blobs.clone(), uploads.clone()] {
		ensure!(
			fs::symlink_metadata(&dir)?.is_dir(),
			"Неверный каталог {}",
			dir.display()
		);
	}
	ensure!(
		!tx.prepare("PRAGMA foreign_key_check")?.exists([])?,
		"Нарушена целостность ссылок в БД"
	);
	check_blobs(&tx, &blobs)?;
	build_graph(&tx)?;
	mark(&tx, cutoff)?;
	let mut report = Report {
		manifests: u64::try_from(tx.query_row(
			"SELECT count(*) FROM manifests m WHERE NOT EXISTS
			 (SELECT 1 FROM live WHERE repository=m.repository AND digest=m.digest)",
			[],
			|row| row.get::<_, i64>(0),
		)?)?,
		..Default::default()
	};
	if !dry_run {
		tx.execute_batch(
			"DELETE FROM referrers AS r WHERE NOT EXISTS
			 (SELECT 1 FROM live WHERE repository=r.repository AND digest=r.digest);
			 DELETE FROM manifests AS m WHERE NOT EXISTS
			 (SELECT 1 FROM live WHERE repository=m.repository AND digest=m.digest);
			 DELETE FROM repository_blobs AS b WHERE NOT EXISTS
			 (SELECT 1 FROM keep_blobs WHERE repository=b.repository AND digest=b.digest);
			 DELETE FROM blobs AS b WHERE NOT EXISTS
			 (SELECT 1 FROM keep_blobs WHERE digest=b.digest)
			 AND NOT EXISTS (SELECT 1 FROM file_entries WHERE digest=b.digest);",
		)?;
	}
	// Сначала фиксируем метаданные. После сбоя следующий обход подберёт оставшиеся файлы.
	tx.commit()?;
	let mut kept = db.prepare(
		"SELECT 1 FROM keep_blobs WHERE digest=?1
		 UNION ALL SELECT 1 FROM file_entries WHERE digest=?1",
	)?;
	for dir in fs::read_dir(blobs)? {
		let dir = dir?;
		let prefix = dir.file_name();
		let Some(prefix) = prefix.to_str().filter(|s| is_hex(s, 2)) else {
			continue;
		};
		if !dir.file_type()?.is_dir() {
			continue;
		}
		for entry in fs::read_dir(dir.path())? {
			let entry = entry?;
			let name = entry.file_name();
			let Some(name) = name
				.to_str()
				.filter(|s| is_hex(s, 64) && s.starts_with(prefix))
			else {
				continue;
			};
			if !kept.exists([format!("sha256:{name}")])?
				&& let Some(size) = sweep(&entry.path(), now, grace, dry_run)?
			{
				report.blobs += 1;
				report.bytes += size;
			}
		}
	}
	for entry in fs::read_dir(uploads)? {
		let entry = entry?;
		let name = entry.file_name();
		let Some((repo, id)) = name.to_str().and_then(|s| s.split_once('-')) else {
			continue;
		};
		if is_hex(repo, 64)
			&& Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
			&& let Some(size) = sweep(&entry.path(), now, grace, dry_run)?
		{
			report.uploads += 1;
			report.bytes += size;
		}
	}
	Ok(report)
}

fn is_hex(value: &str, len: usize) -> bool {
	value.len() == len
		&& value
			.bytes()
			.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sweep(path: &Path, now: SystemTime, grace: Duration, dry_run: bool) -> Result<Option<u64>> {
	let meta = match fs::symlink_metadata(path) {
		Ok(meta) => meta,
		Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
		Err(err) => return Err(err.into()),
	};
	if !meta.is_file()
		|| !now
			.duration_since(meta.modified()?)
			.is_ok_and(|age| age >= grace)
	{
		return Ok(None);
	}
	let file = match File::open(path) {
		Ok(file) => file,
		Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
		Err(err) => return Err(err.into()),
	};
	match file.try_lock() {
		Ok(()) => {}
		Err(TryLockError::WouldBlock) => return Ok(None),
		Err(TryLockError::Error(err)) => return Err(err.into()),
	}
	if !dry_run {
		fs::remove_file(path)?;
	}
	Ok(Some(meta.len()))
}

fn check_blobs(db: &Connection, root: &Path) -> Result<()> {
	let mut query = db.prepare("SELECT digest, size FROM blobs")?;
	let mut rows = query.query([])?;
	while let Some(row) = rows.next()? {
		let digest = row.get_ref(0)?.as_str()?;
		let name = digest
			.strip_prefix("sha256:")
			.filter(|s| is_hex(s, 64))
			.context("Некорректный digest объекта в БД")?;
		let dir = root.join(&name[..2]);
		ensure!(
			fs::symlink_metadata(&dir)?.is_dir(),
			"Неверный каталог объекта {digest}"
		);
		let meta = fs::symlink_metadata(dir.join(name))
			.with_context(|| format!("Недоступен объект {digest}"))?;
		ensure!(
			meta.is_file() && meta.len() == u64::try_from(row.get::<_, i64>(1)?)?,
			"Нарушен размер или тип объекта {digest}"
		);
	}
	Ok(())
}

fn build_graph(db: &Connection) -> Result<()> {
	db.execute_batch(
		"CREATE TEMP TABLE edges (
			repository TEXT, source TEXT, target TEXT, PRIMARY KEY (repository, source, target)
		) WITHOUT ROWID;
		CREATE TEMP TABLE dependencies (
			repository TEXT, manifest TEXT, blob TEXT, PRIMARY KEY (repository, manifest, blob)
		) WITHOUT ROWID;",
	)?;
	let mut query = db.prepare(
		"SELECT repository, digest, media_type, body, subject
		 FROM manifests LEFT JOIN referrers USING (repository, digest)",
	)?;
	let mut edge = db.prepare("INSERT OR IGNORE INTO edges VALUES (?1, ?2, ?3)")?;
	let mut dependency = db.prepare("INSERT OR IGNORE INTO dependencies VALUES (?1, ?2, ?3)")?;
	let mut child =
		db.prepare("SELECT length(body) FROM manifests WHERE repository=?1 AND digest=?2")?;
	let mut blob = db.prepare(
		"SELECT size FROM repository_blobs JOIN blobs USING (digest)
		 WHERE repository=?1 AND digest=?2",
	)?;
	let mut rows = query.query([])?;
	while let Some(row) = rows.next()? {
		let repo = row.get_ref(0)?.as_str()?;
		let digest = row.get_ref(1)?.as_str()?;
		let media = row.get_ref(2)?.as_str()?;
		let body = row.get_ref(3)?.as_blob()?;
		ensure!(
			digest == format!("sha256:{}", hex::encode(Sha256::digest(body))),
			"Повреждён манифест {repo}@{digest}"
		);
		let (refs, referrer) = registry::references(media, body)
			.with_context(|| format!("Не удалось разобрать {repo}@{digest}"))?;
		let subject = row.get_ref(4)?.as_str_or_null()?;
		ensure!(
			subject == referrer.as_ref().map(|r| r.subject.as_str()),
			"Нарушен индекс связей {repo}@{digest}"
		);
		if let Some(subject) = subject {
			// В отличие от дочерней платформы сам subject может быть ещё не опубликован.
			edge.execute([repo, digest, subject])?;
			edge.execute([repo, subject, digest])?;
		}
		for reference in refs {
			let (size, insert) = if reference.manifest {
				(&mut child, &mut edge)
			} else {
				(&mut blob, &mut dependency)
			};
			let size: Option<i64> = size
				.query_row([repo, &reference.digest], |r| r.get(0))
				.optional()?;
			ensure!(
				size == Some(i64::try_from(reference.size)?),
				"Нарушена ссылка {repo}@{digest} на {}",
				reference.digest
			);
			insert.execute([repo, digest, &reference.digest])?;
		}
	}
	Ok(())
}

fn mark(db: &Connection, cutoff: i64) -> Result<()> {
	db.execute_batch(
		"CREATE TEMP TABLE live (repository TEXT, digest TEXT, PRIMARY KEY (repository, digest)) WITHOUT ROWID;
		 CREATE TEMP TABLE keep_blobs (repository TEXT, digest TEXT, PRIMARY KEY (repository, digest)) WITHOUT ROWID;
		 CREATE INDEX keep_digest ON keep_blobs (digest);",
	)?;
	// UNION гарантирует завершение при обходе двусторонних связей subject.
	db.execute(
		"WITH RECURSIVE reachable(repository, digest) AS (
			SELECT repository, digest FROM tags
			UNION SELECT repository, digest FROM manifests WHERE touched >= ?1
			UNION SELECT e.repository, e.target FROM reachable r
				JOIN edges e ON e.repository=r.repository AND e.source=r.digest
		)
		INSERT INTO live SELECT * FROM reachable",
		[cutoff],
	)?;
	db.execute(
		"INSERT INTO keep_blobs
		 SELECT repository, digest FROM repository_blobs WHERE touched >= ?1
		 UNION SELECT d.repository, d.blob FROM dependencies d JOIN live l
		 ON l.repository=d.repository AND l.digest=d.manifest",
		[cutoff],
	)?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::storage::Manifest;
	use serde_json::{Value, json};

	const IMAGE: &str = "application/vnd.oci.image.manifest.v1+json";
	const INDEX: &str = "application/vnd.oci.image.index.v1+json";
	const GRACE: Duration = Duration::from_secs(3600);

	fn digest(body: &[u8]) -> String {
		format!("sha256:{}", hex::encode(Sha256::digest(body)))
	}

	fn sha(desc: &Value) -> &str {
		desc["digest"].as_str().unwrap()
	}

	fn old_file(path: &Path, body: &[u8]) {
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(path, body).unwrap();
		File::open(path).unwrap().set_modified(UNIX_EPOCH).unwrap();
	}

	async fn blob(store: &Store, repo: &str, body: &[u8]) -> Value {
		let hash = digest(body);
		old_file(&store.blob_path(&hash), body);
		store
			.link_blob(repo, &hash, body.len() as u64)
			.await
			.unwrap();
		json!({"mediaType":"application/octet-stream", "digest":hash, "size":body.len()})
	}

	async fn publish(store: &Store, repo: &str, tag: Option<&str>, mut doc: Value) -> Value {
		let media = if doc.get("manifests").is_some() {
			INDEX
		} else {
			IMAGE
		};
		doc["schemaVersion"] = json!(2);
		let body = serde_json::to_vec(&doc).unwrap();
		let hash = digest(&body);
		let descriptor = json!({"mediaType":media, "digest":hash, "size":body.len()});
		let (refs, link) = registry::references(media, &body).unwrap();
		let manifest = Manifest {
			digest: hash,
			media_type: media.into(),
			body,
		};
		assert!(
			store
				.publish(repo, tag, manifest, refs, link)
				.await
				.unwrap()
		);
		descriptor
	}

	async fn age(store: &Store) {
		store
			.write(|db| {
				db.execute_batch(
					"UPDATE manifests SET touched=0; UPDATE repository_blobs SET touched=0;",
				)?;
				Ok(())
			})
			.await
			.unwrap();
	}

	#[tokio::test]
	async fn index_platforms_referrers_and_shared_layers() {
		let dir = tempfile::tempdir().unwrap();
		let store = Store::open(dir.path()).unwrap();
		let shared = blob(&store, "repo", b"shared").await;
		let mut platforms = Vec::new();
		for arch in [b"amd64", b"arm64"] {
			let config = blob(&store, "repo", arch).await;
			platforms.push(
				publish(
					&store,
					"repo",
					None,
					json!({"config":config, "layers":[shared]}),
				)
				.await,
			);
		}
		let index = publish(
			&store,
			"repo",
			Some("stable"),
			json!({"manifests":platforms}),
		)
		.await;
		let proof = blob(&store, "repo", b"proof").await;
		let signature = publish(
			&store,
			"repo",
			None,
			json!({"subject":index, "config":proof, "layers":[]}),
		)
		.await;
		let old = blob(&store, "other", b"old").await;
		blob(&store, "other", b"shared").await;
		let removed = publish(
			&store,
			"other",
			None,
			json!({"config":old, "layers":[shared]}),
		)
		.await;
		age(&store).await;
		for dry_run in [true, false] {
			let r = store.collect(GRACE, dry_run).await.unwrap();
			assert_eq!((r.manifests, r.blobs, r.bytes), (1, 1, 3));
			for desc in [&platforms[0], &platforms[1], &index, &signature] {
				assert!(store.manifest("repo", sha(desc)).await.unwrap().is_some());
			}
			assert!(store.linked("repo", sha(&shared)).await.unwrap());
			assert!(store.linked("repo", sha(&proof)).await.unwrap());
			assert!(store.blob_path(sha(&shared)).is_file());
			assert_eq!(store.linked("other", sha(&shared)).await.unwrap(), dry_run);
			assert_eq!(
				store
					.manifest("other", sha(&removed))
					.await
					.unwrap()
					.is_some(),
				dry_run
			);
			assert_eq!(store.blob_path(sha(&old)).exists(), dry_run);
			store
				.query(move |db| {
					let total: (i64, i64, i64, i64, i64) = db.query_row(
						"SELECT repositories, blobs, blob_bytes, manifests, tags FROM storage_stats",
						[],
						|r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
					)?;
					assert_eq!(
						total,
						if dry_run {
							(2, 5, 24, 5, 1)
						} else {
							(1, 4, 21, 4, 1)
						}
					);
					let sizes: Vec<(String, i64)> = db
						.prepare(
							"SELECT repository, blob_bytes FROM repository_stats ORDER BY repository",
						)?
						.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
						.collect::<rusqlite::Result<_>>()?;
					let mut expected = vec![("repo".to_owned(), 21)];
					if dry_run {
						expected.insert(0, ("other".to_owned(), 9));
					}
					assert_eq!(sizes, expected);
					Ok(())
				})
				.await
				.unwrap();
		}
		let r = store.collect(GRACE, false).await.unwrap();
		assert_eq!((r.manifests, r.blobs, r.bytes), (0, 0, 0));
	}

	#[tokio::test]
	async fn protect_subject_and_allow_pending_subject() {
		let dir = tempfile::tempdir().unwrap();
		let store = Store::open(dir.path()).unwrap();
		let subject = publish(&store, "repo", None, json!({"manifests":[]})).await;
		publish(
			&store,
			"repo",
			Some("proof"),
			json!({"subject":subject, "manifests":[]}),
		)
		.await;
		publish(
			&store,
			"other",
			Some("proof"),
			json!({"subject":subject, "manifests":[]}),
		)
		.await;
		let r = store.collect(Duration::ZERO, false).await.unwrap();
		assert_eq!(r.manifests, 0);
		assert!(
			store
				.manifest("repo", sha(&subject))
				.await
				.unwrap()
				.is_some()
		);
	}

	#[tokio::test]
	async fn grace_starts_on_retagging_remount_and_republication() {
		let dir = tempfile::tempdir().unwrap();
		let store = Store::open(dir.path()).unwrap();
		let config = blob(&store, "repo", b"config").await;
		let loose = blob(&store, "repo", b"loose").await;
		let doc = json!({"config":config, "layers":[]});
		publish(&store, "repo", Some("latest"), doc.clone()).await;
		publish(&store, "repo", None, json!({"manifests":[]})).await;
		age(&store).await;
		store.link_blob("repo", sha(&loose), 5).await.unwrap();
		publish(&store, "repo", None, json!({"manifests":[]})).await;
		publish(
			&store,
			"repo",
			Some("latest"),
			json!({"manifests":[], "annotations":{"build":"2"}}),
		)
		.await;
		let r = store.collect(GRACE, false).await.unwrap();
		assert_eq!((r.manifests, r.blobs), (0, 0));
		assert!(store.linked("repo", sha(&loose)).await.unwrap());
		let r = store.collect(Duration::ZERO, false).await.unwrap();
		assert_eq!((r.manifests, r.blobs, r.bytes), (2, 2, 11));
	}

	#[tokio::test]
	async fn orphan_files_and_locked_uploads() {
		let dir = tempfile::tempdir().unwrap();
		let store = Store::open(dir.path()).unwrap();
		let orphan = store.blob_path(&digest(b"orphan"));
		let partial = store.upload_path("repo", Uuid::new_v4());
		let active = store.upload_path("repo", Uuid::new_v4());
		let recent = store.upload_path("repo", Uuid::new_v4());
		let unrelated = dir.path().join("uploads/notes");
		let symlink = store.upload_path("repo", Uuid::new_v4());
		old_file(&orphan, b"orphan");
		old_file(&partial, b"abc");
		old_file(&active, b"active");
		old_file(&unrelated, b"notes");
		fs::write(&recent, b"recent").unwrap();
		std::os::unix::fs::symlink(&unrelated, &symlink).unwrap();
		let lock = File::open(&active).unwrap();
		lock.try_lock().unwrap();
		for dry_run in [true, false] {
			let r = store.collect(GRACE, dry_run).await.unwrap();
			assert_eq!((r.uploads, r.blobs, r.bytes), (1, 1, 9));
			assert_eq!(orphan.exists(), dry_run);
			assert_eq!(partial.exists(), dry_run);
			for path in [&active, &recent, &unrelated, &symlink] {
				assert!(path.exists());
			}
		}
		drop(lock);
		let r = store.collect(GRACE, false).await.unwrap();
		assert_eq!((r.uploads, r.blobs, r.bytes), (1, 0, 6));
	}

	#[tokio::test]
	async fn broken_graph_prevents_any_deletions() {
		let dir = tempfile::tempdir().unwrap();
		let store = Store::open(dir.path()).unwrap();
		let untouched = blob(&store, "other", b"untouched").await;
		let config = blob(&store, "repo", b"config").await;
		publish(
			&store,
			"repo",
			Some("stable"),
			json!({"config":config, "layers":[]}),
		)
		.await;
		store
			.write(|db| {
				db.execute("DELETE FROM repository_blobs WHERE repository='repo'", [])?;
				Ok(())
			})
			.await
			.unwrap();
		assert!(store.collect(Duration::ZERO, false).await.is_err());
		assert!(store.linked("other", sha(&untouched)).await.unwrap());
		assert!(store.blob_path(sha(&untouched)).exists());
	}

	#[tokio::test]
	async fn migration_gives_old_untagged_manifests_a_grace_period() {
		let dir = tempfile::tempdir().unwrap();
		let body = br#"{"schemaVersion":2,"manifests":[],"annotations":{"old":7}}"#;
		let hash = digest(body);
		{
			let db = Connection::open(dir.path().join("sitta.db")).unwrap();
			db.execute_batch(include_str!("../migrations/001.sql"))
				.unwrap();
			db.execute_batch(include_str!("../migrations/002.sql"))
				.unwrap();
			db.execute(
				"INSERT INTO manifests VALUES ('repo',?1,?2,?3)",
				rusqlite::params![hash, INDEX, &body[..]],
			)
			.unwrap();
		}
		let store = Store::open(dir.path()).unwrap();
		assert_eq!(store.collect(GRACE, false).await.unwrap().manifests, 0);
		assert_eq!(
			store.manifest("repo", &hash).await.unwrap().unwrap().body,
			body
		);
	}
}
