use super::{Error, Result, fail, files, objects, read_timeout, with_write};
use crate::{
	App,
	config::Role,
	storage::{FileRegistry, FileUpload, Publication, Store, insert_file},
};
use axum::{
	extract::{Request, State},
	http::{Method, StatusCode, header},
	response::{IntoResponse, Redirect, Response},
};
use futures_util::{StreamExt, stream::poll_fn};
use multer::Multipart;
use regex::Regex;
use rusqlite::{TransactionBehavior, params};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
	collections::HashMap,
	io,
	sync::{
		Arc, LazyLock,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	task::Poll,
};
use tokio::io::{AsyncWriteExt, BufWriter};

const REGISTRY: FileRegistry = FileRegistry::Pypi;
const MAX_METADATA: usize = 4 * 1024 * 1024;
const JSON: &str = "application/vnd.pypi.simple.v1+json";

fn invalid() -> Error {
	fail(
		StatusCode::BAD_REQUEST,
		"INVALID_PACKAGE",
		"Некорректная публикация PyPI",
	)
}

pub(crate) fn project_name(name: &str) -> Option<String> {
	static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| Regex::new("[-_.]+").unwrap());
	if name.len() > 255
		|| !name
			.bytes()
			.all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
	{
		return None;
	}
	let normalized = SEPARATORS.replace_all(name, "-");
	(!normalized.is_empty() && !normalized.starts_with('-') && !normalized.ends_with('-'))
		.then(|| normalized.to_ascii_lowercase())
}

