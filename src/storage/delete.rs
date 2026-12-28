use super::{
	FileRegistry, FileUpload, Publication, Store,
	files::{prune, remove_file, split},
	insert_file,
};
use crate::{control::DeleteTarget, registry};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, io::Write, sync::Arc};

pub(crate) struct MavenPlan {
	pub files: Vec<String>,
	pub metadata: Vec<(String, Vec<u8>)>,
	pub label: String,
}

struct Plan {
	files: u64,
	bytes: u64,
	tags: u64,
	hash: Sha256,
	digest: Option<String>,
}

impl Plan {
	fn record(&mut self, value: &str) {
		self.hash.update((value.len() as u64).to_le_bytes());
		self.hash.update(value.as_bytes());
	}

	fn file(&mut self, digest: &str, size: u64) {
		self.record(digest);
		self.files += 1;
		self.bytes += size;
	}

	fn exact(
		&mut self,
		db: &Connection,
		registry: &str,
		path: &str,
		remove: bool,
	) -> Result<String> {
		let (dir, name) = split(path);
		let (digest, size): (String, i64) = db
			.query_row(
				"SELECT digest,size FROM file_entries JOIN blobs USING(digest)
			 WHERE registry=?1 AND directory=?2 AND name=?3",
				[registry, dir, name],
				|r| Ok((r.get(0)?, r.get(1)?)),
			)
			.with_context(|| format!("Файл не найден: {path}"))?;
		self.record(path);
		if remove {
			self.file(&digest, size.try_into()?);
		} else {
			self.record(&digest);
		}
		Ok(digest)
	}

	fn tree(&mut self, db: &Connection, registry: &str, path: &str) -> Result<()> {
		let mut stmt = db.prepare(&format!(
			"SELECT directory,name,digest,size FROM file_entries JOIN blobs USING(digest)
			 WHERE {TREE} ORDER BY directory,name"
		))?;
		let mut rows = stmt.query([registry, path])?;
		while let Some(row) = rows.next()? {
			self.record(row.get_ref(0)?.as_str()?);
			self.record(row.get_ref(1)?.as_str()?);
			self.file(row.get_ref(2)?.as_str()?, row.get::<_, i64>(3)?.try_into()?);
		}
		ensure!(self.files > 0, "Папка, пакет или версия не найдены");
		Ok(())
	}

	fn package_metadata(
		&mut self,
		db: &Connection,
		registry: FileRegistry,
		name: &str,
		version: Option<&str>,
	) -> Result<()> {
		// При повторной публикации того же архива могут измениться метаданные.
		let mut stmt = db.prepare(if registry == FileRegistry::Npm {
			"SELECT version,manifest,published FROM npm_versions
			 WHERE name=?1 AND (?2 IS NULL OR version=?2) ORDER BY version"
		} else {
			"SELECT version,filename,coalesce(requires_python,'') FROM pypi_distributions
			 WHERE project=?1 AND (?2 IS NULL OR version=?2) ORDER BY filename"
		})?;
		let mut rows = stmt.query(params![name, version])?;
		let mut count = 0;
		while let Some(row) = rows.next()? {
			for index in 0..3 {
				self.record(row.get_ref(index)?.as_str()?);
			}
			count += 1;
		}
		ensure!(count == self.files, "Нарушена связь пакета с файлами");
		if registry != FileRegistry::Npm {
			return Ok(());
		}
		let mut stmt = db.prepare(
			"SELECT tag,version FROM npm_tags WHERE name=?1 AND (?2 IS NULL OR version=?2) ORDER BY tag",
		)?;
		let mut rows = stmt.query(params![name, version])?;
		while let Some(row) = rows.next()? {
			self.record(row.get_ref(0)?.as_str()?);
			self.record(row.get_ref(1)?.as_str()?);
			self.tags += 1;
		}
		Ok(())
	}

	fn tag(&mut self, db: &Connection, repo: &str, tag: &str) -> Result<()> {
		ensure!(
			registry::repository(repo) && registry::tag(tag),
			"Некорректный репозиторий или тег"
		);
		let digest: String = db
			.query_row(
				"SELECT digest FROM tags WHERE repository=?1 AND tag=?2",
				[repo, tag],
				|r| r.get(0),
			)
			.context("Тег не найден")?;
		self.record(&digest);
		self.digest = Some(digest.clone());
		self.tags = 1;
		// В многоархитектурном образе платформы могут ссылаться на общий слой.
		let mut pending = vec![digest];
		let mut manifests = HashSet::new();
		let mut blobs = HashSet::new();
		let mut stmt =
			db.prepare("SELECT media_type,body FROM manifests WHERE repository=?1 AND digest=?2")?;
		while let Some(digest) = pending.pop() {
			if !manifests.insert(digest.clone()) {
				continue;
			}
			let mut rows = stmt.query([repo, &digest])?;
			let row = rows.next()?.context("Не найден манифест образа")?;
			let (refs, _) =
				registry::references(row.get_ref(0)?.as_str()?, row.get_ref(1)?.as_blob()?)?;
			for item in refs {
				if item.manifest {
					pending.push(item.digest);
				} else if blobs.insert(item.digest.clone()) {
					self.file(&item.digest, item.size);
				}
			}
		}
		Ok(())
	}

