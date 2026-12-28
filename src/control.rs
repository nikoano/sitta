use crate::{management::Manager, storage::FileRegistry};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
	fs,
	io::{self, BufWriter, ErrorKind, IsTerminal, Write},
	os::unix::fs::{FileTypeExt, PermissionsExt},
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};
use tokio::{
	io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
	net::{UnixListener, UnixStream},
	task::JoinSet,
	time::timeout,
};
use tokio_util::sync::CancellationToken;

pub(crate) const PAGE_SIZE: usize = 100;

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct CatalogPage {
	pub rows: Vec<Value>,
	pub next: Option<String>,
}

#[derive(Subcommand, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
	/// Состояние реестра и последняя операция
	Status,
	/// Использование тома и размер уникальных слоёв
	Storage,
	/// Репозитории и размеры их слоёв
	Repositories,
	/// Теги и digest одного репозитория
	Tags { repository: String },
	/// Содержимое одного каталога Generic
	Files {
		/// Путь относительно корня Generic
		#[arg(default_value = "")]
		directory: String,
		#[arg(skip)]
		filter: String,
		#[arg(skip)]
		cursor: Option<String>,
	},
	/// Содержимое одного каталога Maven
	Maven {
		/// Путь относительно корня Maven
		#[arg(default_value = "")]
		directory: String,
		#[arg(skip)]
		filter: String,
		#[arg(skip)]
		cursor: Option<String>,
	},
	/// Содержимое одного каталога npm
	Npm {
		/// Путь относительно корня npm
		#[arg(default_value = "")]
		directory: String,
		#[arg(skip)]
		filter: String,
		#[arg(skip)]
		cursor: Option<String>,
	},
	/// Содержимое одного каталога PyPI
	Pypi {
		/// Путь относительно корня PyPI
		#[arg(default_value = "")]
		directory: String,
		#[arg(skip)]
		filter: String,
		#[arg(skip)]
		cursor: Option<String>,
	},
	#[command(skip)]
	Catalog {
		repository: Option<String>,
		filter: String,
		by_value: bool,
		cursor: Option<String>,
	},
	/// Удалить выбранные ссылки из реестра, оставив физическую очистку GC
	Delete {
		#[command(subcommand)]
		target: DeleteTarget,
		/// Показать состав и размер без удаления
		#[arg(long, global = true, conflicts_with = "yes")]
		dry_run: bool,
		/// Удалить без запроса подтверждения
		#[arg(long, global = true)]
		yes: bool,
		#[arg(skip)]
		revision: Option<String>,
	},
	/// Проверить или очистить хранилище
	Gc {
		/// Рассчитать объём без удаления
		#[arg(long)]
		dry_run: bool,
		#[command(subcommand)]
		command: Option<GcCommand>,
	},
	/// Проверить, отвечает ли сервер
	Health,
	/// Проверить доступность хранилища и готовность реестра
	Ready,
}

#[derive(Clone, Debug, Subcommand, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum DeleteTarget {
	/// Снять один тег OCI
	Tag { repository: String, tag: String },
	/// Удалить весь репозиторий OCI, включая образы без тегов
	Repository { repository: String },
	/// Удалить файл Generic
	File { path: String },
	/// Удалить папку Generic со всем содержимым
	Directory { path: String },
	/// Удалить артефакт, версию или сборку SNAPSHOT по пути в releases/ или snapshots/
	Maven { path: String },
	/// Удалить пакет npm целиком или указанную версию
	Npm {
		name: String,
		version: Option<String>,
	},
	/// Удалить проект PyPI целиком или указанную версию
	Pypi {
		name: String,
		version: Option<String>,
	},
}

#[derive(Subcommand, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GcCommand {
	/// Текущая или последняя операция
	Status,
	/// История проверок и очисток
	History {
		#[arg(long, default_value_t = 20)]
		limit: u32,
	},
}

