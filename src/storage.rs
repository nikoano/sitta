use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{
	collections::BTreeMap,
	fs::{self, File},
	os::unix::fs::DirBuilderExt,
	path::{Path, PathBuf},
	sync::Arc,
};
use tokio::sync::{Mutex, Semaphore};

mod delete;
mod files;
pub(crate) mod npm;
pub(crate) use delete::MavenPlan;
pub(crate) use files::{FileRegistry, FileUpload, MavenChecksums, Publication, insert_file};

const READERS: usize = 4;

pub struct Store {
	path: PathBuf,
	writer: Arc<Mutex<Connection>>,
	readers: Arc<Mutex<Vec<Connection>>>,
	reader_slots: Arc<Semaphore>,
	_lock: File,
}

pub struct Manifest {
	pub digest: String,
	pub media_type: String,
	pub body: Vec<u8>,
}

pub struct Referrer {
	pub subject: String,
	pub artifact_type: Option<String>,
	pub annotations: Option<BTreeMap<String, String>>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferrerDescriptor {
	pub digest: String,
	media_type: String,
	size: i64,
	#[serde(skip_serializing_if = "Option::is_none")]
	artifact_type: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	annotations: Option<BTreeMap<String, String>>,
}

fn index_referrer(db: &Connection, repo: &str, digest: &str, data: Referrer) -> Result<()> {
	let annotations = data
		.annotations
		.as_ref()
		.map(serde_json::to_string)
		.transpose()?;
	db.execute(
		"INSERT INTO referrers (repository, digest, subject, artifact_type, annotations)
		 VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
		params![repo, digest, data.subject, data.artifact_type, annotations],
	)?;
	Ok(())
}

fn migrate_referrers(db: &mut Connection) -> Result<()> {
	let tx = db.transaction()?;
	tx.execute_batch(include_str!("../migrations/002.sql"))?;
	{
		let mut query = tx.prepare("SELECT repository, digest, media_type, body FROM manifests")?;
		let mut rows = query.query([])?;
		while let Some(row) = rows.next()? {
			let repo = row.get_ref(0)?.as_str()?;
			let digest = row.get_ref(1)?.as_str()?;
			let media = row.get_ref(2)?.as_str()?;
			let body = row.get_ref(3)?.as_blob()?;
			if let Some(data) = crate::registry::referrer(media, body)
				.with_context(|| format!("Не удалось проиндексировать {repo}@{digest}"))?
			{
				index_referrer(&tx, repo, digest, data)?;
			}
		}
	}
	tx.commit()?;
	Ok(())
}

pub struct Reference {
	pub digest: String,
	pub size: u64,
	pub manifest: bool,
}

fn register_blob(db: &Connection, digest: &str, size: u64) -> Result<()> {
	db.execute(
		"INSERT INTO blobs VALUES (?1, ?2) ON CONFLICT DO NOTHING",
		params![digest, i64::try_from(size)?],
	)?;
	Ok(())
}

pub(crate) fn place_blob(source: &Path, destination: &Path) -> std::io::Result<()> {
	let parent = destination.parent().unwrap();
	fs::create_dir_all(parent)?;
	// У опубликованного файла не должно остаться имени, доступного для PATCH.
	fs::rename(source, destination)?;
	File::open(parent)?.sync_all()?;
	File::open(parent.parent().unwrap())?.sync_all()
}

pub(crate) fn blob_path(root: &Path, digest: &str) -> PathBuf {
	let hex = &digest["sha256:".len()..];
	root.join("blobs/sha256").join(&hex[..2]).join(hex)
}

impl Store {
	pub fn open(path: &Path) -> Result<Self> {
		ensure!(
			!path.join("docker/registry").exists(),
			"Нужен отдельный каталог данных Sitta, обнаружен том Distribution"
		);
		fs::DirBuilder::new()
			.recursive(true)
			.mode(0o700)
			.create(path)
			.context("Не удалось создать каталог данных")?;
		let lock = File::open(path)?;
		lock.try_lock()
			.context("Не удалось заблокировать каталог данных. Проверьте, не запущена ли Sitta")?;
		fs::create_dir_all(path.join("blobs/sha256"))?;
		fs::create_dir_all(path.join("uploads"))?;
		let file = path.join("sitta.db");
		let mut db = Connection::open(&file)?;
		db.execute_batch(
			"PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;",
		)?;
		let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
		ensure!(version <= 8, "Версия схемы {version} не поддерживается");
		if version == 0 {
			let tx = db.transaction()?;
			tx.execute_batch(include_str!("../migrations/001.sql"))?;
			tx.commit()?;
		}
		if version < 2 {
			migrate_referrers(&mut db)?;
		}
		if version < 3 {
			let tx = db.transaction()?;
			tx.execute_batch(include_str!("../migrations/003.sql"))?;
			tx.commit()?;
		}
		if version < 4 {
			let tx = db.transaction()?;
			tx.execute_batch(include_str!("../migrations/004.sql"))?;
			tx.commit()?;
		}
		if version < 5 {
			let tx = db.transaction()?;
			tx.execute_batch(include_str!("../migrations/005.sql"))?;
			tx.commit()?;
		}
		if version < 6 {
			let tx = db.transaction()?;
			tx.execute_batch(include_str!("../migrations/006.sql"))?;
			tx.commit()?;
		}
		if version < 7 {
			let tx = db.transaction()?;
			tx.execute_batch(include_str!("../migrations/007.sql"))?;
			tx.commit()?;
		}
		if version < 8 {
			let tx = db.transaction()?;
			tx.execute_batch(include_str!("../migrations/008.sql"))?;
			tx.commit()?;
		}
		let mut readers = Vec::with_capacity(READERS);
		for _ in 0..READERS {
			readers.push(Connection::open_with_flags(
				&file,
				OpenFlags::SQLITE_OPEN_READ_ONLY,
			)?);
		}
		Ok(Self {
			path: path.into(),
			writer: Arc::new(Mutex::new(db)),
			readers: Arc::new(Mutex::new(readers)),
			reader_slots: Arc::new(Semaphore::new(READERS)),
			_lock: lock,
		})
	}

