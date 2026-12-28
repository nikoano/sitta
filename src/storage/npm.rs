use super::{FileRegistry, FileUpload, Publication, Store, insert_file};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
	collections::BTreeMap,
	io::{BufWriter, Seek, Write},
};
use tempfile::{SpooledData, spooled_tempfile_in};

pub(crate) struct Release {
	pub name: String,
	pub version: String,
	pub manifest: String,
	pub tags: Vec<String>,
	pub upload: FileUpload,
}

fn manifest(name: &str, version: &str, body: &str, url: &str) -> Result<Value> {
	let mut value: Value = serde_json::from_str(body)?;
	// Адрес меняется вместе с public_url, без доверия к Host или dist.tarball из публикации.
	value["dist"]["tarball"] =
		Value::String(format!("{url}/npm/{name}/-/{}", archive(name, version)));
	Ok(value)
}

pub(crate) fn archive(name: &str, version: &str) -> String {
	let short = name.rsplit('/').next().unwrap();
	format!("{short}-{version}.tgz")
}

fn tags(db: &Connection, name: &str) -> Result<BTreeMap<String, String>> {
	let mut stmt = db.prepare("SELECT tag,version FROM npm_tags WHERE name=?1")?;
	Ok(stmt
		.query_map([name], |r| Ok((r.get(0)?, r.get(1)?)))?
		.collect::<rusqlite::Result<_>>()?)
}

const SET_TAG: &str = "INSERT INTO npm_tags (name,tag,version) VALUES (?1,?2,?3)
	ON CONFLICT (name,tag) DO UPDATE SET version=excluded.version";

impl Store {
	pub(crate) async fn publish_npm(&self, release: Release) -> Result<bool> {
		self.write(move |db| {
			let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
			let Release {
				name,
				version,
				manifest,
				tags,
				upload,
			} = release;
			if tx.execute(
				"INSERT INTO npm_versions (name,version,manifest) VALUES (?1,?2,?3)
				 ON CONFLICT DO NOTHING",
				params![name, version, manifest],
			)? == 0
			{
				return Ok(false);
			}
			for tag in tags {
				tx.execute(SET_TAG, params![name, tag, version])?;
			}
			let path = format!("{name}/{version}/{}", archive(&name, &version));
			if insert_file(&tx, FileRegistry::Npm, &path, &upload, false)? != Publication::Created {
				return Ok(false);
			}
			tx.commit()?;
			Ok(true)
		})
		.await
	}

	pub(crate) async fn npm_version(
		&self,
		name: String,
		selector: String,
		url: String,
	) -> Result<Option<Value>> {
		self.query(move |db| {
			let row: Option<(String, String)> = db
				.query_row(
					"SELECT version,manifest FROM npm_versions WHERE name=?1 AND version=coalesce(
				 (SELECT version FROM npm_tags WHERE name=?1 AND tag=?2),?2)",
					[&name, &selector],
					|r| Ok((r.get(0)?, r.get(1)?)),
				)
				.optional()?;
			row.map(|(version, data)| manifest(&name, &version, &data, &url))
				.transpose()
		})
		.await
	}

	pub(crate) async fn npm_package(
		&self,
		name: String,
		url: String,
	) -> Result<Option<(SpooledData, u64)>> {
		let dir = self.path().join("uploads");
		self.query(move |db| {
			// Теги и версии в одном ответе относятся к одному снимку базы.
			let tx = db.unchecked_transaction()?;
			let tags = tags(&tx, &name)?;
			let mut stmt =
				tx.prepare("SELECT version,manifest,published FROM npm_versions WHERE name=?1")?;
			let mut rows = stmt.query([&name])?;
			// Большой ответ собирается по одной версии. При медленном скачивании
			// соединение SQLite уже свободно, временный файл закрывается вместе с ответом.
			let mut body = spooled_tempfile_in(1024 * 1024, dir);
			{
				let mut out = BufWriter::new(&mut body);
				let mut times = BTreeMap::<String, String>::new();
				let mut description = Value::Null;
				write!(out, "{{\"versions\":{{")?;
				while let Some(row) = rows.next()? {
					let version: String = row.get(0)?;
					let data = manifest(&name, &version, row.get_ref(1)?.as_str()?, &url)?;
					if tags.get("latest") == Some(&version) {
						description = data["description"].clone();
					}
					if !times.is_empty() {
						write!(out, ",")?;
					}
					serde_json::to_writer(&mut out, &version)?;
					write!(out, ":")?;
					serde_json::to_writer(&mut out, &data)?;
					times.insert(version, row.get(2)?);
				}
				if times.is_empty() {
					return Ok(None);
				}
				write!(
					out,
					"}},\"name\":{},\"_id\":{},\"description\":{},\"dist-tags\":",
					json!(name),
					json!(name),
					description
				)?;
				serde_json::to_writer(&mut out, &tags)?;
				write!(out, ",\"time\":")?;
				serde_json::to_writer(&mut out, &times)?;
				write!(out, "}}")?;
				out.flush()?;
			}
			let len = body.stream_position()?;
			body.rewind()?;
			Ok(Some((body.into_inner(), len)))
		})
		.await
	}

	pub(crate) async fn npm_tags(&self, name: String) -> Result<Option<BTreeMap<String, String>>> {
		self.query(move |db| {
			if !db
				.prepare("SELECT 1 FROM npm_versions WHERE name=?1 LIMIT 1")?
				.exists([&name])?
			{
				return Ok(None);
			}
			Ok(Some(tags(db, &name)?))
		})
		.await
	}

	pub(crate) async fn change_npm_tag(
		&self,
		name: String,
		tag: String,
		version: Option<String>,
	) -> Result<bool> {
		self.write(move |db| {
			let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
			let changed = if let Some(version) = version {
				if !tx
					.prepare("SELECT 1 FROM npm_versions WHERE name=?1 AND version=?2")?
					.exists([&name, &version])?
				{
					return Ok(false);
				}
				tx.execute(SET_TAG, params![name, tag, version])?
			} else {
				tx.execute("DELETE FROM npm_tags WHERE name=?1 AND tag=?2", [name, tag])?
			};
			tx.commit()?;
			Ok(changed != 0)
		})
		.await
	}
}