impl Action {
	async fn execute(self, manager: &Manager) -> Result<Value> {
		match self {
			Self::Health => Ok(json!({"healthy":true})),
			Self::Ready => manager.ready().await,
			Self::Status => manager.status().await,
			Self::Storage => manager.storage().await,
			Self::Repositories => manager.catalog(None, String::new(), false, None).await,
			Self::Tags { repository } => {
				manager
					.catalog(Some(repository), String::new(), false, None)
					.await
			}
			Self::Files {
				directory,
				filter,
				cursor,
			} => {
				manager
					.files(FileRegistry::Generic, directory, filter, cursor)
					.await
			}
			Self::Maven {
				directory,
				filter,
				cursor,
			} => {
				manager
					.files(FileRegistry::Maven, directory, filter, cursor)
					.await
			}
			Self::Pypi {
				directory,
				filter,
				cursor,
			} => {
				manager
					.files(FileRegistry::Pypi, directory, filter, cursor)
					.await
			}
			Self::Npm {
				directory,
				filter,
				cursor,
			} => {
				manager
					.files(FileRegistry::Npm, directory, filter, cursor)
					.await
			}
			Self::Catalog {
				repository,
				filter,
				by_value,
				cursor,
			} => manager.catalog(repository, filter, by_value, cursor).await,
			Self::Delete {
				target,
				dry_run,
				yes,
				revision,
			} => {
				ensure!(
					dry_run != yes,
					"Требуется просмотр или явное подтверждение удаления"
				);
				manager.delete(target, dry_run, revision).await
			}
			Self::Gc { dry_run, command } => {
				ensure!(
					!dry_run || command.is_none(),
					"Параметр --dry-run доступен только при запуске GC"
				);
				match command {
					None => manager.wait_gc(dry_run).await,
					Some(GcCommand::Status) => manager.last().await,
					Some(GcCommand::History { limit }) => manager.history(limit).await,
				}
			}
		}
	}

	pub async fn request(mut self, dir: &Path) -> Result<()> {
		if let Self::Delete {
			target,
			dry_run: false,
			yes: false,
			..
		} = &self
		{
			ensure!(
				io::stdin().is_terminal() && io::stderr().is_terminal(),
				"Для удаления нужен терминал или --yes. Для проверки доступен --dry-run"
			);
			let preview = Self::Delete {
				target: target.clone(),
				dry_run: true,
				yes: false,
				revision: None,
			}
			.query(dir)
			.await?;
			eprintln!(
				"{}",
				preview["target"]
					.as_str()
					.context("Нет описания удаления")?
			);
			eprintln!(
				"Тегов: {}. Файлов: {}. Логический размер: {} байт. Место освобождает GC.",
				preview["tags"], preview["files"], preview["bytes"]
			);
			eprint!("Удалить? [д/N] ");
			io::stderr().flush()?;
			let mut answer = String::new();
			io::stdin().read_line(&mut answer)?;
			ensure!(
				matches!(
					answer.trim().to_lowercase().as_str(),
					"д" | "да" | "y" | "yes"
				),
				"Удаление отменено"
			);
			self = Self::Delete {
				target: target.clone(),
				dry_run: false,
				yes: true,
				revision: Some(
					preview["revision"]
						.as_str()
						.context("Нет версии предпросмотра")?
						.into(),
				),
			};
		}
		let value = self.query(dir).await?;
		let repository = match &self {
			Self::Repositories
			| Self::Npm { .. }
			| Self::Pypi { .. }
			| Self::Files { .. }
			| Self::Maven { .. } => None,
			Self::Tags { repository } => Some(repository.clone()),
			_ => {
				println!("{}", serde_json::to_string_pretty(&value)?);
				return Ok(());
			}
		};
		let mut page: CatalogPage = serde_json::from_value(value)?;
		let mut out = BufWriter::new(io::stdout());
		if let Some(name) = &repository {
			write!(
				out,
				"{{\"repository\":{},\"tags\":",
				serde_json::to_string(name)?
			)?;
		}
		write!(out, "[")?;
		let mut separator = "";
		loop {
			for row in page.rows {
				write!(out, "{separator}\n  {row}")?;
				separator = ",";
			}
			let Some(next) = page.next else { break };
			match &mut self {
				Self::Npm { cursor, .. }
				| Self::Pypi { cursor, .. }
				| Self::Files { cursor, .. }
				| Self::Maven { cursor, .. }
				| Self::Catalog { cursor, .. } => *cursor = Some(next),
				_ => {
					self = Self::Catalog {
						repository: repository.clone(),
						filter: String::new(),
						by_value: false,
						cursor: Some(next),
					}
				}
			}
			page = serde_json::from_value(self.query(dir).await?)?;
		}
		writeln!(out, "\n]{}", if repository.is_some() { "}" } else { "" })?;
		out.flush()?;
		Ok(())
	}

