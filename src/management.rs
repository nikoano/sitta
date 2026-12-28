use crate::{
	config::{Gc, Registries},
	control::{CatalogPage, DeleteTarget, PAGE_SIZE},
	storage::{FileRegistry, Store},
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use nix::sys::statvfs::statvfs;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
	sync::Arc,
	time::{Duration, Instant},
};
use tokio::{
	sync::{Mutex, RwLock},
	task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

#[derive(Clone)]
pub struct Manager {
	store: Arc<Store>,
	started: Instant,
	gc: Arc<Gc>,
	registries: Registries,
	active: Arc<Mutex<()>>,
	writes: Arc<RwLock<()>>,
	shutdown: CancellationToken,
}

fn operations(db: &Connection, count: u32) -> Result<Vec<Value>> {
	let mut stmt = db.prepare(
		"SELECT id, started, finished, dry_run, status, report, error, scheduled
		 FROM operations ORDER BY id DESC LIMIT ?1",
	)?;
	let mut rows = stmt.query([count])?;
	let mut result = Vec::new();
	while let Some(row) = rows.next()? {
		let report: Option<Value> = row
			.get_ref(5)?
			.as_str_or_null()?
			.map(serde_json::from_str)
			.transpose()?;
		result.push(json!({
			"id": row.get::<_,i64>(0)?,
			"started": row.get::<_,i64>(1)?,
			"finished": row.get::<_,Option<i64>>(2)?,
			"dry_run":row.get::<_,bool>(3)?,
			"status":row.get::<_,String>(4)?,
			"report":report,
			"error":row.get::<_,Option<String>>(6)?,
			"scheduled":row.get::<_,bool>(7)?,
		}));
	}
	Ok(result)
}

fn page(mut rows: Vec<Value>, value: &str, name: &str) -> CatalogPage {
	let next = (rows.len() > PAGE_SIZE).then(|| {
		rows.truncate(PAGE_SIZE);
		let last = &rows[PAGE_SIZE - 1];
		json!([last[value], last[name]]).to_string()
	});
	CatalogPage { rows, next }
}

fn repository_page(
	db: &Connection,
	filter: &str,
	by_size: bool,
	cursor: Option<&str>,
) -> Result<CatalogPage> {
	let (size, name): (i64, String) = cursor
		.map(serde_json::from_str)
		.transpose()
		.context("Некорректная позиция в списке репозиториев")?
		.unwrap_or((i64::MAX, String::new()));
	let sql = if by_size {
		// В двух диапазонах индекс учитывает и имя среди репозиториев одного размера.
		"SELECT repository, blobs, blob_bytes, manifests, tags FROM repository_stats
		 WHERE blob_bytes=?4 AND repository>?1 AND (?2='' OR instr(repository,?2))
		 UNION ALL
		 SELECT repository, blobs, blob_bytes, manifests, tags FROM repository_stats
		 WHERE blob_bytes<?4 AND (?2='' OR instr(repository,?2))
		 ORDER BY blob_bytes DESC,repository LIMIT ?3"
	} else {
		"SELECT repository, blobs, blob_bytes, manifests, tags FROM repository_stats
		 WHERE repository>?1 AND (?2='' OR instr(repository,?2))
		 ORDER BY repository LIMIT ?3"
	};
	let mut stmt = db.prepare(sql)?;
	let limit = (PAGE_SIZE + 1) as i64;
	let mut rows = if by_size {
		stmt.query(params![name, filter, limit, size])?
	} else {
		stmt.query(params![name, filter, limit])?
	};
	let mut items = Vec::new();
	while let Some(r) = rows.next()? {
		items.push(json!({
			"name":r.get::<_,String>(0)?,"blobs":r.get::<_,i64>(1)?,
			"blob_bytes":r.get::<_,i64>(2)?,"manifests":r.get::<_,i64>(3)?,
			"tags":r.get::<_,i64>(4)?,
		}));
	}
	Ok(page(items, "blob_bytes", "name"))
}

fn tag_page(
	db: &Connection,
	repo: &str,
	filter: &str,
	by_digest: bool,
	cursor: Option<&str>,
) -> Result<CatalogPage> {
	let (digest, tag): (String, String) = cursor
		.map(serde_json::from_str)
		.transpose()
		.context("Некорректная позиция в списке тегов")?
		.unwrap_or_default();
	// COLLATE справа сохраняет поиск по всей границе составного индекса.
	let sql = if by_digest {
		"SELECT tag,digest FROM tags
		 WHERE repository=?1 AND (digest,tag,tag)>(?5,?2 COLLATE NOCASE,?2)
		  AND (?3='' OR instr(lower(tag),?3) OR instr(digest,?3))
		 ORDER BY digest,tag COLLATE NOCASE,tag LIMIT ?4"
	} else {
		"SELECT tag,digest FROM tags
		 WHERE repository=?1 AND (tag,tag)>(?2 COLLATE NOCASE,?2)
		  AND (?3='' OR instr(lower(tag),?3) OR instr(digest,?3))
		 ORDER BY tag COLLATE NOCASE,tag LIMIT ?4"
	};
	let mut stmt = db.prepare(sql)?;
	let limit = (PAGE_SIZE + 1) as i64;
	let mut rows = if by_digest {
		stmt.query(params![repo, tag, filter, limit, digest])?
	} else {
		stmt.query(params![repo, tag, filter, limit])?
	};
	let mut items = Vec::new();
	while let Some(r) = rows.next()? {
		items.push(json!({"tag":r.get::<_,String>(0)?, "digest":r.get::<_,String>(1)?}));
	}
	Ok(page(items, "digest", "tag"))
}

impl Manager {
	pub async fn new(
		store: Arc<Store>,
		registries: Registries,
		gc: Gc,
		writes: Arc<RwLock<()>>,
		shutdown: CancellationToken,
	) -> Result<Self> {
		store
			.write(|db| {
				db.execute(
					"UPDATE operations SET finished=unixepoch(), status='failed',
				error='Процесс завершился во время операции' WHERE status='running'",
					[],
				)?;
				Ok(())
			})
			.await?;
		Ok(Self {
			store,
			registries,
			started: Instant::now(),
			gc: Arc::new(gc),
			active: Arc::new(Mutex::new(())),
			writes,
			shutdown,
		})
	}

	pub async fn ready(&self) -> Result<Value> {
		ensure!(!self.shutdown.is_cancelled(), "Сервер завершает работу");
		let path = self.store.path().to_path_buf();
		self.store
			.query(move |db| {
				db.prepare("SELECT id FROM operations LIMIT 1")?
					.exists([])?;
				ensure!(
					path.join("sitta.db").is_file()
						&& path.join("uploads").is_dir()
						&& path.join("blobs/sha256").is_dir(),
					"Хранилище недоступно"
				);
				Ok(json!({"ready":true}))
			})
			.await
	}

	pub async fn last(&self) -> Result<Value> {
		self.store
			.query(|db| Ok(operations(db, 1)?.pop().unwrap_or(Value::Null)))
			.await
	}

	pub async fn history(&self, count: u32) -> Result<Value> {
		ensure!((1..=1000).contains(&count), "Нужен лимит от 1 до 1000");
		self.store
			.query(move |db| Ok(Value::Array(operations(db, count)?)))
			.await
	}

	pub async fn status(&self) -> Result<Value> {
		Ok(json!({
			"version": env!("CARGO_PKG_VERSION"),
			"registries": self.registries,
			"uptime_seconds": self.started.elapsed().as_secs(),
			"writes_enabled": self.writes.try_read().is_ok(),
			"scheduled_gc": self.gc.enabled,
			"grace_seconds": self.gc.grace.as_secs(),
			"gc": self.last().await?,
		}))
	}

	pub async fn storage(&self) -> Result<Value> {
		let registries = self.registries;
		let path = self.store.path().to_path_buf();
		self.store
			.query(move |db| {
				let fs = statvfs(&path)?;
				let total = fs.blocks() * fs.fragment_size();
				let available = fs.blocks_available() * fs.fragment_size();
				let used = total.saturating_sub(fs.blocks_free() * fs.fragment_size());
				ensure!(total > 0, "Не удалось определить объём тома");
				let percent = (used as f64 * 100.0 / total as f64).floor() as u64;
				let mut stmt = db.prepare(
					"SELECT blobs, blob_bytes, manifests, tags, repositories, registry, files, bytes
					 FROM storage_stats CROSS JOIN file_stats WHERE id=1",
				)?;
				let mut rows = stmt.query([])?;
				let row = rows.next()?.context("Нет статистики хранилища")?;
				let mut result = json!({
					"registries":registries,"total_bytes":total,"available_bytes":available,"used_bytes":used,
					"used_percent":percent,"blobs":row.get::<_,i64>(0)?,
					"blob_bytes":row.get::<_,i64>(1)?,"manifests":row.get::<_,i64>(2)?,
					"tags":row.get::<_,i64>(3)?,"repositories":row.get::<_,i64>(4)?,
				});
				let mut current = Some(row);
				while let Some(r) = current {
					let name = r.get::<_, String>(5)?;
					result[format!("{name}_files")] = json!(r.get::<_, i64>(6)?);
					result[format!("{name}_bytes")] = json!(r.get::<_, i64>(7)?);
					current = rows.next()?;
				}
				Ok(result)
			})
			.await
	}

	fn check_registry(&self, registry: FileRegistry) -> Result<()> {
		match registry {
			FileRegistry::Generic => ensure!(self.registries.generic, "Реестр Generic выключен"),
			FileRegistry::Npm => ensure!(self.registries.npm, "Реестр npm выключен"),
			FileRegistry::Pypi => ensure!(self.registries.pypi, "Реестр PyPI выключен"),
			FileRegistry::Maven => ensure!(self.registries.maven, "Реестр Maven выключен"),
		}
		Ok(())
	}

	pub async fn delete(
		&self,
		target: DeleteTarget,
		dry_run: bool,
		revision: Option<String>,
	) -> Result<Value> {
		ensure!(!self.shutdown.is_cancelled(), "Сервер завершает работу");
		match &target {
			DeleteTarget::Repository { .. } | DeleteTarget::Tag { .. } => {
				ensure!(self.registries.oci, "Реестр OCI выключен");
			}
			DeleteTarget::File { .. } | DeleteTarget::Directory { .. } => {
				self.check_registry(FileRegistry::Generic)?
			}
			DeleteTarget::Npm { .. } => self.check_registry(FileRegistry::Npm)?,
			DeleteTarget::Pypi { .. } => self.check_registry(FileRegistry::Pypi)?,
			DeleteTarget::Maven { .. } => self.check_registry(FileRegistry::Maven)?,
		}
		let guard = self
			.writes
			.clone()
			.try_read_owned()
			.context("Идёт очистка хранилища")?;
		let store = self.store.clone();
		// Разрыв соединения с клиентом не должен открыть GC доступ к незавершённой записи.
		tokio::spawn(async move {
			let _guard = guard;
			store.delete(target, dry_run, revision).await
		})
		.await?
	}

	pub async fn files(
		&self,
		registry: FileRegistry,
		directory: String,
		filter: String,
		cursor: Option<String>,
	) -> Result<Value> {
		self.check_registry(registry)?;
		ensure!(
			directory.len() <= 4096 && filter.len() <= 256,
			"Слишком длинный путь или строка поиска"
		);
		let filter = filter.to_ascii_lowercase();
		self.store
			.query(move |db| {
				let mut stmt = db.prepare(
					"SELECT name, digest, size FROM file_entries LEFT JOIN blobs USING (digest)
				 WHERE registry=?5 AND directory=?1 AND name>?2 AND (?3='' OR instr(lower(name),?3))
				 ORDER BY name LIMIT ?4",
				)?;
				let mut rows = stmt.query(params![
					directory,
					cursor.unwrap_or_default(),
					filter,
					(PAGE_SIZE + 1) as i64,
					registry.key()
				])?;
				let mut items = Vec::new();
				while let Some(row) = rows.next()? {
					let digest = row.get::<_, Option<String>>(1)?;
					items.push(json!({
						"name":row.get::<_,String>(0)?, "directory":digest.is_none(),
						"digest":digest, "size":row.get::<_,Option<i64>>(2)?,
					}));
				}
				let next = if items.len() > PAGE_SIZE {
					items.pop();
					Some(items[PAGE_SIZE - 1]["name"].as_str().unwrap().to_owned())
				} else {
					None
				};
				Ok(serde_json::to_value(CatalogPage { rows: items, next })?)
			})
			.await
	}

	pub async fn catalog(
		&self,
		repository: Option<String>,
		filter: String,
		by_value: bool,
		cursor: Option<String>,
	) -> Result<Value> {
		ensure!(self.registries.oci, "Реестр OCI выключен");
		if let Some(repo) = &repository {
			ensure!(
				crate::registry::repository(repo),
				"Некорректное имя репозитория"
			);
		}
		ensure!(filter.len() <= 256, "Слишком длинная строка поиска");
		let filter = filter.to_ascii_lowercase();
		self.store
			.query(move |db| {
				let page = match repository {
					Some(repo) => tag_page(db, &repo, &filter, by_value, cursor.as_deref())?,
					None => repository_page(db, &filter, by_value, cursor.as_deref())?,
				};
				Ok(serde_json::to_value(page)?)
			})
			.await
	}

	async fn launch(
		&self,
		dry_run: bool,
		scheduled: bool,
	) -> Result<(Value, JoinHandle<Result<Value>>)> {
		let guard = self
			.active
			.clone()
			.try_lock_owned()
			.context("Уже выполняется проверка или очистка")?;
		ensure!(!self.shutdown.is_cancelled(), "Сервер завершает работу");
		let op = self
			.store
			.write(move |db| {
				db.execute(
					"INSERT INTO operations (started, dry_run, status, scheduled)
				VALUES (unixepoch(), ?1, 'running', ?2)",
					params![dry_run, scheduled],
				)?;
				operations(db, 1)?
					.pop()
					.context("Не удалось прочитать операцию")
			})
			.await?;
		let id = op["id"].as_i64().context("Не задан ID операции")?;
		let this = self.clone();
		let job = tokio::spawn(async move {
			let _guard = guard;
			info!(id, dry_run, scheduled, "Начало обслуживания хранилища");
			let result = this.run_gc(id, dry_run).await;
			if let Err(err) = &result {
				error!(id,error=?err,"Операция завершилась с ошибкой");
			} else {
				info!(id, "Обслуживание хранилища завершено");
			}
			result
		});
		Ok((op, job))
	}

	pub async fn start_gc(&self, dry_run: bool, scheduled: bool) -> Result<Value> {
		Ok(self.launch(dry_run, scheduled).await?.0)
	}

	pub async fn wait_gc(&self, dry_run: bool) -> Result<Value> {
		let (_, job) = self.launch(dry_run, false).await?;
		job.await?
	}

	async fn run_gc(&self, id: i64, dry_run: bool) -> Result<Value> {
		let outcome = if dry_run {
			self.store.collect(self.gc.grace, true).await
		} else {
			// Таймаут ограничивает только ожидание активных записей. Сам обход прерывать нельзя.
			match tokio::time::timeout(Duration::from_secs(60), self.writes.write()).await {
				Ok(_exclusive) => self.store.collect(self.gc.grace, false).await,
				Err(_) => Err(anyhow::anyhow!(
					"Публикации не завершились за минуту, очистка не началась"
				)),
			}
		};
		let (status, report, message) = match outcome {
			Ok(r) => ("success", Some(serde_json::to_string(&r)?), None),
			Err(e) => ("failed", None, Some(format!("{e:#}"))),
		};
		let op = self
			.store
			.write(move |db| {
				db.execute(
					"UPDATE operations SET status=?1, finished=unixepoch(),report=?2,error=?3 WHERE id=?4",
					params![status, report, message, id],
				)?;
				operations(db, 1)?
					.pop()
					.context("Потеряна запись об операции")
			})
			.await?;
		if let Some(err) = op["error"].as_str() {
			bail!("Операция {id}: {err}");
		}
		Ok(op)
	}

	pub async fn drain(&self) {
		drop(self.active.lock().await);
		drop(self.writes.write().await);
	}

	async fn tick(&self, now: DateTime<Utc>) -> Result<()> {
		let minute = now.timestamp().div_euclid(60) * 60;
		let time = DateTime::from_timestamp(minute, 0)
			.context("Неверное время")?
			.with_timezone(&self.gc.timezone);
		if self.gc.schedule.is_time_matching(&time)? {
			let done = self
				.store
				.query(move |db| {
					Ok(db.query_row(
						"SELECT EXISTS(SELECT 1 FROM operations WHERE scheduled=1 AND started>=?1 AND started<?1+60)",
						[minute],
						|r| r.get::<_, bool>(0),
					)?)
				})
				.await?;
			if !done {
				self.start_gc(false, true).await?;
			}
		}
		Ok(())
	}

	pub async fn schedule(&self) {
		while self.gc.enabled && !self.shutdown.is_cancelled() {
			if let Err(err) = self.tick(Utc::now()).await {
				error!(error=?err,"Пропущен запуск GC по расписанию");
			}
			let delay = Duration::from_secs(60 - Utc::now().timestamp().rem_euclid(60) as u64);
			tokio::select! {
				_ = self.shutdown.cancelled()=>break,
				_ = tokio::time::sleep(delay)=>(),
			}
		}
	}
}
