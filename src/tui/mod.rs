mod registry;
pub(crate) mod service;
mod setup;

use crate::{config, control::Action};
use anyhow::{Context, Result, ensure};
use crossterm::{
	event::{
		self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
		KeyModifiers,
	},
	execute,
};
use futures_util::FutureExt;
use ratatui::{
	Frame,
	layout::{Constraint::*, Layout, Rect},
	style::{Color::*, Stylize},
	text::Line,
	widgets::{Block, List, ListState, Padding, Paragraph, Wrap},
};
use std::{
	io::{self, IsTerminal},
	path::PathBuf,
	time::Duration,
};
use tokio_util::task::AbortOnDropHandle;

const CONFIG: &str = "/etc/sitta/config.yaml";

pub fn installed_config() -> Option<PathBuf> {
	let path = PathBuf::from(CONFIG);
	path.exists().then_some(path)
}

#[derive(Clone, Copy)]
enum Entry {
	Registry(registry::Page),
	Setup(setup::Step),
	Service(service::Page),
}

use registry::Page::*;
use service::Page::*;
use setup::Step::*;

type MenuItem = (&'static str, Entry, &'static str);

const MENU: &[MenuItem] = &[
	(
		"Обзор",
		Entry::Registry(Overview),
		"Версия, время работы, доступность записи и последняя операция.",
	),
	(
		"Репозитории",
		Entry::Registry(Repositories),
		"Образы OCI, поиск по именам, размеры слоёв, теги и digest.",
	),
	(
		"Файлы Generic",
		Entry::Registry(Files),
		"Папки и файлы, поиск в текущей папке, размеры и SHA-256.",
	),
	(
		"Maven / Gradle",
		Entry::Registry(Maven),
		"Релизы и снапшоты, поиск в текущей папке, размеры файлов и SHA-256.",
	),
	(
		"npm",
		Entry::Registry(Npm),
		"Пакеты npm, версии, размеры архивов и SHA-256.",
	),
	(
		"PyPI",
		Entry::Registry(Pypi),
		"Пакеты Python, версии, размеры файлов и SHA-256.",
	),
	(
		"Хранилище",
		Entry::Registry(Storage),
		"Заполнение тома и объём уникальных объектов реестра.",
	),
	(
		"Очистка",
		Entry::Registry(Gc),
		"Расчёт объёма, запуск очистки и история операций.",
	),
	(
		"Мастер настройки",
		Entry::Setup(Server),
		"Адреса сервера, каталог данных, выбор реестров и остальные параметры YAML.",
	),
	(
		"Пользователи",
		Entry::Setup(Users),
		"Учётные записи, роли и пароли.",
	),
	(
		"Расписание GC",
		Entry::Setup(Schedule),
		"Автоматическая очистка и время защиты объектов.",
	),
	(
		"Telegram",
		Entry::Setup(Telegram),
		"Бот, получатель, прокси и пробное сообщение.",
	),
	(
		"Служба",
		Entry::Service(Service),
		"Управление установленной службой systemd или OpenRC.",
	),
	(
		"Журнал",
		Entry::Service(Journal),
		"Последние события службы.",
	),
	(
		"Диагностика",
		Entry::Service(Doctor),
		"Проверка настроек и доступности реестра.",
	),
];

fn menu_items(active: Option<config::Registries>) -> Vec<MenuItem> {
	MENU.iter()
		.copied()
		.filter(|(_, entry, _)| match entry {
			Entry::Registry(Repositories) => active.is_some_and(|r| r.oci),
			Entry::Registry(Files) => active.is_some_and(|r| r.generic),
			Entry::Registry(Maven) => active.is_some_and(|r| r.maven),
			Entry::Registry(Npm) => active.is_some_and(|r| r.npm),
			Entry::Registry(Pypi) => active.is_some_and(|r| r.pypi),
			_ => true,
		})
		.collect()
}

enum Screen {
	Menu,
	Registry(Box<registry::Registry>),
	Setup(Box<setup::Form>),
	Service(service::Service),
}

struct App {
	config: PathBuf,
	storage: Option<PathBuf>,
	standalone: bool,
	screen: Screen,
	menu: Vec<MenuItem>,
	pending: Option<AbortOnDropHandle<Result<config::Registries>>>,
	selected: usize,
	message: Option<(String, bool)>,
	update: bool,
}