	pub(crate) fn path(&self) -> &Path {
		&self.path
	}

	pub(crate) async fn query<T: Send + 'static>(
		&self,
		f: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
	) -> Result<T> {
		let permit = self.reader_slots.clone().acquire_owned().await?;
		let readers = self.readers.clone();
		tokio::task::spawn_blocking(move || {
			// При отмене запроса слот остаётся занят до возврата соединения в пул.
			let _permit = permit;
			let db = readers
				.blocking_lock()
				.pop()
				.context("Нет свободного соединения SQLite")?;
			let db = scopeguard::guard(db, |db| readers.blocking_lock().push(db));
			f(&db)
		})
		.await?
	}

	pub(crate) async fn write<T: Send + 'static>(
		&self,
		f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
	) -> Result<T> {
		let mut db = self.writer.clone().lock_owned().await;
		tokio::task::spawn_blocking(move || f(&mut db)).await?
	}

	pub fn blob_path(&self, digest: &str) -> PathBuf {
		blob_path(&self.path, digest)
	}

	pub fn upload_path(&self, repo: &str, id: uuid::Uuid) -> PathBuf {
		use sha2::{Digest, Sha256};
		let prefix = hex::encode(Sha256::digest(repo));
		self.path.join("uploads").join(format!("{prefix}-{id}"))
	}

	pub async fn linked(&self, repo: &str, digest: &str) -> Result<bool> {
		let (repo, digest) = (repo.to_owned(), digest.to_owned());
		self.query(move |db| {
			Ok(db.query_row(
				"SELECT EXISTS(SELECT 1 FROM repository_blobs WHERE repository=?1 AND digest=?2)",
				[repo, digest],
				|r| r.get(0),
			)?)
		})
		.await
	}

	pub async fn link_blob(&self, repo: &str, digest: &str, size: u64) -> Result<()> {
		let (repo, digest) = (repo.to_owned(), digest.to_owned());
		self.write(move |db| {
			let tx = db.transaction()?;
			register_blob(&tx, &digest, size)?;
			tx.execute(
				"INSERT INTO repository_blobs (repository, digest, touched) VALUES (?1, ?2, unixepoch())
				 ON CONFLICT (repository, digest) DO UPDATE SET touched=excluded.touched",
				[repo, digest],
			)?;
			tx.commit()?;
			Ok(())
		})
		.await
	}

	pub async fn publish(
		&self,
		repo: &str,
		tag: Option<&str>,
		manifest: Manifest,
		refs: Vec<Reference>,
		referrer: Option<Referrer>,
	) -> Result<bool> {
		let (repo, tag) = (repo.to_owned(), tag.map(str::to_owned));
		self.write(move |db| {
			// При переходе от чтения к записи SQLite может сразу вернуть SQLITE_BUSY.
			let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
			{
				let mut blob = tx.prepare(
					"SELECT size FROM blobs JOIN repository_blobs USING (digest)
					WHERE repository=?1 AND digest=?2",
				)?;
				let mut child = tx.prepare(
					"SELECT length(body) FROM manifests WHERE repository=?1 AND digest=?2",
				)?;
				for reference in refs {
					let query = if reference.manifest {
						&mut child
					} else {
						&mut blob
					};
					let size: Option<i64> = query
						.query_row(params![repo, reference.digest], |r| r.get(0))
						.optional()?;
					if size != Some(i64::try_from(reference.size)?) {
						return Ok(false);
					}
				}
			}
			tx.execute(
				"INSERT INTO manifests (repository, digest, media_type, body, touched)
				 VALUES (?1, ?2, ?3, ?4, unixepoch())
				 ON CONFLICT (repository, digest) DO UPDATE SET touched=excluded.touched",
				params![repo, manifest.digest, manifest.media_type, manifest.body],
			)?;
			if let Some(data) = referrer {
				index_referrer(&tx, &repo, &manifest.digest, data)?;
			}
			if let Some(tag) = tag {
				// Отсчитываем срок хранения предыдущей сборки от переноса тега.
				tx.execute(
					"UPDATE manifests SET touched=unixepoch() WHERE repository=?1
					 AND digest=(SELECT digest FROM tags WHERE repository=?1 AND tag=?2)",
					params![repo, tag],
				)?;
				tx.execute(
					"INSERT INTO tags VALUES (?1, ?2, ?3)
					ON CONFLICT (repository, tag) DO UPDATE SET digest=excluded.digest",
					params![repo, tag, manifest.digest],
				)?;
			}
			tx.commit()?;
			Ok(true)
		})
		.await
	}

	pub async fn manifest(&self, repo: &str, reference: &str) -> Result<Option<Manifest>> {
		let (repo, reference) = (repo.to_owned(), reference.to_owned());
		self.query(move |db| {
			let sql = if reference.contains(':') {
				"SELECT digest, media_type, body FROM manifests WHERE repository=?1 AND digest=?2"
			} else {
				"SELECT digest, media_type, body FROM tags JOIN manifests USING (repository, digest)
					WHERE repository=?1 AND tag=?2"
			};
			Ok(db
				.query_row(sql, [repo, reference], |r| {
					Ok(Manifest {
						digest: r.get(0)?,
						media_type: r.get(1)?,
						body: r.get(2)?,
					})
				})
				.optional()?)
		})
		.await
	}

	pub async fn referrers(
		&self,
		repo: &str,
		subject: &str,
		filter: Option<String>,
		last: String,
		limit: u32,
	) -> Result<(Vec<ReferrerDescriptor>, bool)> {
		let (repo, subject) = (repo.to_owned(), subject.to_owned());
		self.query(move |db| {
			let mut query = db.prepare(
				"SELECT digest, media_type, length(body), artifact_type, annotations
				 FROM referrers JOIN manifests USING (repository, digest)
				 WHERE repository=?1 AND subject=?2 AND (?3 IS NULL OR artifact_type=?3) AND digest>?4
				 ORDER BY digest LIMIT ?5",
			)?;
			let mut rows = query.query(params![repo, subject, filter, last, limit + 1])?;
			let mut entries = Vec::new();
			let mut bytes = 0;
			while let Some(row) = rows.next()? {
				let annotations = row.get_ref(4)?.as_str_or_null()?;
				let artifact_type = row.get_ref(3)?.as_str_or_null()?;
				// Крупные аннотации ограничиваем и по суммарному размеру страницы.
				bytes += annotations.map_or(0, str::len) + artifact_type.map_or(0, str::len);
				if entries.len() == limit as usize
					|| (!entries.is_empty() && bytes > 4 * 1024 * 1024)
				{
					return Ok((entries, true));
				}
				entries.push(ReferrerDescriptor {
					digest: row.get(0)?,
					media_type: row.get(1)?,
					size: row.get(2)?,
					artifact_type: artifact_type.map(str::to_owned),
					annotations: annotations.map(serde_json::from_str).transpose()?,
				});
			}
			Ok((entries, false))
		})
		.await
	}

	pub async fn tags(&self, repo: &str, last: String, limit: u32) -> Result<Vec<String>> {
		let repo = repo.to_owned();
		self.query(move |db| {
			// COLLATE справа позволяет SQLite сразу перейти к курсору по составному индексу.
			let mut query = db.prepare(
				"SELECT tag FROM tags WHERE repository=?1 AND (tag, tag) > (?2 COLLATE NOCASE, ?2)
				ORDER BY tag COLLATE NOCASE, tag LIMIT ?3",
			)?;
			Ok(query
				.query_map(params![repo, last, limit], |r| r.get(0))?
				.collect::<rusqlite::Result<_>>()?)
		})
		.await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::{
		sync::oneshot,
		time::{Duration, timeout},
	};

	#[tokio::test]
	async fn readers_see_only_committed_changes_during_write() -> Result<()> {
		let dir = tempfile::tempdir()?;
		let store = Store::open(dir.path())?;
		store.link_blob("repo", "blob", 1).await?;
		let (started, ready) = oneshot::channel();
		let (commit, resume) = oneshot::channel();
		let writer = store.write(move |db| {
			let tx = db.transaction()?;
			tx.execute("DELETE FROM repository_blobs WHERE repository='repo'", [])?;
			started.send(()).unwrap();
			resume.blocking_recv()?;
			tx.commit()?;
			Ok(())
		});
		let reader = async {
			ready.await?;
			assert!(timeout(Duration::from_secs(3), store.linked("repo", "blob")).await??);
			commit.send(()).unwrap();
			Ok::<_, anyhow::Error>(())
		};
		tokio::try_join!(writer, reader)?;
		assert!(!store.linked("repo", "blob").await?);
		Ok(())
	}

	#[tokio::test]
	async fn publication_waits_for_write_lock_before_checking_blobs() -> Result<()> {
		let dir = tempfile::tempdir()?;
		let store = Store::open(dir.path())?;
		store.link_blob("repo", "blob", 1).await?;
		let other = Connection::open(dir.path().join("sitta.db"))?;
		other.execute_batch("BEGIN IMMEDIATE")?;
		store
			.write(move |db| {
				// Освобождаем запись, когда SQLite впервые запрашивает повторную попытку.
				db.busy_handler(Some(move |_| other.execute_batch("ROLLBACK").is_ok()))?;
				Ok(())
			})
			.await?;
		let manifest = Manifest {
			digest: "manifest".into(),
			media_type: "application/vnd.oci.image.manifest.v1+json".into(),
			body: vec![],
		};
		let blob = Reference {
			digest: "blob".into(),
			size: 1,
			manifest: false,
		};
		assert!(
			store
				.publish("repo", Some("tag"), manifest, vec![blob], None)
				.await?
		);
		Ok(())
	}

	#[tokio::test]
	async fn cancelled_readers_hold_slots_until_sql_finishes() -> Result<()> {
		let dir = tempfile::tempdir()?;
		let store = Arc::new(Store::open(dir.path())?);
		let mut releases = Vec::new();
		for _ in 0..READERS {
			let (started, ready) = oneshot::channel();
			let (release, resume) = oneshot::channel();
			let db = store.clone();
			let task = tokio::spawn(async move {
				db.query(move |conn| {
					started.send(conn.is_readonly(rusqlite::MAIN_DB)?).unwrap();
					resume.blocking_recv()?;
					Ok(())
				})
				.await
			});
			assert!(timeout(Duration::from_secs(3), ready).await??);
			task.abort();
			assert!(task.await.unwrap_err().is_cancelled());
			releases.push(release);
		}
		assert_eq!(store.reader_slots.available_permits(), 0);
		for release in releases {
			release.send(()).unwrap();
		}
		let _all = timeout(
			Duration::from_secs(3),
			store.reader_slots.acquire_many(READERS as u32),
		)
		.await??;
		assert_eq!(store.readers.lock().await.len(), READERS);
		Ok(())
	}

	#[tokio::test]
	async fn migration_counts_existing_repositories_once() -> Result<()> {
		let dir = tempfile::tempdir()?;
		{
			let db = Connection::open(dir.path().join("sitta.db"))?;
			db.execute_batch(include_str!("../migrations/001.sql"))?;
			db.execute_batch(include_str!("../migrations/002.sql"))?;
			db.execute_batch(include_str!("../migrations/003.sql"))?;
			db.execute_batch(
				"INSERT INTO blobs VALUES ('shared', 10);
				 INSERT INTO repository_blobs VALUES ('one', 'shared', 0), ('two', 'shared', 0);
				 INSERT INTO manifests VALUES ('one', 'm1', 'index', x'7b7d', 0), ('three', 'm2', 'index', x'7b7d', 0);
				 INSERT INTO tags VALUES ('one', 'tag', 'm1'), ('one', 'TAG', 'm1');",
			)?;
		}
		for _ in 0..2 {
			let store = Store::open(dir.path())?;
			store.link_blob("two", "shared", 10).await?;
			assert_eq!(store.tags("one", "TAG".into(), 1).await?, ["tag"]);
			store
				.query(|db| {
					let total: (i64, i64, i64, i64, i64) = db.query_row(
						"SELECT repositories, blobs, blob_bytes, manifests, tags FROM storage_stats",
						[],
						|r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
					)?;
					assert_eq!(total, (3, 1, 10, 2, 2));
					let mut stmt = db.prepare(
						"SELECT blobs, blob_bytes, manifests, tags FROM repository_stats ORDER BY repository",
					)?;
					let rows = stmt
						.query_map([], |r| {
							Ok([r.get::<_, i64>(0)?, r.get(1)?, r.get(2)?, r.get(3)?])
						})?
						.collect::<rusqlite::Result<Vec<_>>>()?;
					assert_eq!(rows, [[1, 10, 1, 2], [0, 0, 1, 0], [1, 10, 0, 0]]);
					Ok(())
				})
				.await?;
		}
		Ok(())
	}

	#[test]
	fn exclusive_storage() {
		let dir = tempfile::tempdir().unwrap();
		let db = Store::open(dir.path()).unwrap();
		assert!(Store::open(dir.path()).is_err());
		drop(db);
		Store::open(dir.path()).unwrap();
	}

	#[test]
	fn never_open_distribution() {
		let dir = tempfile::tempdir().unwrap();
		fs::create_dir_all(dir.path().join("docker/registry/v2")).unwrap();
		assert!(Store::open(dir.path()).is_err());
		assert!(!dir.path().join("sitta.db").exists());
	}
}