	fn repository(&mut self, db: &Connection, repo: &str) -> Result<()> {
		ensure!(registry::repository(repo), "Некорректный репозиторий");
		let mut tags =
			db.prepare("SELECT tag,digest FROM tags WHERE repository=?1 ORDER BY tag")?;
		let mut rows = tags.query([repo])?;
		while let Some(row) = rows.next()? {
			self.record(row.get_ref(0)?.as_str()?);
			self.record(row.get_ref(1)?.as_str()?);
			self.tags += 1;
		}
		let mut images =
			db.prepare("SELECT digest FROM manifests WHERE repository=?1 ORDER BY digest")?;
		let mut rows = images.query([repo])?;
		let mut found = false;
		while let Some(row) = rows.next()? {
			self.record(row.get_ref(0)?.as_str()?);
			found = true;
		}
		let mut files = db.prepare(
			"SELECT digest,size FROM repository_blobs JOIN blobs USING(digest)
			WHERE repository=?1 ORDER BY digest",
		)?;
		let mut rows = files.query([repo])?;
		while let Some(row) = rows.next()? {
			self.file(row.get_ref(0)?.as_str()?, row.get::<_, i64>(1)?.try_into()?);
		}
		ensure!(found || self.files > 0, "Репозиторий не найден");
		Ok(())
	}
}

// Диапазон от "путь/" до "путь0" охватывает только вложенные каталоги. Имена могут содержать % и _.
const TREE: &str = "registry=?1 AND directory>=?2 AND directory<?2||'0'
	AND (directory=?2 OR directory>=?2||'/')";

fn package(name: &str, version: &Option<String>) -> Result<String> {
	if let Some(version) = version {
		ensure!(
			registry::valid_path(version) && !version.contains('/'),
			"Некорректная версия"
		);
		Ok(format!("{name}/{version}"))
	} else {
		Ok(name.to_owned())
	}
}

fn remove_tree(tx: &Transaction<'_>, registry: &str, path: &str) -> Result<()> {
	tx.execute(
		&format!("DELETE FROM file_entries WHERE {TREE}"),
		[registry, path],
	)?;
	prune(tx, registry, path)
}

fn replace_metadata(tx: &Transaction<'_>, store: &Store, path: &str, bytes: &[u8]) -> Result<()> {
	let upload = store.upload_path("maven:", uuid::Uuid::new_v4());
	let mut file = std::fs::File::create_new(&upload)?;
	let temp = tempfile::TempPath::try_from_path(upload)?;
	file.try_lock()?;
	file.write_all(bytes)?;
	file.sync_all()?;
	let mut sums = registry::maven::Checksums::default();
	sums.update(bytes);
	let upload = FileUpload {
		temp,
		digest: format!("sha256:{}", hex::encode(Sha256::digest(bytes))),
		size: bytes.len() as u64,
		maven: Some(sums.finalize()),
	};
	ensure!(
		insert_file(tx, FileRegistry::Maven, path, &upload, true)? == Publication::Updated,
		"Не удалось обновить метаданные Maven"
	);
	Ok(())
}

