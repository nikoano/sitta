use super::{Error, Result, files, objects, read_timeout, with_write};
use crate::{
	App,
	config::Role,
	storage::{
		FileRegistry, FileUpload, Store,
		npm::{Release, archive},
	},
};
use axum::{
	Json,
	body::{Body, to_bytes},
	extract::{Request, State},
	http::{Method, StatusCode, header},
	response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD, read::DecoderReader};
use futures_util::TryStreamExt;
use percent_encoding::percent_decode_str;
use regex::Regex;
use semver::{Version, VersionReq};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::{
	collections::BTreeMap,
	fs::File,
	io::{Read, Seek, Write},
	sync::{Arc, LazyLock},
};
use tempfile::{SpooledData, TempPath};
use tokio::{
	io::{AsyncWriteExt, BufWriter},
	sync::Semaphore,
};
use tokio_util::io::ReaderStream;

const MAX_JSON: usize = 96 * 1024 * 1024;
const MAX_MANIFEST: usize = 1024 * 1024;
static DECODERS: Semaphore = Semaphore::const_new(2);

fn error(status: StatusCode, message: &'static str) -> Error {
	Error(Box::new(
		(status, Json(json!({"error":message}))).into_response(),
	))
}

fn invalid() -> Error {
	error(StatusCode::BAD_REQUEST, "Неверные данные пакета npm")
}

fn missing() -> Error {
	error(StatusCode::NOT_FOUND, "Пакет, версия или тег не найдены")
}

fn too_large() -> Error {
	error(
		StatusCode::PAYLOAD_TOO_LARGE,
		"Превышен допустимый размер данных npm",
	)
}

pub(crate) fn valid_name(name: &str) -> bool {
	static NAME: LazyLock<Regex> =
		LazyLock::new(|| Regex::new(r"^(?:@[a-z0-9][a-z0-9._-]*/)?[a-z0-9][a-z0-9._-]*$").unwrap());
	name.len() <= 214 && !matches!(name, "node_modules" | "favicon.ico") && NAME.is_match(name)
}

fn valid_tag(tag: &str) -> bool {
	super::tag(tag)
		&& !matches!(tag, "__proto__" | "constructor" | "prototype" | "x" | "X")
		&& VersionReq::parse(tag).is_err()
}

fn valid_version(version: &str) -> bool {
	version.len() <= 256 && Version::parse(version).is_ok()
}

pub(super) async fn dispatch(State(app): State<Arc<App>>, req: Request) -> Response {
	let mut response = handle(&app, req).await.unwrap_or_else(|e| *e.0);
	response
		.headers_mut()
		.insert("x-content-type-options", "nosniff".parse().unwrap());
	response
}