impl App {
	fn new(config: Option<PathBuf>, storage: Option<PathBuf>, standalone: bool) -> Result<Self> {
		let config = config.unwrap_or_else(|| CONFIG.into());
		let screen = if standalone {
			Screen::Setup(Box::new(setup::Form::open(&config, Server, true)?))
		} else {
			Screen::Menu
		};
		let mut app = Self {
			config,
			storage,
			standalone,
			screen,
			menu: menu_items(None),
			pending: None,
			selected: 0,
			message: None,
			update: false,
		};
		if !standalone {
			app.refresh_menu();
		}
		Ok(app)
	}

	fn client_dir(&self) -> Result<PathBuf> {
		let path = (self.config.try_exists()? || self.config != std::path::Path::new(CONFIG))
			.then_some(self.config.as_path());
		config::client_dir(path, self.storage.clone())
	}

	fn refresh_menu(&mut self) {
		let dir = self.client_dir();
		self.pending = Some(AbortOnDropHandle::new(tokio::spawn(async move {
			let dir = dir?;
			let status = tokio::time::timeout(Duration::from_secs(5), Action::Status.query(&dir))
				.await
				.context("Сервер не ответил за 5 секунд")??;
			serde_json::from_value(status["registries"].clone())
				.context("Сервер не вернул список реестров")
		})));
	}

	fn poll_menu(&mut self) -> bool {
		let Some(result) = self.pending.as_mut().and_then(|task| task.now_or_never()) else {
			return false;
		};
		self.pending = None;
		let selected = self.menu[self.selected].0;
		let active = result.context("Запрос прерван").and_then(|r| r);
		if let Err(err) = &active
			&& self.message.is_none()
		{
			self.message = Some((
				format!("Не удалось получить список реестров. {err:#}"),
				true,
			));
		}
		self.menu = menu_items(active.ok());
		self.selected = self
			.menu
			.iter()
			.position(|item| item.0 == selected)
			.unwrap_or(0);
		true
	}

	fn open(&self) -> Result<Screen> {
		Ok(match self.menu[self.selected].1 {
			Entry::Registry(page) => {
				Screen::Registry(Box::new(registry::Registry::new(self.client_dir()?, page)))
			}
			Entry::Setup(step) => {
				Screen::Setup(Box::new(setup::Form::open(&self.config, step, false)?))
			}
			Entry::Service(page) => Screen::Service(service::Service::new(
				self.config.clone(),
				self.storage.clone(),
				page,
			)),
		})
	}

	fn menu(&self, frame: &mut Frame, area: Rect) {
		let [left, right] = Layout::horizontal([Length(24), Min(1)]).areas(area);
		let menu = List::new(self.menu.iter().map(|(title, ..)| *title))
			.block(Block::bordered().title(" Управление ").cyan())
			.highlight_style((Black, Cyan))
			.highlight_symbol(" › ");
		frame.render_stateful_widget(
			menu,
			left,
			&mut ListState::default().with_selected(Some(self.selected)),
		);
		let (title, entry, hint) = self.menu[self.selected];
		let section = match entry {
			Entry::Registry(_) => "Реестр",
			Entry::Setup(_) => "Конфигурация",
			Entry::Service(_) => "Система",
		};
		let mut lines = vec![
			Line::raw(""),
			Line::from(title.bold().cyan()),
			Line::raw(hint),
			Line::raw(""),
		];
		if let Some((text, error)) = &self.message {
			if !error {
				lines.clear();
			}
			lines.extend(
				text.lines()
					.map(|line| Line::from(line.fg(if *error { Red } else { Green }))),
			);
		} else {
			lines.push("Файл настроек".dark_gray().into());
			lines.push(self.config.to_string_lossy().to_string().into());
			if let Some(storage) = &self.storage {
				lines.push(format!("Сокет в {}", storage.display()).yellow().into());
			}
		}
		frame.render_widget(
			Paragraph::new(lines).wrap(Wrap { trim: false }).block(
				Block::bordered()
					.title(format!(" {section} "))
					.padding(Padding::horizontal(1)),
			),
			right,
		);
	}

	fn draw(&self, frame: &mut Frame) {
		let area = frame.area();
		if small(area) {
			frame.render_widget(
				Paragraph::new("Нужен терминал от 64 × 16. Ctrl+C — выход.")
					.wrap(Wrap { trim: true }),
				area,
			);
			return;
		}
		let [header, body, footer] = Layout::vertical([Length(1), Min(1), Length(1)]).areas(area);
		frame.render_widget(
			Line::from(vec![
				format!(" Sitta {} ", env!("CARGO_PKG_VERSION"))
					.black()
					.on_cyan()
					.bold(),
				format!("  {}", self.config.display()).dark_gray(),
			]),
			header,
		);
		let help = match &self.screen {
			Screen::Menu => {
				self.menu(frame, body);
				" ↑↓ Выбор   Enter Открыть   r Обновить   q Выход"
			}
			Screen::Registry(view) => {
				view.draw(frame, body);
				view.help()
			}
			Screen::Service(view) => {
				view.draw(frame, body);
				view.help()
			}
			Screen::Setup(view) => {
				view.draw(frame, body);
				view.help()
			}
		};
		frame.render_widget(Line::raw(help).cyan(), footer);
	}

