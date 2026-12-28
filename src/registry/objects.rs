use super::{Result, fail};
use crate::storage::{FileRegistry, Store};
use axum::{
	body::Body,
	extract::Request,
	http::{Method, StatusCode, header},
	response::{IntoResponse, Response},
};
use futures_util::TryStreamExt;
use sha2::{Digest, Sha256};
use std::io::SeekFrom;
use tempfile::TempPath;
use tokio::{
	fs::File,
	io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter},
};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

pub(super) async fn temporary(store: &Store, registry: FileRegistry) -> Result<(TempPath, File)> {
	// Двоеточие недопустимо в имени OCI-репозитория, сессии загрузки разделены.
	let upload = store.upload_path(&format!("{}:", registry.key()), Uuid::new_v4());
	let raw = File::options()
		.create_new(true)
		.read(true)
		.write(true)
		.open(&upload)
		.await?
		.into_std()
		.await;
	let temp = TempPath::try_from_path(upload)?;
	raw.try_lock().map_err(anyhow::Error::from)?;
	Ok((temp, File::from_std(raw)))
}

fn range(header: &str, size: u64) -> Option<(u64, u64)> {
	let (first, last) = header.strip_prefix("bytes=")?.split_once('-')?;
	let end = size.checked_sub(1)?;
	if first.is_empty() {
		let count = last.parse::<u64>().ok()?;
		return (count > 0).then_some((size.saturating_sub(count), end));
	}
	let first = first.parse().ok()?;
	let last = if last.is_empty() {
		end
	} else {
		end.min(last.parse().ok()?)
	};
	(first <= last).then_some((first, last))
}

pub(super) async fn download(mut file: File, req: Request) -> Result<Response> {
	let size = file.metadata().await?.len();
	let mut response = Response::builder()
		.header(header::CONTENT_TYPE, "application/octet-stream")
		.header(header::ACCEPT_RANGES, "bytes");
	let mut length = size;
	if req.method() == Method::GET
		&& let Some(part) = req.headers().get(header::RANGE)
	{
		let Some((start, end)) = part.to_str().ok().and_then(|v| range(v, size)) else {
			return Ok((
				StatusCode::RANGE_NOT_SATISFIABLE,
				[(header::CONTENT_RANGE, format!("bytes */{size}"))],
			)
				.into_response());
		};
		file.seek(SeekFrom::Start(start)).await?;
		length = end - start + 1;
		response = response
			.status(StatusCode::PARTIAL_CONTENT)
			.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
	}
	let body = if req.method() == Method::HEAD {
		Body::empty()
	} else {
		Body::from_stream(ReaderStream::with_capacity(file.take(length), 128 * 1024))
	};
	Ok(response
		.header(header::CONTENT_LENGTH, length)
		.body(body)
		.unwrap())
}

pub(super) async fn append(
	file: &mut File,
	body: Body,
	offset: u64,
	mut consume: impl FnMut(&[u8]),
) -> Result<u64> {
	let mut stream = body.into_data_stream();
	let mut writer = BufWriter::with_capacity(128 * 1024, file);
	let mut size = offset;
	while let Some(chunk) = super::read_timeout(stream.try_next()).await?.map_err(|_| {
		fail(
			StatusCode::BAD_REQUEST,
			"BLOB_UPLOAD_INVALID",
			"Загрузка прервана",
		)
	})? {
		writer.write_all(&chunk).await?;
		consume(&chunk);
		size += chunk.len() as u64;
	}
	writer.flush().await?;
	Ok(size)
}

pub(super) fn checksum(hasher: Sha256) -> String {
	format!("sha256:{}", hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn byte_ranges() {
		assert_eq!(range("bytes=1-3", 5), Some((1, 3)));
		assert_eq!(range("bytes=0-6", 5), Some((0, 4)));
		assert_eq!(range("bytes=-2", 5), Some((3, 4)));
		assert_eq!(range("bytes=3-", 5), Some((3, 4)));
		assert_eq!(range("bytes=0-", 0), None);
		assert_eq!(range("bytes=5-", 5), None);
		assert_eq!(range("bytes=2-1", 5), None);
	}
}
