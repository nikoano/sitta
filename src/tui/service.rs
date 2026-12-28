use super::CONFIG;
use crate::{
	config::{self, Config},
	control::Action,
};
use anyhow::{Context, Result, ensure};
use crossterm::event::{KeyCode, KeyEvent};
use futures_util::FutureExt;
use ratatui::{
	Frame,
	layout::Rect,
	style::{Color, Stylize},
	text::Line,
	widgets::{Block, Padding, Paragraph, Wrap},
};
use std::{
	fs::OpenOptions,
	io::{Read, Seek, SeekFrom},
	net::SocketAddr,
	os::unix::fs::OpenOptionsExt,
	path::{Path, PathBuf},
	process::{Output, Stdio},
	time::Duration,
};
use tokio::{process::Command, task::JoinHandle, time::timeout};

fn clean(text: &str) -> String {
	text.chars().filter(|ch| !ch.is_control()).collect()
}

async fn probe(action: Action, dir: &Path) -> Result<()> {
	timeout(Duration::from_secs(5), action.query(dir))
		.await
		.context("Сервер не ответил за 5 секунд")??;
	Ok(())
}

async fn diagnostics(
	config: Option<&Path>,
	listen: Option<SocketAddr>,
	public_url: Option<String>,
	storage_path: Option<PathBuf>,
) -> Vec<(bool, String)> {
	let (check, dir) = match Config::load(config, listen, public_url, storage_path.clone()) {
		Ok(valid) => (Ok(()), Some(valid.storage_path)),
		Err(error) => (Err(error), config::client_dir(config, storage_path).ok()),
	};
	let (health, ready) = match dir {
		Some(dir) => tokio::join!(probe(Action::Health, &dir), probe(Action::Ready, &dir)),
		None => {
			let missing = || anyhow::anyhow!("Не определён путь к сокету");
			(Err(missing()), Err(missing()))
		}
	};
	[
		("check   Конфигурация", check),
		("health  Связь с реестром", health),
		("ready   SQLite и каталоги данных", ready),
	]
	.into_iter()
	.map(|(name, result)| match result {
		Ok(()) => (true, format!("✓ {name}")),
		Err(err) => (false, format!("✗ {name} — {}", clean(&err.to_string()))),
	})
	.collect()
}

pub async fn doctor(
	config: Option<&Path>,
	listen: Option<SocketAddr>,
	public_url: Option<String>,
	storage_path: Option<PathBuf>,
) -> Result<()> {
	let checks = diagnostics(config, listen, public_url, storage_path).await;
	for (_, text) in &checks {
		println!("{text}");
	}
	ensure!(checks.iter().all(|(ok, _)| *ok), "Не все проверки пройдены");
	Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
	Service,
	Journal,
	Doctor,
}

#[derive(Clone, Copy)]
enum Init {
	Systemd,
	OpenRc,
}

const ACTIONS: [(&str, &str); 4] = [
	("start", "Запустить"),
	("restart", "Перезапустить"),
	("stop", "Остановить"),
	("update", "Обновить Sitta"),
];

async fn run(program: &str, args: &[&str]) -> Result<Output> {
	let mut command = Command::new(program);
	command
		.args(args)
		.env_clear()
		.env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
		.stdin(Stdio::null())
		.kill_on_drop(true);
	timeout(Duration::from_secs(120), command.output())
		.await
		.context("Время ожидания истекло. Состояние службы неизвестно.")?
		.with_context(|| format!("Не удалось запустить {program}"))
}

fn command_error(output: &Output) -> anyhow::Error {
	anyhow::anyhow!(
		"Ошибка команды ({}). {}",
		output.status,
		clean(&String::from_utf8_lossy(&output.stderr)).trim()
	)
}

fn success(output: Output) -> Result<Vec<u8>> {
	if output.status.success() {
		Ok(output.stdout)
	} else {
		Err(command_error(&output))
	}
}

impl Init {
	fn detect(config: &Path, storage: Option<&Path>) -> Result<Self> {
		ensure!(
			config == Path::new(CONFIG)
				&& storage.is_none()
				&& std::env::var_os("SITTA_STORAGE_PATH").is_none(),
			"Управление службой доступно для /etc/sitta/config.yaml без переопределения каталога данных."
		);
		let (init, unit) = if Path::new("/run/systemd/system").is_dir() {
			(Self::Systemd, "/etc/systemd/system/sitta.service")
		} else {
			(Self::OpenRc, "/etc/init.d/sitta")
		};
		ensure!(
			Path::new("/etc/sitta/.release").is_file() && Path::new(unit).is_file(),
			"Установленная служба Sitta не найдена."
		);
		Ok(init)
	}