fn valid_distribution(project: &str, version: &str, filename: &str, kind: &str) -> bool {
	static VERSION: LazyLock<Regex> = LazyLock::new(|| {
		Regex::new(concat!(
			r"^(?:[0-9]+!)?[0-9]+(?:\.[0-9]+)*(?:(?:a|b|rc)[0-9]+)?",
			r"(?:\.post[0-9]+)?(?:\.dev[0-9]+)?(?:\+[a-z0-9]+(?:\.[a-z0-9]+)*)?$",
		))
		.unwrap()
	});
	static WHEEL: LazyLock<Regex> = LazyLock::new(|| {
		Regex::new(concat!(
			r"^(?:[0-9][A-Za-z0-9_.]*-)?",
			r"(?:[A-Za-z0-9_]+(?:\.[A-Za-z0-9_]+)*-){2}",
			r"[A-Za-z0-9_]+(?:\.[A-Za-z0-9_]+)*$",
		))
		.unwrap()
	});
	if filename.len() > 512 || version.len() > 255 || !VERSION.is_match(version) {
		return false;
	}
	let parts = match kind {
		"bdist_wheel" => filename
			.strip_suffix(".whl")
			.and_then(|s| s.split_once('-'))
			.and_then(|(name, rest)| {
				let (v, tags) = rest.split_once('-')?;
				WHEEL.is_match(tags).then_some((name, v))
			}),
		"sdist" => filename
			.strip_suffix(".tar.gz")
			.or_else(|| filename.strip_suffix(".zip"))
			.and_then(|s| s.rsplit_once('-')),
		_ => None,
	};
	parts.is_some_and(|(name, v)| project_name(name).as_deref() == Some(project) && version == v)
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
	let path = req
		.uri()
		.path()
		.strip_prefix("/pypi")
		.ok_or_else(files::not_found)?;
	if matches!(path, "/upload/" | "/upload") {
		if req.method() != Method::POST {
			return Ok((StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response());
		}
		if role == Role::Reader {
			return Err(fail(StatusCode::FORBIDDEN, "DENIED", "Недостаточно прав"));
		}
		let store = app.store.clone();
		return with_write(app, async move { upload(&store, req).await }).await;
	}
	if !matches!(*req.method(), Method::GET | Method::HEAD) {
		return Ok((
			StatusCode::METHOD_NOT_ALLOWED,
			[(header::ALLOW, "GET, HEAD")],
		)
			.into_response());
	}
	if let Some(raw) = path.strip_prefix("/files/") {
		let file = files::file_path(raw)?;
		return files::download(&app.store, REGISTRY, file, req).await;
	}
	if matches!(path, "" | "/" | "/simple") {
		return Ok(Redirect::permanent("/pypi/simple/").into_response());
	}
	let part = path.strip_prefix("/simple/").ok_or_else(files::not_found)?;
	let project = if part.is_empty() {
		None
	} else {
		let name =
			project_name(part.strip_suffix('/').unwrap_or(part)).ok_or_else(files::not_found)?;
		let canonical = format!("/pypi/simple/{name}/");
		if req.uri().path() != canonical {
			return Ok(Redirect::permanent(&canonical).into_response());
		}
		Some(name)
	};
	let json = req
		.headers()
		.get_all(header::ACCEPT)
		.iter()
		.filter_map(|v| v.to_str().ok())
		.flat_map(|v| v.split(','))
		.any(|v| {
			let mut parts = v.split(';').map(str::trim);
			matches!(
				parts.next(),
				Some(JSON | "application/vnd.pypi.simple.latest+json")
			) && !parts
				.any(|p| p.strip_prefix("q=").and_then(|q| q.parse::<f32>().ok()) == Some(0.0))
		});
	let body = index(&app.store, project, json).await?;
	let content_type = if json {
		JSON
	} else {
		"text/html; charset=utf-8"
	};
	Ok((
		[
			(header::CONTENT_TYPE, content_type),
			(header::VARY, "Accept"),
		],
		body,
	)
		.into_response())
}

#[derive(Serialize)]
struct Distribution {
	filename: String,
	url: String,
	hashes: Hashes,
	size: i64,
	#[serde(rename = "requires-python", skip_serializing_if = "Option::is_none")]
	requires_python: Option<String>,
}

#[derive(Serialize)]
struct Hashes {
	sha256: String,
}

fn escape(value: &str) -> String {
	value
		.replace('&', "&amp;")
		.replace('<', "&lt;")
		.replace('>', "&gt;")
		.replace('"', "&quot;")
		.replace('\'', "&#39;")
}

async fn index(store: &Store, project: Option<String>, json: bool) -> Result<String> {
	let meta = json!({"api-version":"1.0"});
	let mut html =
		String::from("<!doctype html><html><head><title>Sitta PyPI</title></head><body>\n");
	if let Some(project) = project {
		let name = project.clone();
		let files = store
			.query(move |db| {
				let mut stmt = db.prepare(
					"SELECT p.filename,p.version,p.requires_python,e.digest,b.size
					 FROM pypi_distributions p JOIN file_entries e ON e.registry='pypi'
					  AND e.directory=p.project||'/'||p.version AND e.name=p.filename
					 JOIN blobs b ON b.digest=e.digest WHERE p.project=?1 ORDER BY p.filename",
				)?;
				let rows = stmt.query_map([&name], |r| {
					let filename: String = r.get(0)?;
					let version: String = r.get(1)?;
					let digest: String = r.get(3)?;
					Ok(Distribution {
						url: format!("/pypi/files/{name}/{version}/{filename}"),
						filename,
						requires_python: r.get(2)?,
						hashes: Hashes {
							sha256: digest.trim_start_matches("sha256:").to_owned(),
						},
						size: r.get(4)?,
					})
				})?;
				Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
			})
			.await?;
		if files.is_empty() {
			return Err(files::not_found());
		}
		if json {
			return Ok(json!({"meta":meta, "name":project,"files":files}).to_string());
		}
		for d in files {
			let requires = d
				.requires_python
				.map(|v| format!(" data-requires-python=\"{}\"", escape(&v)))
				.unwrap_or_default();
			html.push_str(&format!(
				"<a href=\"{}#sha256={}\"{requires}>{}</a><br>\n",
				escape(&d.url),
				escape(&d.hashes.sha256),
				escape(&d.filename)
			));
		}
	} else {
		let names = store
			.query(|db| {
				let mut stmt = db.prepare(
					"SELECT name FROM file_entries WHERE registry='pypi' AND directory='' ORDER BY name",
				)?;
				Ok(stmt
					.query_map([], |r| r.get::<_, String>(0))?
					.collect::<rusqlite::Result<Vec<_>>>()?)
			})
			.await?;
		if json {
			let projects: Vec<_> = names.iter().map(|name| json!({"name":name})).collect();
			return Ok(json!({"meta":meta,"projects":projects}).to_string());
		}
		for name in names {
			let encoded = escape(&name);
			html.push_str(&format!(
				"<a href=\"/pypi/simple/{encoded}/\">{encoded}</a><br>\n"
			));
		}
	}
	html.push_str("</body></html>\n");
	Ok(html)
}

fn oversized() -> Error {
	fail(
		StatusCode::PAYLOAD_TOO_LARGE,
		"METADATA_TOO_LARGE",
		"Метаданные PyPI превышают 4 МиБ",
	)
}

fn multipart_error(err: multer::Error) -> Error {
	if let multer::Error::StreamReadFailed(source) = err
		&& let Some(cause) = source.downcast_ref::<io::Error>()
		&& cause.kind() == io::ErrorKind::FileTooLarge
	{
		return oversized();
	}
	invalid()
}

async fn upload(store: &Store, req: Request) -> Result<Response> {
	let boundary = req
		.headers()
		.get(header::CONTENT_TYPE)
		.and_then(|v| v.to_str().ok())
		.and_then(|ct| multer::parse_boundary(ct).ok())
		.filter(|b| !b.is_empty() && b.len() <= 70)
		.ok_or_else(invalid)?;
	// multer читает поток до Pending. На границе лимита сначала отдаём парсеру
	// уже полученные байты, среди которых может оказаться начало файла.
	let buffered = AtomicUsize::new(0);
	let progress = AtomicBool::new(true);
	let mut input = req.into_body().into_data_stream();
	let stream = poll_fn(|cx| {
		if buffered.load(Ordering::Relaxed) > MAX_METADATA {
			if progress.swap(false, Ordering::Relaxed) {
				cx.waker().wake_by_ref();
				return Poll::Pending;
			}
			return Poll::Ready(Some(Err(io::Error::from(io::ErrorKind::FileTooLarge))));
		}
		input.poll_next_unpin(cx).map(|piece| {
			piece.map(|chunk| {
				let data = chunk.map_err(io::Error::other)?;
				buffered.fetch_add(data.len(), Ordering::Relaxed);
				Ok(data)
			})
		})
	});
	let mut form = Multipart::new(stream, boundary);
	let (temp, mut file) = objects::temporary(store, REGISTRY).await?;
	let mut fields = HashMap::new();
	let mut filename = None;
	let mut sha256 = Sha256::new();
	let mut size = 0u64;
	while let Some(mut field) = read_timeout(form.next_field())
		.await?
		.map_err(multipart_error)?
	{
		progress.store(true, Ordering::Relaxed);
		let name = field.name().ok_or_else(invalid)?.to_owned();
		if name == "content" {
			if filename.is_some() {
				return Err(invalid());
			}
			filename = Some(field.file_name().ok_or_else(invalid)?.to_owned());
			let mut writer = BufWriter::with_capacity(128 * 1024, &mut file);
			while let Some(chunk) = read_timeout(field.chunk())
				.await?
				.map_err(multipart_error)?
			{
				buffered.fetch_sub(chunk.len(), Ordering::Relaxed);
				progress.store(true, Ordering::Relaxed);
				writer.write_all(&chunk).await?;
				sha256.update(&chunk);
				size += chunk.len() as u64;
			}
			writer.flush().await?;
		} else {
			let bytes = read_timeout(field.bytes())
				.await?
				.map_err(multipart_error)?;
			if matches!(
				name.as_str(),
				":action"
					| "protocol_version"
					| "filetype"
					| "name"
					| "version"
					| "requires_python"
					| "sha256_digest"
			) {
				if bytes.len() > 1024 {
					return Err(invalid());
				}
				let value = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
				if value.chars().any(char::is_control)
					|| fields.insert(name, value.to_owned()).is_some()
				{
					return Err(invalid());
				}
			}
		}
		progress.store(true, Ordering::Relaxed);
	}
	if buffered.load(Ordering::Relaxed) > MAX_METADATA {
		return Err(oversized());
	}
	let get = |key: &str| fields.get(key).map(String::as_str).ok_or_else(invalid);
	let project = project_name(get("name")?).ok_or_else(invalid)?;
	let version = get("version")?.to_owned();
	let filename = filename.ok_or_else(invalid)?;
	if get(":action")? != "file_upload"
		|| get("protocol_version")? != "1"
		|| size == 0
		|| !valid_distribution(&project, &version, &filename, get("filetype")?)
	{
		return Err(invalid());
	}
	let digest = objects::checksum(sha256);
	if !get("sha256_digest")?.eq_ignore_ascii_case(&digest["sha256:".len()..]) {
		return Err(fail(
			StatusCode::BAD_REQUEST,
			"DIGEST_INVALID",
			"SHA-256 не совпадает",
		));
	}
	file.sync_all().await?;
	let upload = FileUpload {
		temp,
		digest,
		size,
		maven: None,
	};
	let requires = fields.remove("requires_python");
	let created = store
		.write(move |db| {
			let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
			if tx.execute(
				"INSERT INTO pypi_distributions (project, filename, version, requires_python)
				 VALUES (?1,?2,?3,?4) ON CONFLICT DO NOTHING",
				params![project, filename, version, requires],
			)? == 0
			{
				return Ok(false);
			}
			let path = format!("{project}/{version}/{filename}");
			if insert_file(&tx, REGISTRY, &path, &upload, false)? != Publication::Created {
				return Ok(false);
			}
			tx.commit()?;
			Ok(true)
		})
		.await?;
	if !created {
		return Err(fail(
			StatusCode::CONFLICT,
			"FILE_EXISTS",
			"Файл пакета уже опубликован",
		));
	}
	Ok(StatusCode::OK.into_response())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn canonical_names_and_artifacts() {
		assert_eq!(
			project_name("Package.._One").as_deref(),
			Some("package-one")
		);
		for name in ["", ".a", "pkg-", "a/b", "а", "pkg\n", "a<q>"] {
			assert!(project_name(name).is_none());
		}
		assert!(valid_distribution(
			"package-one",
			"1.2+local.1",
			"Package_One-1.2+local.1-py3-none-any.whl",
			"bdist_wheel"
		));
		assert!(valid_distribution(
			"package-one",
			"2.0rc1",
			"package-one-2.0rc1.tar.gz",
			"sdist"
		));
		assert!(valid_distribution(
			"example",
			"1.0",
			"example-1.0-1-py2.py3-none-any.whl",
			"bdist_wheel"
		));
		for file in [
			"other-1.0-py3-none-any.whl",
			"example-1.1-py3-none-any.whl",
			"example-1.0-other-py3-none-any.whl",
			"example-1.0-py3-none-../any.whl",
			"example-1.0-py3-none-evil?.whl",
			"example-1.0-any.whl",
		] {
			assert!(
				!valid_distribution("example", "1.0", file, "bdist_wheel"),
				"{file}"
			);
		}
	}
}
