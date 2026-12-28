use super::snapshot_build;
use crate::storage::{MavenPlan, blob_path};
use anyhow::{Context, Result, ensure};
use roxmltree::{Document, Node, ParsingOptions};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::{
	collections::{BTreeMap, BTreeSet},
	fs::File,
	io::Read,
	ops::Range,
	path::Path,
};

fn payloads(db: &Connection, dir: &str) -> Result<Vec<String>> {
	let mut stmt = db.prepare_cached(
		"SELECT name FROM file_entries WHERE registry='maven' AND directory=?1
		 AND digest IS NOT NULL AND name NOT IN ('maven-metadata.xml','maven-metadata.xml.asc')
		 ORDER BY name",
	)?;
	let mut files = Vec::new();
	for name in stmt.query_map([dir], |r| r.get::<_, String>(0))? {
		let path = format!("{dir}/{}", name?);
		ensure!(
			super::overwrite(&path).is_ok(),
			"Неверный путь артефакта Maven {path}"
		);
		files.push(path);
	}
	Ok(files)
}

fn versions(db: &Connection, dir: &str) -> Result<BTreeSet<String>> {
	// groupId другого пакета может начинаться с пути этого модуля.
	let mut stmt = db.prepare_cached(
		"SELECT d.name FROM file_entries d WHERE d.registry='maven' AND d.directory=?1
		 AND d.digest IS NULL AND EXISTS (SELECT 1 FROM file_entries f
		   WHERE f.registry='maven' AND f.directory=?1||'/'||d.name AND f.digest IS NOT NULL
		   AND f.name NOT IN ('maven-metadata.xml','maven-metadata.xml.asc'))",
	)?;
	Ok(stmt
		.query_map([dir], |r| r.get(0))?
		.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn delete_plan(db: &Connection, root: &Path, path: &str) -> Result<MavenPlan> {
	ensure!(
		matches!(path.split('/').next(), Some("releases" | "snapshots"))
			&& path.split('/').count() >= 3
			&& crate::registry::valid_path(path),
		"Нужен путь артефакта, версии или файла сборки SNAPSHOT"
	);
	let build = snapshot_build(path);
	let dir = if build.is_some() {
		path.rsplit_once('/').unwrap().0
	} else {
		path
	};
	let mut plan = MavenPlan {
		files: payloads(db, dir)?,
		metadata: Vec::new(),
		label: format!("Версия Maven {dir}"),
	};
	let children = versions(db, dir)?;
	ensure!(
		plan.files.is_empty() || children.is_empty(),
		"Путь Maven одновременно обозначает модуль и версию"
	);
	if let Some(stamp) = build {
		ensure!(
			plan.files.iter().any(|f| f == path),
			"Файл сборки SNAPSHOT не найден"
		);
		plan.label = format!("Сборка Maven {dir} ({stamp})");
		let (removed, kept): (Vec<_>, Vec<_>) = plan
			.files
			.into_iter()
			.partition(|file| snapshot_build(file) == Some(stamp));
		plan.files = removed;
		if !kept.is_empty() {
			metadata(db, root, &mut plan, dir, Change::Build(stamp, &kept))?;
			return Ok(plan);
		}
	}
	if plan.files.is_empty() {
		ensure!(!children.is_empty(), "Артефакт или версия Maven не найдены");
		plan.label = format!("Артефакт Maven {dir}");
		for version in children {
			let version_dir = format!("{dir}/{version}");
			plan.files.extend(payloads(db, &version_dir)?);
			if dir.starts_with("snapshots/") {
				ensure!(
					versions(db, &version_dir)?.is_empty(),
					"Путь {version_dir} одновременно обозначает модуль и версию"
				);
				metadata(db, root, &mut plan, &version_dir, Change::Remove)?;
			}
		}
		metadata(db, root, &mut plan, dir, Change::Remove)?;
	} else {
		let (module, version) = dir.rsplit_once('/').unwrap();
		ensure!(
			payloads(db, module)?.is_empty(),
			"Путь {module} одновременно обозначает модуль и версию"
		);
		if dir.starts_with("snapshots/") {
			metadata(db, root, &mut plan, dir, Change::Remove)?;
		}
		let mut remaining = versions(db, module)?;
		ensure!(
			remaining.remove(version),
			"Версия Maven отсутствует в каталоге модуля"
		);
		let change = if remaining.is_empty() {
			Change::Remove
		} else {
			Change::Version(version, &remaining)
		};
		metadata(db, root, &mut plan, module, change)?;
	}
	Ok(plan)
}

enum Change<'a> {
	Remove,
	Version(&'a str, &'a BTreeSet<String>),
	Build(&'a str, &'a [String]),
}

fn metadata(
	db: &Connection,
	root: &Path,
	plan: &mut MavenPlan,
	dir: &str,
	change: Change<'_>,
) -> Result<()> {
	let lookup = |name| {
		db.query_row(
			"SELECT digest FROM file_entries WHERE registry='maven' AND directory=?1
			 AND name=?2 AND digest IS NOT NULL",
			[dir, name],
			|row| row.get::<_, String>(0),
		)
		.optional()
	};
	if let Some(digest) = lookup("maven-metadata.xml")? {
		let path = format!("{dir}/maven-metadata.xml");
		ensure!(crate::registry::digest(&digest), "Ошибка digest для {path}");
		const MAX_XML: u64 = 16 * 1024 * 1024;
		let mut xml = String::new();
		File::open(blob_path(root, &digest))?
			.take(MAX_XML + 1)
			.read_to_string(&mut xml)?;
		ensure!(
			xml.len() as u64 <= MAX_XML,
			"Размер {path} превышает 16 МиБ"
		);
		ensure!(
			hex::encode(Sha256::digest(xml.as_bytes())) == digest[7..],
			"Повреждён файл {path}"
		);
		let doc = Document::parse_with_options(
			&xml,
			ParsingOptions {
				nodes_limit: 500_000,
				..Default::default()
			},
		)
		.with_context(|| format!("Некорректный XML в {path}"))?;
		let parent = doc.root_element();
		ensure!(
			parent.has_tag_name("metadata"),
			"Нужен корневой элемент metadata в {path}"
		);
		if child(parent, "plugins").is_some() {
			// В этом каталоге могут храниться метаданные группы плагинов.
			return Ok(());
		}
		if matches!(change, Change::Remove) {
			plan.files.push(path);
		} else if let Some(bytes) = edit_xml(&xml, parent, dir, change)? {
			plan.metadata.push((path, bytes));
		} else {
			return Ok(());
		}
	}
	if lookup("maven-metadata.xml.asc")?.is_some() {
		plan.files.push(format!("{dir}/maven-metadata.xml.asc"));
	}
	Ok(())
}

fn child<'a, 'i>(node: Node<'a, 'i>, tag: &str) -> Option<Node<'a, 'i>> {
	node.children().find(|c| c.has_tag_name(tag))
}

fn field<'a>(node: Node<'a, '_>, tag: &str) -> Option<&'a str> {
	child(node, tag)?.text().map(str::trim)
}

#[derive(Default)]
struct Edits(Vec<(Range<usize>, String)>);

impl Edits {
	fn remove(&mut self, node: Node<'_, '_>) {
		self.0.push((node.range(), String::new()));
	}

	fn set(&mut self, node: Node<'_, '_>, tag: &str, value: &str) -> Result<()> {
		if let Some(element) = child(node, tag) {
			let text = element
				.first_child()
				.filter(|n| n.is_text() && n.next_sibling().is_none())
				.context("Ожидалось текстовое поле в метаданных Maven")?;
			// roxmltree объединяет текст и CDATA, оставляя диапазон только первой части.
			let start = text.range().start;
			let length = element
				.document()
				.input_text()
				.get(start..element.range().end)
				.and_then(|s| s.rfind("</"))
				.context("Не найден конец текстового поля Maven")?;
			self.0.push((
				start..start + length,
				value
					.replace('&', "&amp;")
					.replace('<', "&lt;")
					.replace('>', "&gt;"),
			));
		}
		Ok(())
	}
}

fn edit_xml(
	xml: &str,
	parent: Node<'_, '_>,
	dir: &str,
	change: Change<'_>,
) -> Result<Option<Vec<u8>>> {
	let Some(node) = child(parent, "versioning") else {
		return Ok(None);
	};
	let mut edits = Edits::default();
	match change {
		Change::Remove => return Ok(None),
		Change::Version(removed, remaining) => {
			let mut last = None;
			if let Some(versions) = child(node, "versions") {
				for item in versions.children().filter(|n| n.has_tag_name("version")) {
					let name = item.text().unwrap_or_default().trim();
					if name == removed {
						edits.remove(item);
					} else if remaining.contains(name) {
						last = Some(name);
					}
				}
			}
			for tag in ["latest", "release"] {
				if let Some(current) = child(node, tag)
					&& current.text().map(str::trim) == Some(removed)
				{
					if let Some(value) = last {
						edits.set(node, tag, value)?;
					} else {
						edits.remove(current);
					}
				}
			}
		}
		Change::Build(stamp, files) => update_build(node, dir, stamp, files, &mut edits)?,
	}
	if edits.0.is_empty() {
		return Ok(None);
	}
	// Сохраняем поля, комментарии и оформление, которые добавил клиент.
	edits.0.sort_unstable_by_key(|(range, _)| range.start);
	let mut out = String::with_capacity(xml.len());
	let mut offset = 0;
	for (range, value) in edits.0 {
		out.push_str(
			xml.get(offset..range.start)
				.context("Неверные границы элемента Maven")?,
		);
		out.push_str(&value);
		offset = range.end;
	}
	out.push_str(
		xml.get(offset..)
			.context("Неверные границы метаданных Maven")?,
	);
	Ok(Some(out.into_bytes()))
}

fn build_key(stamp: &str) -> (&str, usize, &str) {
	let (time, number) = stamp.split_once('-').unwrap();
	(time, number.len(), number)
}

fn update_build(
	node: Node<'_, '_>,
	dir: &str,
	removed: &str,
	files: &[String],
	edits: &mut Edits,
) -> Result<()> {
	let (module, version) = dir.rsplit_once('/').unwrap();
	let artifact = module.rsplit_once('/').unwrap().1;
	let base = version.strip_suffix("-SNAPSHOT").unwrap();
	let prefix = format!("{dir}/{artifact}-{base}-");
	let mut builds = BTreeMap::new();
	for file in files {
		if let Some(stamp) = snapshot_build(file) {
			let suffix = file
				.strip_prefix(&prefix)
				.and_then(|f| f.strip_prefix(stamp))
				.context("Некорректное имя сборки SNAPSHOT")?;
			let current = builds.entry(suffix).or_insert(stamp);
			if build_key(stamp) > build_key(current) {
				*current = stamp;
			}
		}
	}
	if let Some(snapshot) = child(node, "snapshot")
		&& let Some((timestamp, number)) = removed.split_once('-')
		&& field(snapshot, "timestamp") == Some(timestamp)
		&& field(snapshot, "buildNumber") == Some(number)
	{
		if let Some(stamp) = builds.values().max_by_key(|s| build_key(s)) {
			let (timestamp, number) = stamp.split_once('-').unwrap();
			edits.set(snapshot, "timestamp", timestamp)?;
			edits.set(snapshot, "buildNumber", number)?;
			edits.set(node, "lastUpdated", &timestamp.replace('.', ""))?;
		} else {
			edits.remove(snapshot);
		}
	}
	if let Some(versions) = child(node, "snapshotVersions") {
		let value = format!("{base}-{removed}");
		for item in versions
			.children()
			.filter(|n| n.has_tag_name("snapshotVersion"))
		{
			if field(item, "value") != Some(&value) {
				continue;
			}
			let extension =
				field(item, "extension").context("Отсутствует расширение файла SNAPSHOT")?;
			let suffix = match field(item, "classifier") {
				None | Some("") => format!(".{extension}"),
				Some(classifier) => format!("-{classifier}.{extension}"),
			};
			if let Some(stamp) = builds.get(suffix.as_str()) {
				edits.set(item, "value", &format!("{base}-{stamp}"))?;
				edits.set(item, "updated", &build_key(stamp).0.replace('.', ""))?;
			} else {
				edits.remove(item);
			}
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::storage::{FileRegistry, FileUpload, Store};
	use tempfile::NamedTempFile;

	#[test]
	fn replace_all_text_including_cdata() -> Result<()> {
		let xml = "<metadata><versioning><latest>2<![CDATA[.0]]></latest><versions><version>1.0</version></versions></versioning></metadata>";
		let doc = Document::parse(xml)?;
		let remaining = BTreeSet::from(["1.0".to_owned()]);
		let edited = edit_xml(
			xml,
			doc.root_element(),
			"releases/g/demo",
			Change::Version("2.0", &remaining),
		)?;
		assert_eq!(
			edited.unwrap(),
			xml.replace("2<![CDATA[.0]]>", "1.0").as_bytes()
		);
		Ok(())
	}

	async fn put(store: &Store, path: &str, body: &str) -> Result<()> {
		let temp = NamedTempFile::new_in(store.path().join("uploads"))?.into_temp_path();
		std::fs::write(&temp, body)?;
		let mut sums = super::super::Checksums::default();
		sums.update(body.as_bytes());
		let upload = FileUpload {
			temp,
			size: body.len() as u64,
			digest: format!("sha256:{}", hex::encode(Sha256::digest(body.as_bytes()))),
			maven: Some(sums.finalize()),
		};
		store
			.put_file(FileRegistry::Maven, path.into(), upload, true)
			.await?;
		Ok(())
	}

	#[tokio::test]
	async fn module_does_not_consume_a_nested_group() -> Result<()> {
		let dir = tempfile::tempdir()?;
		let store = Store::open(dir.path())?;
		let db = Connection::open(dir.path().join("sitta.db"))?;
		let plan = |path| delete_plan(&db, dir.path(), path);
		let xml = r#"<metadata xmlns="urn:maven"><versioning><latest>2</latest><release>2</release>
			<versions><version>1</version><version>2</version></versions></versioning></metadata>"#;
		let metadata = "releases/g/lib/maven-metadata.xml";
		let signature = "releases/g/lib/maven-metadata.xml.asc";
		let first = "releases/g/lib/1/lib-1.jar";
		let second = "releases/g/lib/2/lib-2.jar";
		put(&store, "releases/g/lib/other/1/other-1.jar", "nested").await?;
		put(
			&store,
			"releases/g/lib/other/maven-metadata.xml",
			"<metadata/>",
		)
		.await?;
		assert!(plan("releases/g/lib").is_err());
		put(&store, first, "first").await?;
		put(&store, second, "second").await?;
		put(&store, metadata, xml).await?;
		put(&store, signature, "signature").await?;
		let version = plan("releases/g/lib/2")?;
		assert_eq!(version.files, [second, signature]);
		assert_eq!(version.metadata[0].0, metadata);
		assert_eq!(
			version.metadata[0].1,
			xml.replace("<version>2</version>", "")
				.replace(">2<", ">1<")
				.as_bytes()
		);
		assert_eq!(
			plan("releases/g/lib")?.files,
			[first, second, metadata, signature]
		);
		for path in ["releases/g", first, "releases/g/lib/../lib", metadata] {
			assert!(plan(path).is_err());
		}
		put(&store, metadata, "<metadata>").await?;
		assert!(plan("releases/g/lib/2").is_err());
		put(&store, metadata, "<metadata><plugins/></metadata>").await?;
		assert_eq!(plan("releases/g/lib")?.files, [first, second]);
		Ok(())
	}

	#[tokio::test]
	async fn snapshot_moves_only_to_available_builds() -> Result<()> {
		let dir = tempfile::tempdir()?;
		let store = Store::open(dir.path())?;
		let db = Connection::open(dir.path().join("sitta.db"))?;
		let base = "snapshots/g/lib/1-SNAPSHOT";
		let metadata = format!("{base}/maven-metadata.xml");
		let path = |tail| format!("{base}/lib-1-20261229.123456-{tail}");
		for tail in [
			"9.jar",
			"10.jar",
			"9-sources.jar",
			"11.jar",
			"11-sources.jar",
			"11.pom.asc",
		] {
			put(&store, &path(tail), tail).await?;
		}
		let xml = "<metadata><versioning><snapshot><timestamp>20261229.123456</timestamp><buildNumber>11</buildNumber></snapshot>
			<snapshotVersions>
			<snapshotVersion><extension>jar</extension><value>1-20261229.123456-11</value><updated>20261229123456</updated></snapshotVersion>
			<snapshotVersion><classifier>sources</classifier><extension>jar</extension><value>1-20261229.123456-11</value></snapshotVersion>
			<snapshotVersion><extension>pom</extension><value>1-20261229.123456-11</value></snapshotVersion>
			</snapshotVersions></versioning></metadata>";
		put(&store, &metadata, xml).await?;
		put(&store, &format!("{metadata}.asc"), "signature").await?;
		let plan = delete_plan(&db, dir.path(), &path("11-sources.jar"))?;
		assert_eq!(
			plan.files,
			[
				path("11-sources.jar"),
				path("11.jar"),
				path("11.pom.asc"),
				format!("{metadata}.asc")
			]
		);
		let updated = std::str::from_utf8(&plan.metadata[0].1)?;
		Document::parse(updated)?;
		assert!(updated.contains("<buildNumber>10</buildNumber>"));
		assert!(updated.contains("<value>1-20261229.123456-10</value>"));
		assert!(updated.contains("<value>1-20261229.123456-9</value>"));
		assert!(!updated.contains("<extension>pom</extension>"));
		assert!(!updated.contains("-11"));
		assert!(delete_plan(&db, dir.path(), &path("1.jar")).is_err());
		let older = delete_plan(&db, dir.path(), &path("9.jar"))?;
		assert_eq!(older.files.len(), 2);
		assert!(older.metadata.is_empty());
		put(
			&store,
			"snapshots/g/lib/1-SNAPSHOT/2-SNAPSHOT/1-SNAPSHOT-2-SNAPSHOT.jar",
			"nested",
		)
		.await?;
		assert!(delete_plan(&db, dir.path(), base).is_err());
		assert!(delete_plan(&db, dir.path(), "snapshots/g/lib").is_err());
		Ok(())
	}
}