	async fn control(self, action: &str) -> Result<Output> {
		match self {
			Self::Systemd => {
				run("systemctl", &[action, "sitta.service", "--no-ask-password"]).await
			}
			Self::OpenRc => run("rc-service", &["sitta", action]).await,
		}
	}

	async fn status(self, action: Option<&str>) -> Result<Line<'static>> {
		if let Some(action) = action {
			ensure!(
				nix::unistd::geteuid().is_root(),
				"Для управления службой нужны права root."
			);
			success(self.control(action).await?)?;
		}
		let (name, check) = match self {
			Self::Systemd => ("systemd", "is-active"),
			Self::OpenRc => ("OpenRC", "status"),
		};
		let output = self.control(check).await?;
		let (text, color) = match output.status.code() {
			Some(0) => ("запущена", Color::Green),
			Some(3) if output.stdout.starts_with(b"failed") => ("ошибка", Color::Red),
			Some(3 | 16 | 32) => ("неактивна", Color::Yellow),
			_ => return Err(command_error(&output)),
		};
		Ok(Line::from(format!("Sitta · {name} · {text}")).fg(color))
	}

	async fn journal(self) -> Result<Vec<Line<'static>>> {
		let bytes = match self {
			Self::Systemd => success(
				run(
					"journalctl",
					&["-u", "sitta.service", "-n", "100", "--no-pager", "-q"],
				)
				.await?,
			)?,
			Self::OpenRc => openrc_log(Path::new("/var/log/sitta.log"))?,
		};
		let mut lines: Vec<_> = String::from_utf8_lossy(&bytes)
			.lines()
			.rev()
			.take(100)
			.map(|s| Line::from(clean(s)))
			.collect();
		if lines.is_empty() {
			lines.push(Line::from("Нет доступных записей."));
		}
		Ok(lines)
	}
}

fn openrc_log(path: &Path) -> Result<Vec<u8>> {
	let mut file = OpenOptions::new()
		.read(true)
		.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
		.open(path)
		.context("Не удалось открыть журнал OpenRC")?;
	let info = file.metadata()?;
	ensure!(info.is_file(), "Журнал должен быть обычным файлом");
	const LIMIT: u64 = 128 * 1024;
	file.seek(SeekFrom::Start(info.len().saturating_sub(LIMIT)))?;
	let mut bytes = vec![];
	file.take(LIMIT).read_to_end(&mut bytes)?;
	Ok(bytes)
}

type Rows = Vec<Line<'static>>;

pub(super) struct Service {
	config: PathBuf,
	storage: Option<PathBuf>,
	page: Page,
	pending: Option<JoinHandle<Result<Rows>>>,
	rows: Rows,
	cursor: usize,
	confirming: bool,
	can_control: bool,
	update: bool,
}

impl Service {
	pub(super) fn new(config: PathBuf, storage_path: Option<PathBuf>, page: Page) -> Self {
		let mut service = Self {
			config,
			storage: storage_path,
			page,
			pending: None,
			rows: vec![],
			cursor: 0,
			confirming: false,
			can_control: false,
			update: false,
		};
		service.refresh(None);
		service
	}

	fn refresh(&mut self, action: Option<&'static str>) {
		if self.pending.is_some() {
			return;
		}
		self.cursor = 0;
		let config = self.config.clone();
		let storage = self.storage.clone();
		let page = self.page;
		self.can_control = false;
		self.pending = Some(tokio::spawn(async move {
			if page == Page::Doctor {
				let path = (config.try_exists()? || config != Path::new(CONFIG))
					.then_some(config.as_path());
				return Ok(diagnostics(path, None, None, storage)
					.await
					.into_iter()
					.map(|(ok, text)| {
						Line::from(text).fg(if ok { Color::Green } else { Color::Red })
					})
					.collect());
			}
			let init = Init::detect(&config, storage.as_deref())?;
			if page == Page::Journal {
				init.journal().await
			} else {
				Ok(vec![init.status(action).await?])
			}
		}));
	}

	pub(super) fn poll(&mut self) -> bool {
		let Some(result) = self.pending.as_mut().and_then(|task| task.now_or_never()) else {
			return false;
		};
		let result = result.context("Запрос прерван").and_then(|r| r);
		self.pending = None;
		self.can_control =
			self.page == Page::Service && result.is_ok() && nix::unistd::geteuid().is_root();
		self.rows = result.unwrap_or_else(|e| vec![Line::from(clean(&format!("{e:#}"))).red()]);
		true
	}

	pub(super) fn take_update(&mut self) -> bool {
		std::mem::take(&mut self.update)
	}