fn delete(
	tx: Transaction<'_>,
	store: &Store,
	target: DeleteTarget,
	dry_run: bool,
	revision: Option<&str>,
) -> Result<Value> {
	let mut plan = Plan {
		files: 0,
		bytes: 0,
		tags: 0,
		hash: Sha256::new_with_prefix(serde_json::to_vec(&target)?),
		digest: None,
	};
	// Снимок для проверки строится заново внутри той же транзакции, что и удаление.
	let confirmed = |plan: &Plan| -> Result<bool> {
		if let Some(expected) = revision {
			ensure!(
				expected == hex::encode(plan.hash.clone().finalize()),
				"Состав цели изменился. Удаление отменено, нужен повторный просмотр"
			);
		}
		Ok(!dry_run)
	};
	let label = match target {
		DeleteTarget::Tag { repository, tag } => {
			plan.tag(&tx, &repository, &tag)?;
			if confirmed(&plan)? {
				tx.execute(
					"UPDATE manifests SET touched=unixepoch() WHERE repository=?1
					 AND digest=(SELECT digest FROM tags WHERE repository=?1 AND tag=?2)",
					[&repository, &tag],
				)?;
				tx.execute(
					"DELETE FROM tags WHERE repository=?1 AND tag=?2",
					[&repository, &tag],
				)?;
			}
			format!("Тег OCI {repository}:{tag}")
		}
		DeleteTarget::Repository { repository } => {
			plan.repository(&tx, &repository)?;
			if confirmed(&plan)? {
				for table in ["tags", "referrers", "manifests", "repository_blobs"] {
					tx.execute(
						&format!("DELETE FROM {table} WHERE repository=?1"),
						[&repository],
					)?;
				}
			}
			format!("Весь репозиторий OCI {repository}")
		}
		DeleteTarget::File { path } => {
			ensure!(registry::valid_path(&path), "Неверный путь к файлу");
			plan.digest = Some(plan.exact(&tx, "generic", &path, true)?);
			if confirmed(&plan)? {
				remove_file(&tx, "generic", &path)?;
			}
			format!("Файл Generic {path}")
		}
		DeleteTarget::Directory { path } => {
			ensure!(registry::valid_path(&path), "Неверный путь к папке");
			plan.tree(&tx, "generic", &path)?;
			if confirmed(&plan)? {
				remove_tree(&tx, "generic", &path)?;
			}
			format!("Папка Generic {path} со всем содержимым")
		}
		DeleteTarget::Npm { name, version } => {
			ensure!(registry::npm_name(&name), "Некорректное имя пакета npm");
			let path = package(&name, &version)?;
			plan.tree(&tx, "npm", &path)?;
			plan.package_metadata(&tx, FileRegistry::Npm, &name, version.as_deref())?;
			if confirmed(&plan)? {
				tx.execute(
					"DELETE FROM npm_tags WHERE name=?1 AND (?2 IS NULL OR version=?2)",
					params![name, version],
				)?;
				tx.execute(
					"DELETE FROM npm_versions WHERE name=?1 AND (?2 IS NULL OR version=?2)",
					params![name, version],
				)?;
				remove_tree(&tx, "npm", &path)?;
			}
			match version {
				Some(v) => format!("Версия npm {name}@{v}"),
				None => format!("Все версии npm {name}"),
			}
		}
		DeleteTarget::Pypi { name, version } => {
			let name = registry::project_name(&name).context("Некорректное имя проекта PyPI")?;
			let path = package(&name, &version)?;
			plan.tree(&tx, "pypi", &path)?;
			plan.package_metadata(&tx, FileRegistry::Pypi, &name, version.as_deref())?;
			if confirmed(&plan)? {
				tx.execute(
					"DELETE FROM pypi_distributions WHERE project=?1 AND (?2 IS NULL OR version=?2)",
					params![name, version],
				)?;
				remove_tree(&tx, "pypi", &path)?;
			}
			match version {
				Some(v) => format!("Версия PyPI {name}=={v}"),
				None => format!("Все версии PyPI {name}"),
			}
		}
		DeleteTarget::Maven { path } => {
			let change = registry::maven::delete_plan(&tx, store.path(), &path)?;
			for file in &change.files {
				let digest = plan.exact(&tx, "maven", file, true)?;
				if *file == path {
					plan.digest = Some(digest);
				}
			}
			for (path, body) in &change.metadata {
				plan.exact(&tx, "maven", path, false)?;
				plan.hash.update(Sha256::digest(body));
			}
			if confirmed(&plan)? {
				for path in &change.files {
					remove_file(&tx, "maven", path)?;
				}
				for (path, data) in change.metadata {
					replace_metadata(&tx, store, &path, &data)?;
				}
			}
			change.label
		}
	};
	if !dry_run {
		tx.commit()?;
	}
	Ok(json!({
		"target":label, "files":plan.files, "bytes":plan.bytes, "tags":plan.tags,
		"dry_run":dry_run, "revision":hex::encode(plan.hash.finalize()), "digest":plan.digest,
	}))
}

impl Store {
	pub(crate) async fn delete(
		self: &Arc<Self>,
		target: DeleteTarget,
		dry_run: bool,
		revision: Option<String>,
	) -> Result<Value> {
		let store = self.clone();
		if dry_run {
			self.query(move |db| delete(db.unchecked_transaction()?, &store, target, true, None))
				.await
		} else {
			self.write(move |db| {
				let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
				delete(tx, &store, target, false, revision.as_deref())
			})
			.await
		}
	}
}