	fn poll(&mut self) -> bool {
		match &mut self.screen {
			Screen::Menu => self.poll_menu(),
			Screen::Registry(view) => view.poll(),
			Screen::Service(view) => view.poll(),
			Screen::Setup(view) => view.poll(),
		}
	}

	fn key(&mut self, key: KeyEvent) -> bool {
		use KeyCode::*;
		match &mut self.screen {
			Screen::Menu => {
				self.message = None;
				match key.code {
					Esc | Char('q') => return true,
					Up => self.selected = (self.selected + self.menu.len() - 1) % self.menu.len(),
					Down => self.selected = (self.selected + 1) % self.menu.len(),
					Home => self.selected = 0,
					End => self.selected = self.menu.len() - 1,
					Char('r') => self.refresh_menu(),
					Enter => match self.open() {
						Ok(screen) => {
							self.pending = None;
							self.screen = screen;
						}
						Err(err) => self.message = Some((format!("{err:#}"), true)),
					},
					_ => (),
				}
				return false;
			}
			Screen::Setup(view) => {
				match view.key(key) {
					setup::Outcome::Stay => return false,
					setup::Outcome::Back => (),
					setup::Outcome::Saved(message) => self.message = Some((message, false)),
				}
				if self.standalone {
					return true;
				}
			}
			Screen::Registry(view) => {
				if view.key(key) || !matches!(key.code, Esc | Char('q')) {
					return false;
				}
			}
			Screen::Service(view) => {
				let handled = view.key(key);
				if view.take_update() {
					self.update = true;
					return true;
				}
				if handled || !matches!(key.code, Esc | Char('q')) {
					return false;
				}
			}
		}
		self.screen = Screen::Menu;
		self.refresh_menu();
		false
	}

	fn events(&mut self, terminal: &mut ratatui::DefaultTerminal) -> Result<()> {
		let mut redraw = true;
		let mut compact = false;
		loop {
			if self.poll() || redraw {
				terminal.draw(|frame| {
					compact = small(frame.area());
					self.draw(frame);
				})?;
				redraw = false;
			}
			if !event::poll(Duration::from_millis(100))? {
				continue;
			}
			match event::read()? {
				Event::Key(key) if key.kind != KeyEventKind::Release => {
					if key.modifiers.contains(KeyModifiers::CONTROL)
						&& key.code == KeyCode::Char('c')
						|| !compact && self.key(key)
					{
						return Ok(());
					}
				}
				Event::Paste(text) if !compact => match &mut self.screen {
					Screen::Setup(form) => form.paste(&text),
					Screen::Registry(view) => view.paste(&text),
					_ => (),
				},
				Event::Resize(..) => (),
				_ => continue,
			}
			redraw = true;
		}
	}
}

fn small(area: Rect) -> bool {
	area.width < 64 || area.height < 16
}

pub fn require_terminal() -> Result<()> {
	ensure!(
		io::stdin().is_terminal() && io::stdout().is_terminal(),
		"Для интерактивного режима нужен терминал на вводе и выводе"
	);
	Ok(())
}