	pub(super) fn key(&mut self, key: KeyEvent) -> bool {
		if self.confirming {
			match key.code {
				KeyCode::Char('y' | 'Y' | 'д' | 'Д') => match ACTIONS[self.cursor].0 {
					"update" => self.update = true,
					action => self.refresh(Some(action)),
				},
				KeyCode::Esc | KeyCode::Char('n' | 'N' | 'н' | 'Н' | 'q') => (),
				_ => return true,
			}
			self.confirming = false;
			return true;
		}
		if self.pending.is_some() {
			return !matches!(key.code, KeyCode::Esc | KeyCode::Char('q'));
		}
		let count = if self.can_control {
			ACTIONS.len()
		} else if self.page == Page::Journal {
			self.rows.len()
		} else {
			0
		};
		match key.code {
			KeyCode::Char('r') => self.refresh(None),
			KeyCode::Up if count > 0 => self.cursor = self.cursor.saturating_sub(1),
			KeyCode::Down if count > 0 => self.cursor = (self.cursor + 1).min(count - 1),
			KeyCode::PageUp if count > 0 => self.cursor = self.cursor.saturating_sub(10),
			KeyCode::PageDown if count > 0 => self.cursor = (self.cursor + 10).min(count - 1),
			KeyCode::Home if count > 0 => self.cursor = 0,
			KeyCode::End if count > 0 => self.cursor = count - 1,
			KeyCode::Enter if self.can_control => self.confirming = true,
			_ => return false,
		}
		true
	}