	pub async fn query(&self, dir: &Path) -> Result<Value> {
		let path = dir.join("sitta.sock");
		let mut stream = UnixStream::connect(&path)
			.await
			.with_context(|| format!("Нет подключения к {}", path.display()))?;
		let mut data = serde_json::to_vec(self)?;
		data.push(b'\n');
		stream.write_all(&data).await?;
		stream.shutdown().await?;
		let mut response = Vec::new();
		stream
			.take(32 * 1024 * 1024)
			.read_to_end(&mut response)
			.await?;
		let result: Result<Value, String> =
			serde_json::from_slice(&response).context("Не удалось прочитать ответ сервера")?;
		result.map_err(anyhow::Error::msg)
	}
}

pub struct Socket {
	listener: UnixListener,
	path: PathBuf,
}

impl Socket {
	pub fn bind(dir: &Path) -> Result<Self> {
		// Только владелец эксклюзивной блокировки Store может убрать сокет после сбоя.
		let path = dir.join("sitta.sock");
		match fs::symlink_metadata(&path) {
			Ok(meta) => {
				ensure!(
					meta.file_type().is_socket(),
					"Путь для сокета занят файлом: {}",
					path.display()
				);
				fs::remove_file(&path)?;
			}
			Err(err) if err.kind() == ErrorKind::NotFound => (),
			Err(err) => return Err(err.into()),
		}
		let listener = UnixListener::bind(&path)
			.with_context(|| format!("Не удалось открыть сокет {}", path.display()))?;
		fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
		Ok(Self { listener, path })
	}

	pub async fn serve(self, manager: Arc<Manager>, stop: CancellationToken) -> Result<()> {
		let mut handlers = JoinSet::new();
		loop {
			let (stream, _) = tokio::select! {
				_ = stop.cancelled()=>break,
				Some(_) = handlers.join_next()=>continue,
				// При занятых обработчиках новые подключения остаются в очереди сокета.
				accepted = self.listener.accept(), if handlers.len() < 32 => accepted?,
			};
			let Ok(peer) = stream.peer_cred() else {
				continue;
			};
			if peer.uid() != 0 && peer.uid() != nix::unistd::geteuid().as_raw() {
				continue;
			}
			let manager = manager.clone();
			handlers.spawn(async move {
				if let Err(err) = serve_one(stream, &manager).await {
					tracing::debug!(error=?err,"Запрос к локальному сокету завершился с ошибкой");
				}
			});
		}
		while handlers.join_next().await.is_some() {}
		Ok(())
	}
}

impl Drop for Socket {
	fn drop(&mut self) {
		if fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_socket()) {
			let _ = fs::remove_file(&self.path);
		}
	}
}

async fn serve_one(mut stream: UnixStream, manager: &Manager) -> Result<()> {
	let mut input = Vec::new();
	let mut reader = BufReader::new((&mut stream).take(16 * 1024));
	timeout(Duration::from_secs(5), reader.read_until(b'\n', &mut input)).await??;
	ensure!(input.last() == Some(&b'\n'), "Неполный запрос");
	let command: Action = serde_json::from_slice(&input)?;
	let response = command
		.execute(manager)
		.await
		.map_err(|err| format!("{err:#}"));
	let bytes = serde_json::to_vec(&response)?;
	timeout(Duration::from_secs(10), stream.write_all(&bytes)).await??;
	Ok(())
}