async fn handle(app: &App, req: Request) -> Result<Response> {
	let role = app
		.auth
		.authenticate_basic(req.headers())
		.await
		.map_err(|r| Error(Box::new(r)))?;
	let path = percent_decode_str(req.uri().path().strip_prefix("/npm/").unwrap_or(""))
		.decode_utf8()
		.map_err(|_| invalid())?;
	let path = path.strip_suffix('/').unwrap_or(&path);
	let read = matches!(*req.method(), Method::GET | Method::HEAD);
	if !read && !matches!(role, Role::Admin | Role::Writer) {
		return Err(error(StatusCode::FORBIDDEN, "Недостаточно прав"));
	}
	let store = app.store.clone();
	if let Some(route) = path.strip_prefix("-/package/") {
		let (name, action) = route.rsplit_once("/dist-tags").ok_or_else(missing)?;
		if !valid_name(name) {
			return Err(invalid());
		}
		let name = name.to_owned();
		if read && action.is_empty() {
			return Ok(Json(store.npm_tags(name).await?.ok_or_else(missing)?).into_response());
		}
		let tag = action
			.strip_prefix('/')
			.filter(|s| valid_tag(s))
			.ok_or_else(invalid)?
			.to_owned();
		return with_write(app, async move {
			let version = match *req.method() {
				Method::PUT => {
					let data = read_timeout(to_bytes(req.into_body(), 1024))
						.await?
						.map_err(|_| invalid())?;
					let version: String = serde_json::from_slice(&data).map_err(|_| invalid())?;
					if !valid_version(&version) {
						return Err(invalid());
					}
					Some(version)
				}
				Method::DELETE => None,
				_ => {
					return Err(error(
						StatusCode::METHOD_NOT_ALLOWED,
						"Метод не поддерживается",
					));
				}
			};
			if !store.change_npm_tag(name, tag, version).await? {
				return Err(missing());
			}
			Ok(StatusCode::NO_CONTENT.into_response())
		})
		.await;
	}
	if path.starts_with("-/") {
		return Err(missing());
	}
	if let Some((name, filename)) = path.split_once("/-/") {
		if !read || !valid_name(name) {
			return Err(missing());
		}
		let short = name.rsplit('/').next().unwrap();
		let version = filename
			.strip_suffix(".tgz")
			.and_then(|s| s.strip_prefix(short))
			.and_then(|s| s.strip_prefix('-'))
			.filter(|v| valid_version(v))
			.ok_or_else(missing)?;
		let key = format!("{name}/{version}/{filename}");
		return files::download(&store, FileRegistry::Npm, key, req).await;
	}
	if req.method() == Method::PUT {
		if !valid_name(path) {
			return Err(invalid());
		}
		let name = path.to_owned();
		return with_write(app, async move { publish(&store, name, req).await }).await;
	}
	if !read {
		return Err(error(
			StatusCode::METHOD_NOT_ALLOWED,
			"Метод не поддерживается",
		));
	}
	let (name, selector) = if valid_name(path) {
		(path, None)
	} else {
		let (name, version) = path.rsplit_once('/').ok_or_else(missing)?;
		if !valid_name(name) || !(valid_version(version) || valid_tag(version)) {
			return Err(missing());
		}
		(name, Some(version))
	};
	if let Some(selector) = selector {
		let version = store
			.npm_version(name.to_owned(), selector.to_owned(), app.public_url.clone())
			.await?;
		return Ok(Json(version.ok_or_else(missing)?).into_response());
	}
	let (data, len) = store
		.npm_package(name.to_owned(), app.public_url.clone())
		.await?
		.ok_or_else(missing)?;
	let body = match data {
		_ if req.method() == Method::HEAD => Body::empty(),
		SpooledData::InMemory(buf) => Body::from(buf.into_inner()),
		SpooledData::OnDisk(file) => {
			Body::from_stream(ReaderStream::new(tokio::fs::File::from_std(file)))
		}
	};
	Ok(Response::builder()
		.header(header::CONTENT_TYPE, "application/json")
		.header(header::CONTENT_LENGTH, len)
		.body(body)
		.unwrap())
}

#[derive(Deserialize)]
struct Document<'a> {
	name: &'a str,
	#[serde(borrow)]
	versions: &'a RawValue,
	#[serde(rename = "dist-tags", borrow)]
	tags: &'a RawValue,
	#[serde(
		rename = "_attachments",
		borrow,
		deserialize_with = "single_attachment"
	)]
	attachment: (&'a str, Attachment<'a>),
}

#[derive(Deserialize)]
struct Attachment<'a> {
	data: &'a str,
	length: Option<u64>,
}

fn single_attachment<'de, D: serde::Deserializer<'de>>(
	data: D,
) -> std::result::Result<(&'de str, Attachment<'de>), D::Error> {
	use serde::de::{Error, MapAccess, Visitor};
	struct One;
	impl<'de> Visitor<'de> for One {
		type Value = (&'de str, Attachment<'de>);
		fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
			f.write_str("один архив npm")
		}
		fn visit_map<A: MapAccess<'de>>(
			self,
			mut map: A,
		) -> std::result::Result<Self::Value, A::Error> {
			let entry = map
				.next_entry()?
				.ok_or_else(|| A::Error::invalid_length(0, &self))?;
			if map.next_key::<&str>()?.is_some() {
				return Err(A::Error::invalid_length(2, &self));
			}
			Ok(entry)
		}
	}
	data.deserialize_map(One)
}