	pub(super) fn help(&self) -> &'static str {
		if self.confirming {
			"y/д Подтвердить  Esc Отмена"
		} else if self.pending.is_some() {
			"Esc Назад"
		} else if self.can_control {
			"↑↓ Выбор  Enter Действие  r Обновить  Esc Назад"
		} else if self.page == Page::Journal {
			"↑↓ Прокрутка  r Обновить  Esc Назад"
		} else {
			"r Обновить  Esc Назад"
		}
	}

	pub(super) fn draw(&self, frame: &mut Frame, area: Rect) {
		let title = match self.page {
			Page::Service => " Служба ",
			Page::Journal => " Журнал · новые записи сверху ",
			Page::Doctor => " Диагностика ",
		};
		let block = Block::bordered()
			.border_style(Color::Cyan)
			.title(title)
			.padding(Padding::horizontal(1));
		let mut lines = if self.pending.is_some() {
			vec![Line::from("Выполняется запрос…").yellow()]
		} else if self.page == Page::Journal {
			self.rows
				.iter()
				.skip(self.cursor)
				.take(area.height.into())
				.cloned()
				.collect()
		} else {
			self.rows.clone()
		};
		if self.page == Page::Service && self.pending.is_none() {
			lines.push(Line::default());
			if self.can_control {
				for (i, (_, name)) in ACTIONS.iter().enumerate() {
					lines.push(if i == self.cursor {
						Line::from(format!("› {name}")).cyan().bold()
					} else {
						Line::from(format!("  {name}"))
					});
				}
				lines.push(Line::default());
				if self.confirming && ACTIONS[self.cursor].0 == "update" {
					lines.push(
						Line::from("Обновить Sitta до последнего выпуска?")
							.yellow()
							.bold(),
					);
					lines.push(Line::from(
						"TUI закроется, в терминале запустится sitta update.",
					));
					lines.push(Line::from("Если служба запущена, она перезапустится."));
				} else if self.confirming {
					lines.push(
						Line::from(format!("{} службу Sitta?", ACTIONS[self.cursor].1))
							.yellow()
							.bold(),
					);
				}
			} else if !nix::unistd::geteuid().is_root() {
				lines.push(Line::from("Для управления службой нужны права root.").yellow());
			}
		}
		frame.render_widget(
			Paragraph::new(lines)
				.block(block)
				.wrap(Wrap { trim: false }),
			area,
		);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::{fs, os::unix::fs::symlink};
	use tokio::{
		io::{AsyncReadExt, AsyncWriteExt},
		net::UnixListener,
	};

	#[tokio::test]
	async fn doctor_distinguishes_reachable_process_from_ready_storage() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let file = temp.path().join("config.yaml");
		fs::write(
			&file,
			"server: {public_url: https://test.example.org}\nauth: {users: [{name: ci, role: reader, password: fixture}]}",
		)?;
		let listener = UnixListener::bind(temp.path().join("sitta.sock"))?;
		let server = tokio::spawn(async move {
			for _ in 0..2 {
				let (mut stream, _) = listener.accept().await?;
				let mut request = String::new();
				stream.read_to_string(&mut request).await?;
				let reply = match request.trim() {
					r#""health""# => r#"{"Ok":{"healthy":true}}"#,
					r#""ready""# => r#"{"Err":"Хранилище недоступно"}"#,
					other => panic!("Неожиданный запрос {other}"),
				};
				stream.write_all(reply.as_bytes()).await?;
			}
			Ok::<_, anyhow::Error>(())
		});
		let checks = diagnostics(Some(&file), None, None, Some(temp.path().into())).await;
		assert!(checks[0].0 && checks[1].0);
		assert!(!checks[2].0 && checks[2].1.contains("Хранилище недоступно"));
		server.await??;
		Ok(())
	}

	#[tokio::test]
	async fn doctor_uses_local_checks_with_oci_disabled() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let file = temp.path().join("config.yaml");
		fs::write(
			&file,
			"server: {public_url: https://test.example.org}\nregistries: {oci: false, generic: true}\nauth: {users: [{name: ci, role: reader, password: fixture}]}",
		)?;
		let listener = UnixListener::bind(temp.path().join("sitta.sock"))?;
		let server = tokio::spawn(async move {
			for _ in 0..2 {
				let (mut stream, _) = listener.accept().await?;
				let mut request = String::new();
				stream.read_to_string(&mut request).await?;
				assert!(matches!(request.trim(), r#""health""# | r#""ready""#));
				stream.write_all(br#"{"Ok":{}}"#).await?;
			}
			Ok::<_, anyhow::Error>(())
		});
		doctor(Some(&file), None, None, Some(temp.path().into())).await?;
		server.await??;
		Ok(())
	}

	#[tokio::test]
	async fn doctor_rejects_bad_yaml_without_echoing_passwords_or_creating_data() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let config = temp.path().join("config.yaml");
		let storage = temp.path().join("data");
		fs::write(&config, "invalid: fixture-secret")?;
		let checks = diagnostics(Some(&config), None, None, Some(storage.clone())).await;
		assert!(
			checks
				.iter()
				.all(|(ok, text)| !ok && !text.contains("fixture-secret"))
		);
		assert!(
			doctor(Some(&config), None, None, Some(storage.clone()))
				.await
				.is_err()
		);
		assert!(!storage.exists());
		Ok(())
	}

	#[tokio::test]
	async fn service_confirmation_can_be_cancelled_and_cannot_target_another_instance() {
		use KeyCode::*;
		let config = PathBuf::from("dev-config.yaml");
		assert!(Init::detect(&config, None).is_err());
		assert!(
			Init::detect(
				Path::new("/etc/sitta/config.yaml"),
				Some(Path::new("other"))
			)
			.is_err()
		);
		let mut ui = Service::new(config, None, Page::Service);
		while !ui.poll() {
			tokio::task::yield_now().await;
		}
		assert!(!ui.can_control);
		assert!(!ui.key(End.into()));
		assert!(!ui.key(Enter.into()));
		assert!(!ui.key(Char('y').into()));
		assert!(!ui.take_update());
		ui.can_control = true;
		assert!(ui.key(Down.into()));
		assert!(ui.key(Enter.into()));
		assert!(ui.confirming && ui.pending.is_none());
		ui.key(Down.into());
		assert_eq!(ACTIONS[ui.cursor].0, "restart");
		assert!(ui.key(Esc.into()));
		assert!(!ui.confirming && ui.pending.is_none());
		assert!(!ui.key(Esc.into()));
	}

	#[test]
	fn update_requires_explicit_confirmation_and_is_taken_once() {
		use KeyCode::*;
		let mut ui = Service {
			config: CONFIG.into(),
			storage: None,
			page: Page::Service,
			pending: None,
			rows: vec![],
			cursor: 0,
			confirming: false,
			can_control: true,
			update: false,
		};
		ui.key(End.into());
		assert_eq!(ACTIONS[ui.cursor].0, "update");
		ui.key(Enter.into());
		assert!(!ui.take_update());
		ui.key(Esc.into());
		ui.key(Char('y').into());
		assert!(!ui.take_update());
		ui.key(Enter.into());
		ui.key(Char('д').into());
		assert!(ui.take_update());
		assert!(!ui.take_update());
		assert!(ui.pending.is_none());
	}

	#[test]
	fn openrc_journal_reads_only_tail_and_rejects_symlinks() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let path = temp.path().join("sitta.log");
		let link = temp.path().join("other.log");
		fs::write(&path, "x".repeat(200_000) + "\nlast")?;
		let bytes = openrc_log(&path)?;
		assert!(bytes.ends_with(b"\nlast") && bytes.len() < 200_000);
		symlink(&path, &link)?;
		assert!(openrc_log(&link).is_err());
		assert_eq!(clean("\x1balert\r\n"), "alert");
		Ok(())
	}
}