pub fn run(config: Option<PathBuf>, storage: Option<PathBuf>, standalone: bool) -> Result<()> {
	require_terminal()?;
	let mut app = App::new(config, storage, standalone)?;
	let result = (|| -> Result<()> {
		let mut terminal = ratatui::try_init()?;
		execute!(io::stdout(), EnableBracketedPaste)?;
		app.events(&mut terminal)
	})();
	let _ = execute!(io::stdout(), DisableBracketedPaste);
	ratatui::restore();
	result?;
	if app.update {
		return crate::install("update", None, false);
	}
	if standalone {
		let Some((message, _)) = app.message else {
			anyhow::bail!("Настройка отменена")
		};
		println!("{message}");
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::{
		io::{AsyncReadExt, AsyncWriteExt},
		net::UnixListener,
		time::timeout,
	};

	#[tokio::test]
	async fn setup_saves_all_registries_at_minimum_size() -> Result<()> {
		use ratatui::{Terminal, backend::TestBackend};

		let tmp = tempfile::tempdir()?;
		let file = tmp.path().join("config.yaml");
		let mut app = App::new(Some(file.clone()), None, true)?;
		let mut terminal = Terminal::new(TestBackend::new(64, 16))?;
		for _ in 0..3 {
			assert!(!app.key(KeyCode::Down.into()));
		}
		for key in ["oci", "generic", "maven", "npm", "pypi"] {
			if key == "oci" {
				assert!(!app.key(KeyCode::Char(' ').into()));
			}
			assert!(!app.key(KeyCode::Char(' ').into()));
			terminal.draw(|frame| app.draw(frame))?;
			let screen = terminal.backend().to_string();
			assert!(screen.contains(&format!("registries.{key}")), "{screen}");
			assert!(!app.key(KeyCode::Down.into()));
		}
		assert!(!app.key(KeyCode::Char('s').into()));
		assert!(!app.key(KeyCode::Enter.into()));
		assert!(app.key(KeyCode::Char('y').into()));
		let active = config::Config::load(Some(&file), None, None, None)?.registries;
		assert!(active.oci && active.generic && active.maven && active.npm && active.pypi);
		let (message, error) = app.message.unwrap();
		assert!(!error);
		for fragment in [
			"docker login",
			"/generic/",
			"/maven/releases/",
			"/maven/snapshots/",
			"/npm/",
			"/pypi/simple/",
			"/pypi/upload/",
		] {
			assert!(message.contains(fragment), "{message}");
		}
		let mut app = App::new(Some(file), None, false)?;
		app.selected = app
			.menu
			.iter()
			.position(|(_, entry, _)| matches!(entry, Entry::Setup(Server)))
			.unwrap();
		for key in [
			KeyCode::Enter,
			KeyCode::Char('s'),
			KeyCode::Enter,
			KeyCode::Char('y'),
		] {
			assert!(!app.key(key.into()));
		}
		terminal.draw(|frame| app.draw(frame))?;
		let screen = terminal.backend().to_string();
		for path in [
			"/v2/",
			"/generic/",
			"/maven/releases/",
			"/maven/snapshots/",
			"/npm/",
			"/pypi/simple/",
			"/pypi/upload/",
		] {
			assert!(screen.contains(path), "{screen}");
		}
		Ok(())
	}

	#[tokio::test]
	async fn menu_follows_running_server_and_still_offers_setup_when_offline() -> Result<()> {
		let tmp = tempfile::tempdir()?;
		let file = tmp.path().join("config.yaml");
		std::fs::write(&file, "registries: {oci: true, generic: false}")?;
		let listener = UnixListener::bind(tmp.path().join("sitta.sock"))?;
		let mut app = App::new(Some(file), Some(tmp.path().into()), false)?;
		for (oci, generic, maven, npm, pypi) in [
			(false, true, false, false, false),
			(true, false, false, false, false),
			(false, false, true, false, false),
			(false, false, false, true, false),
			(false, false, false, false, true),
			(true, true, true, true, true),
			(false, false, false, false, false),
		] {
			let (mut stream, _) = timeout(Duration::from_secs(3), listener.accept()).await??;
			let mut raw = Vec::new();
			stream.read_to_end(&mut raw).await?;
			assert!(matches!(
				serde_json::from_slice::<Action>(&raw)?,
				Action::Status
			));
			let reply = serde_json::json!({"Ok":{"registries":{"oci":oci,"generic":generic,"maven":maven,"npm":npm,"pypi":pypi}}});
			stream.write_all(reply.to_string().as_bytes()).await?;
			stream.shutdown().await?;
			timeout(Duration::from_secs(3), async {
				while !app.poll() {
					tokio::task::yield_now().await;
				}
			})
			.await?;
			assert!(app.message.is_none());
			let has = |page| {
				app.menu
					.iter()
					.any(|item| matches!(item.1, Entry::Registry(p) if p == page))
			};
			assert_eq!(has(Repositories), oci);
			assert_eq!(has(Files), generic);
			assert_eq!(has(Maven), maven);
			assert_eq!(has(Npm), npm);
			assert_eq!(has(Pypi), pypi);
			assert!(has(Overview) && has(Storage) && has(Gc));
			app.key(KeyCode::Char('r').into());
		}
		drop(listener);
		timeout(Duration::from_secs(3), async {
			while !app.poll() {
				tokio::task::yield_now().await;
			}
		})
		.await?;
		assert!(matches!(app.message, Some((_, true))));
		assert!(
			app.menu
				.iter()
				.any(|item| matches!(item.1, Entry::Setup(Server)))
		);
		Ok(())
	}
}
