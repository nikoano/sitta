mod auth;
mod config;
mod control;
mod gc;
mod management;
mod registry;
mod storage;
mod telegram;
mod tui;

use anyhow::{Context, Result, ensure};
use axum::serve::ListenerExt;
use clap::{Parser, Subcommand};
use config::Config;
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::sync::RwLock;
use tokio::{net::TcpListener, signal};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
	#[command(subcommand)]
	command: Command,
	/// Путь к файлу YAML
	#[arg(long, global = true)]
	config: Option<PathBuf>,
	/// Адрес и порт HTTP-сервера
	#[arg(long, global = true)]
	listen: Option<SocketAddr>,
	/// Внешний URL реестра без пути
	#[arg(long, global = true)]
	public_url: Option<String>,
	/// Каталог SQLite и слоёв
	#[arg(long, global = true)]
	storage_path: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
	/// Открыть терминальный интерфейс администратора
	Tui,
	/// Создать или изменить YAML в интерактивном мастере
	Setup,
	/// Проверить настройки, связь с процессом и готовность хранилища
	Doctor,
	/// Запустить реестр
	Serve,
	/// Проверить настройки без запуска и открытия хранилища
	Check,
	#[command(flatten)]
	Manage(control::Action),
	/// Установить службу из GitHub Releases
	Install {
		/// Настроить реестр в мастере до первого запуска
		#[arg(short, long)]
		interactive: bool,
		#[arg(long)]
		version: Option<String>,
	},
	/// Обновить установленную службу
	Update {
		#[arg(long)]
		version: Option<String>,
	},
	/// Удалить службу с сохранением данных
	Uninstall,
}

fn install(action: &str, version: Option<String>, interactive: bool) -> Result<()> {
	let mut command = std::process::Command::new("/bin/sh");
	command.args(["-c", include_str!("../install.sh"), "sitta", action]);
	if interactive {
		tui::require_terminal()?;
		// Мастер запускается из уже работающего бинарника до установки скачанного выпуска.
		command
			.arg("--setup")
			.arg(format!("/proc/{}/exe", std::process::id()));
	}
	if let Some(version) = version {
		command.args(["--version", &version]);
	}
	let status = command
		.status()
		.context("Не удалось запустить установщик")?;
	ensure!(
		status.success(),
		"Установщик завершился с ошибкой ({status})"
	);
	Ok(())
}

struct App {
	public_url: String,
	auth: auth::Auth,
	store: Arc<storage::Store>,
	upload_hashes: registry::UploadHashes,
	writes: Arc<RwLock<()>>,
}

#[tokio::main]
async fn main() -> Result<()> {
	tracing_subscriber::fmt()
		.with_target(false)
		.with_ansi(false)
		.init();
	let cli = Cli::parse();
	match cli.command {
		Command::Tui | Command::Setup => {
			ensure!(
				cli.listen.is_none() && cli.public_url.is_none(),
				"Адреса сервера задаются в мастере"
			);
			let setup = matches!(cli.command, Command::Setup);
			ensure!(
				!setup || cli.storage_path.is_none(),
				"Путь хранилища задаётся в мастере"
			);
			return tui::run(cli.config, cli.storage_path, setup);
		}
		Command::Doctor => {
			let path = cli.config.or_else(tui::installed_config);
			return tui::service::doctor(
				path.as_deref(),
				cli.listen,
				cli.public_url,
				cli.storage_path,
			)
			.await;
		}
		Command::Install {
			version,
			interactive,
		} => {
			if interactive {
				ensure!(
					cli.config.is_none()
						&& cli.storage_path.is_none()
						&& cli.listen.is_none()
						&& cli.public_url.is_none(),
					"Интерактивная установка использует /etc/sitta/config.yaml"
				);
			}
			return install("install", version, interactive);
		}
		Command::Update { version } => return install("update", version, false),
		Command::Uninstall => return install("uninstall", None, false),
		Command::Manage(action) => {
			return action
				.request(&config::client_dir(
					cli.config.as_deref(),
					cli.storage_path,
				)?)
				.await;
		}
		Command::Serve | Command::Check => (),
	}
	let config = Config::load(
		cli.config.as_deref(),
		cli.listen,
		cli.public_url,
		cli.storage_path,
	)?;
	if matches!(cli.command, Command::Check) {
		println!("Настройки корректны");
		return Ok(());
	}
	let listener = TcpListener::bind(config.listen)
		.await
		.context("Не удалось открыть порт")?;
	let app = Arc::new(App {
		auth: auth::Auth::new(&config.public_url, config.users)?,
		public_url: config.public_url,
		store: Arc::new(storage::Store::open(&config.storage_path)?),
		upload_hashes: registry::UploadHashes::new(),
		writes: Arc::new(RwLock::new(())),
	});
	let stop = CancellationToken::new();
	let manager = Arc::new(
		management::Manager::new(
			app.store.clone(),
			config.registries,
			config.gc,
			app.writes.clone(),
			stop.clone(),
		)
		.await?,
	);
	let socket = control::Socket::bind(&config.storage_path)?;
	let mut term = signal::unix::signal(signal::unix::SignalKind::terminate())?;
	info!(listen = %listener.local_addr()?,version=env!("CARGO_PKG_VERSION"), "Реестр запущен");
	let scheduler = manager.clone();
	tokio::spawn(async move {
		scheduler.schedule().await;
	});
	if let Some(tg) = config.telegram {
		tokio::spawn(telegram::run(tg, manager.clone()));
	}
	let mut local = tokio::spawn(socket.serve(manager.clone(), stop.clone()));
	let listener = listener.tap_io(|stream| {
		if let Err(err) = stream.set_nodelay(true) {
			warn!(error = %err, "Не удалось включить TCP_NODELAY");
		}
	});
	let mut server = tokio::spawn(
		axum::serve(listener, registry::router(app, config.registries))
			.with_graceful_shutdown(stop.clone().cancelled_owned())
			.into_future(),
	);
	let result = tokio::select! {
		_ = signal::ctrl_c()=>Ok(()),
		_ = term.recv()=>Ok(()),
		r = &mut local=>r?,
		r = &mut server=>r?.map_err(anyhow::Error::from),
	};
	info!("Завершение работы");
	stop.cancel();
	if !server.is_finished() {
		server.await??;
	}
	if !local.is_finished() {
		local.await??;
	}
	manager.drain().await;
	result
}