fn unpack(name: String, mut file: File, temp: TempPath) -> Result<Release> {
	file.rewind()?;
	let mut body = Vec::with_capacity(file.metadata()?.len() as usize);
	file.read_to_end(&mut body)?;
	let document: Document = serde_json::from_slice(&body).map_err(|_| invalid())?;
	if document.versions.get().len() > MAX_MANIFEST || document.tags.get().len() > 65536 {
		return Err(too_large());
	}
	let mut versions: BTreeMap<String, Value> =
		serde_json::from_str(document.versions.get()).map_err(|_| invalid())?;
	let tags: BTreeMap<String, String> =
		serde_json::from_str(document.tags.get()).map_err(|_| invalid())?;
	if document.name != name || versions.len() != 1 || tags.is_empty() {
		return Err(invalid());
	}
	let (version, mut manifest) = versions.pop_first().ok_or_else(invalid)?;
	let (filename, attachment) = document.attachment;
	if !valid_version(&version)
		|| manifest["name"] != name
		|| manifest["version"] != version
		|| (filename != archive(&name, &version) && filename != format!("{name}-{version}.tgz"))
		|| tags.iter().any(|(tag, v)| !valid_tag(tag) || v != &version)
	{
		return Err(invalid());
	}
	file.set_len(0)?;
	file.rewind()?;
	let mut data = DecoderReader::new(attachment.data.as_bytes(), &STANDARD);
	let mut sha1 = Sha1::new();
	let mut sha256 = Sha256::new();
	let mut sha512 = Sha512::new();
	let mut buf = vec![0; 65536];
	let mut size = 0u64;
	loop {
		let n = data.read(&mut buf).map_err(|_| invalid())?;
		if n == 0 {
			break;
		}
		sha1.update(&buf[..n]);
		sha256.update(&buf[..n]);
		sha512.update(&buf[..n]);
		file.write_all(&buf[..n])?;
		size += n as u64;
	}
	let integrity = format!("sha512-{}", STANDARD.encode(sha512.finalize()));
	let shasum = hex::encode(sha1.finalize());
	let digest = format!("sha256:{}", hex::encode(sha256.finalize()));
	let dist = &manifest["dist"];
	if size == 0
		|| attachment.length.is_some_and(|len| len != size)
		|| dist.get("shasum").is_some_and(|sum| sum != &shasum)
		|| dist.get("integrity").is_some_and(|sum| sum != &integrity)
	{
		return Err(error(
			StatusCode::BAD_REQUEST,
			"Размер или контрольная сумма архива npm не совпадают",
		));
	}
	if let Value::Object(ref mut properties) = manifest {
		for key in [
			"_resolved",
			"_integrity",
			"_from",
			"_auth",
			"_authToken",
			"_attachments",
		] {
			properties.remove(key);
		}
	}
	manifest["dist"] = json!({"shasum":shasum,"integrity":integrity});
	file.sync_all()?;
	Ok(Release {
		name,
		version,
		manifest: manifest.to_string(),
		tags: tags.into_keys().collect(),
		upload: FileUpload {
			temp,
			digest,
			size,
			maven: None,
		},
	})
}

async fn publish(store: &Store, name: String, req: Request) -> Result<Response> {
	if req
		.headers()
		.get(header::CONTENT_LENGTH)
		.and_then(|v| v.to_str().ok())
		.and_then(|s| s.parse::<usize>().ok())
		.is_some_and(|n| n > MAX_JSON)
	{
		return Err(too_large());
	}
	let (temp, file) = objects::temporary(store, FileRegistry::Npm).await?;
	let mut writer = BufWriter::with_capacity(128 * 1024, file);
	let mut stream = req.into_body().into_data_stream();
	let mut size = 0;
	while let Some(chunk) = read_timeout(stream.try_next())
		.await?
		.map_err(|_| invalid())?
	{
		size += chunk.len();
		if size > MAX_JSON {
			return Err(too_large());
		}
		writer.write_all(&chunk).await?;
	}
	writer.flush().await?;
	let file = writer.into_inner().into_std().await;
	// Медленные загрузки не занимают слоты разбора больших JSON с архивом в base64.
	let permit = DECODERS.acquire().await.map_err(anyhow::Error::from)?;
	let release = tokio::task::spawn_blocking(move || {
		let _permit = permit;
		unpack(name, file, temp)
	})
	.await
	.map_err(anyhow::Error::from)??;
	let id = format!("{}@{}", release.name, release.version);
	if !store.publish_npm(release).await? {
		return Err(error(StatusCode::CONFLICT, "Эта версия уже опубликована"));
	}
	Ok((StatusCode::CREATED, Json(json!({"ok":true,"id":id}))).into_response())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn names_versions_and_tags() {
		for name in ["pkg", "@team/lib", "my.pkg", "mod_u-le"] {
			assert!(valid_name(name));
		}
		for bad in [
			"@team",
			"@/a",
			"@team/..",
			"pkg/name",
			"@team/pkg/abc",
			"_bad",
			"-bad",
			"../bad",
			"Bad",
			"node_modules",
		] {
			assert!(!valid_name(bad));
		}
		for tag in ["latest", "beta", "next-1", "v-next"] {
			assert!(valid_tag(tag));
		}
		for bad in ["1.0.0", "1.2", "..", "../test", "__proto__", "*"] {
			assert!(!valid_tag(bad));
		}
		assert!(valid_version("1.0.0-rc.3"));
		assert!(!valid_version("1.0"));
	}
}
