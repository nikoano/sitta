use crate::control::{Action, CatalogPage, DeleteTarget, GcCommand, PAGE_SIZE};
use anyhow::{Context, Result, ensure};
use chrono::DateTime;
use chrono_tz::Europe::Moscow;
use crossterm::event::{KeyCode, KeyEvent};
use futures_util::FutureExt;
use ratatui::{
	Frame,
	layout::{Constraint::*, Layout, Rect},
	style::{Color::*, Stylize},
	text::Line,
	widgets::{Block, Gauge, Padding, Paragraph, Row, Table, Wrap},
};
use serde_json::Value;
use std::{mem, path::PathBuf};
use tokio_util::task::AbortOnDropHandle;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
	Overview,
	Repositories,
	Files,
	Maven,
	Npm,
	Pypi,
	Storage,
	Gc,
}

impl Page {
	fn is_tree(self) -> bool {
		matches!(self, Self::Files | Self::Maven | Self::Npm | Self::Pypi)
	}
}

enum Mode {
	Browse,
	Search(String),
	Confirm { dry_run: bool },
	Running,
	Preview,
	ConfirmDelete(Deletion),
	Deleting,
}

struct Deletion {
	target: DeleteTarget,
	revision: String,
	summary: String,
	pages: Vec<String>,
	offset: usize,
}

#[derive(Default)]
struct List {
	data: CatalogPage,
	cursors: Vec<String>,
	selected: usize,
	filter: String,
	by_value: bool,
	stale: bool,
}

impl List {
	fn current(&self) -> Option<&Value> {
		self.data.rows.get(self.selected)
	}
}

enum Reply {
	Disk { stats: Value, disk: Value },
	List(CatalogPage),
	Preview(Deletion),
	Completed,
}

pub(super) struct Registry {
	dir: PathBuf,
	page: Page,
	mode: Mode,
	pending: Option<AbortOnDropHandle<Result<Reply>>>,
	error: Option<String>,
	stats: Value,
	disk: Value,
	list: List,
	parents: Vec<List>,
}

impl Registry {
	pub(super) fn new(dir: PathBuf, page: Page) -> Self {
		let mut view = Self {
			dir,
			page,
			mode: Mode::Browse,
			pending: None,
			error: None,
			stats: Value::Null,
			disk: Value::Null,
			list: List::default(),
			parents: vec![],
		};
		view.refresh();
		view
	}

	fn repository(&self) -> Option<&str> {
		self.parents.last()?.current()?["name"].as_str()
	}

	fn directory(&self) -> String {
		self.parents
			.iter()
			.filter_map(List::current)
			.map(|row| text(&row["name"]))
			.collect::<Vec<_>>()
			.join("/")
	}

	fn delete_target(&self) -> Option<DeleteTarget> {
		let row = self.list.current()?;
		if self.page == Page::Repositories {
			return Some(match self.repository() {
				Some(repo) => DeleteTarget::Tag {
					repository: repo.to_owned(),
					tag: row["tag"].as_str()?.to_owned(),
				},
				None => DeleteTarget::Repository {
					repository: row["name"].as_str()?.to_owned(),
				},
			});
		}
		let directory = row["directory"].as_bool()?;
		let name = row["name"].as_str()?;
		let parent = self.directory();
		let path = if parent.is_empty() {
			name.to_owned()
		} else {
			format!("{parent}/{name}")
		};
		match self.page {
			Page::Files if directory => Some(DeleteTarget::Directory { path }),
			Page::Files => Some(DeleteTarget::File { path }),
			Page::Maven
				if directory && self.parents.len() >= 2
					|| crate::registry::maven::snapshot_build(&path).is_some() =>
			{
				Some(DeleteTarget::Maven { path })
			}
			Page::Npm | Page::Pypi if directory => {
				let scope = usize::from(self.page == Page::Npm && path.starts_with('@'));
				let (name, version) = match self.parents.len().checked_sub(scope)? {
					0 => (path, None),
					1 => (parent, Some(name.to_owned())),
					_ => return None,
				};
				Some(if self.page == Page::Npm {
					DeleteTarget::Npm { name, version }
				} else {
					DeleteTarget::Pypi { name, version }
				})
			}
			_ => None,
		}
	}

	fn delete(&mut self, target: DeleteTarget, revision: Option<String>) {
		let dry_run = revision.is_none();
		let selected_digest = self
			.list
			.current()
			.and_then(|row| row["digest"].as_str())
			.map(str::to_owned);
		self.mode = if dry_run {
			Mode::Preview
		} else {
			Mode::Deleting
		};
		let dir = self.dir.clone();
		self.pending = Some(AbortOnDropHandle::new(tokio::spawn(async move {
			let report = Action::Delete {
				target: target.clone(),
				dry_run,
				yes: !dry_run,
				revision,
			}
			.query(&dir)
			.await?;
			if !dry_run {
				return Ok(Reply::Completed);
			}
			ensure!(
				report["digest"].as_str() == selected_digest.as_deref(),
				"Объект изменился. Для обновления списка нужна клавиша r"
			);
			let name = report["target"]
				.as_str()
				.filter(|s| !s.is_empty())
				.context("Нет описания удаления")?;
			// Путь до 4096 байт должен быть виден целиком и в терминале 64 × 16.
			let pages = name
				.chars()
				.collect::<Vec<_>>()
				.chunks(160)
				.map(|p| p.iter().collect())
				.collect();
			Ok(Reply::Preview(Deletion {
				target,
				revision: report["revision"]
					.as_str()
					.context("Нет ревизии для удаления")?
					.to_owned(),
				summary: format!(
					"Тегов {} · файлов {} · {}",
					report["tags"],
					report["files"],
					bytes(&report["bytes"])
				),
				pages,
				offset: 0,
			}))
		})));
	}

	fn refresh(&mut self) {
		self.error = None;
		let dir = self.dir.clone();
		let page = self.page;
		let filter = self.list.filter.clone();
		let cursor = self.list.cursors.last().cloned();
		let catalog = match page {
			Page::Files => Action::Files {
				directory: self.directory(),
				filter,
				cursor,
			},
			Page::Maven => Action::Maven {
				directory: self.directory(),
				filter,
				cursor,
			},
			Page::Npm => Action::Npm {
				directory: self.directory(),
				filter,
				cursor,
			},
			Page::Pypi => Action::Pypi {
				directory: self.directory(),
				filter,
				cursor,
			},
			_ => Action::Catalog {
				repository: self.repository().map(String::from),
				filter,
				by_value: self.list.by_value,
				cursor,
			},
		};
		self.pending = Some(AbortOnDropHandle::new(tokio::spawn(async move {
			if matches!(page, Page::Overview | Page::Storage) {
				let stats = if page == Page::Overview {
					Action::Status.query(&dir).await?
				} else {
					Value::Null
				};
				return Ok(Reply::Disk {
					stats,
					disk: Action::Storage.query(&dir).await?,
				});
			}
			let data = if page == Page::Gc {
				let history = Action::Gc {
					dry_run: false,
					command: Some(GcCommand::History { limit: 100 }),
				}
				.query(&dir)
				.await?;
				CatalogPage {
					rows: serde_json::from_value(history)
						.context("Не удалось прочитать историю")?,
					next: None,
				}
			} else {
				serde_json::from_value(catalog.query(&dir).await?)
					.context("Не удалось прочитать список")?
			};
			Ok(Reply::List(data))
		})));
	}

	fn first_page(&mut self) {
		self.list.cursors.clear();
		self.list.selected = 0;
		self.refresh();
	}

	fn next_page(&mut self) {
		if let Some(cursor) = self.list.data.next.take() {
			self.list.cursors.push(cursor);
			self.list.selected = 0;
			self.refresh();
		}
	}

	fn previous_page(&mut self, last_row: bool) {
		if self.list.cursors.pop().is_some() {
			self.list.selected = if last_row { PAGE_SIZE - 1 } else { 0 };
			self.refresh();
		}
	}

	fn back(&mut self) -> bool {
		let Some(parent) = self.parents.pop() else {
			return false;
		};
		self.pending = None;
		self.error = None;
		self.list = parent;
		if self.list.stale {
			self.refresh();
		}
		true
	}

	fn run(&mut self, dry_run: bool) {
		self.mode = Mode::Running;
		let dir = self.dir.clone();
		self.pending = Some(AbortOnDropHandle::new(tokio::spawn(async move {
			Action::Gc {
				dry_run,
				command: None,
			}
			.query(&dir)
			.await?;
			Ok(Reply::Completed)
		})));
	}

	pub(super) fn poll(&mut self) -> bool {
		let Some(result) = self.pending.as_mut().and_then(|task| task.now_or_never()) else {
			return false;
		};
		self.pending = None;
		self.mode = Mode::Browse;
		match result.context("Запрос прерван").and_then(|r| r) {
			Ok(Reply::Disk { stats, disk }) => {
				self.stats = stats;
				self.disk = disk;
			}
			Ok(Reply::List(data)) => {
				if self.list.stale && data.rows.is_empty() {
					if !self.list.cursors.is_empty() {
						self.previous_page(true);
						return true;
					}
					if self.page.is_tree() && self.list.filter.is_empty() && self.back() {
						return true;
					}
				}
				self.list.stale = false;
				self.list.selected = if self.page == Page::Gc {
					0
				} else {
					self.list.selected.min(data.rows.len().saturating_sub(1))
				};
				self.list.data = data;
			}
			Ok(Reply::Preview(deletion)) => self.mode = Mode::ConfirmDelete(deletion),
			Ok(Reply::Completed) => {
				if self.page != Page::Gc {
					self.list.stale = true;
					for parent in &mut self.parents {
						parent.stale = true;
					}
				}
				self.refresh();
			}
			Err(err) => self.error = Some(format!("{err:#}")),
		}
		true
	}

	fn append_filter(&mut self, c: char) {
		let allowed = if self.page.is_tree() {
			!c.is_control()
		} else {
			c.is_ascii_graphic()
		};
		if allowed && self.list.filter.len() + c.len_utf8() <= 256 {
			self.list.filter.push(c);
		}
	}

	pub(super) fn paste(&mut self, text: &str) {
		if matches!(self.mode, Mode::Search(_)) {
			for c in text.chars() {
				self.append_filter(c);
			}
		}
	}

	pub(super) fn key(&mut self, key: KeyEvent) -> bool {
		use KeyCode::*;
		if let Mode::ConfirmDelete(plan) = &mut self.mode {
			match key.code {
				Char('y' | 'Y' | 'д' | 'Д') => {
					let target = plan.target.clone();
					let revision = plan.revision.clone();
					self.delete(target, Some(revision));
				}
				Left => plan.offset = plan.offset.saturating_sub(1),
				Right => plan.offset = (plan.offset + 1).min(plan.pages.len() - 1),
				Esc | Enter | Char('n' | 'N' | 'н' | 'Н' | 'q') => self.mode = Mode::Browse,
				_ => (),
			}
			return true;
		}
		match &self.mode {
			Mode::Search(original) => {
				match key.code {
					Enter => {
						let changed = *original != self.list.filter;
						self.mode = Mode::Browse;
						if changed {
							self.first_page();
						}
					}
					Esc => {
						self.list.filter.clone_from(original);
						self.mode = Mode::Browse;
					}
					Backspace => {
						self.list.filter.pop();
					}
					Char(c) => self.append_filter(c),
					_ => return true,
				}
				return true;
			}
			Mode::Confirm { dry_run } => {
				match key.code {
					Char('y' | 'Y' | 'д' | 'Д') => self.run(*dry_run),
					Esc | Char('n' | 'N' | 'н' | 'Н' | 'q') => self.mode = Mode::Browse,
					_ => (),
				}
				return true;
			}
			Mode::Preview => {
				if matches!(key.code, Esc | Char('q')) {
					self.pending = None;
					self.mode = Mode::Browse;
				}
				return true;
			}
			Mode::Deleting => return true,
			_ => (),
		}
		if matches!(key.code, Esc | Char('q')) {
			return self.back();
		}
		if self.pending.is_some() {
			return true;
		}
		if key.code == Char('r') {
			self.refresh();
			return true;
		}
		let catalog = self.page == Page::Repositories || self.page.is_tree();
		if catalog && key.code == Left {
			self.previous_page(false);
			return true;
		}
		if self.error.is_some() {
			return true;
		}
		let last = self.list.data.rows.len().saturating_sub(1);
		match key.code {
			Right if catalog => self.next_page(),
			Up | PageUp if catalog && self.list.selected == 0 => self.previous_page(true),
			Down | PageDown if catalog && self.list.selected == last => self.next_page(),
			Up => self.list.selected = self.list.selected.saturating_sub(1),
			Down => self.list.selected = (self.list.selected + 1).min(last),
			PageUp => self.list.selected = self.list.selected.saturating_sub(10),
			PageDown => self.list.selected = (self.list.selected + 10).min(last),
			Home => self.list.selected = 0,
			End => self.list.selected = last,
			Char('/') if catalog => self.mode = Mode::Search(self.list.filter.clone()),
			Delete if let Some(target) = self.delete_target() => self.delete(target, None),
			Char('s') if self.page == Page::Repositories => {
				self.list.by_value = !self.list.by_value;
				self.first_page();
			}
			Enter
				if self.list.current().is_some_and(|row| match self.page {
					Page::Repositories => self.parents.is_empty(),
					page if page.is_tree() => row["directory"] == true,
					_ => false,
				}) =>
			{
				self.parents.push(mem::take(&mut self.list));
				self.refresh();
			}
			Char(c @ ('d' | 'g')) if self.page == Page::Gc => {
				self.mode = Mode::Confirm { dry_run: c == 'd' };
			}
			_ => (),
		}
		true
	}

	pub(super) fn help(&self) -> &'static str {
		match self.mode {
			Mode::Search(_) => return "Enter Применить   Esc Отменить",
			Mode::Confirm { .. } => return "y/д Подтвердить   Esc Отменить",
			Mode::ConfirmDelete(ref plan) if plan.pages.len() > 1 => {
				return "←→ Путь   y/д Удалить   Esc или Enter Отменить";
			}
			Mode::ConfirmDelete(_) => return "y/д Удалить   Esc или Enter Отменить",
			Mode::Preview => return "Esc Отменить",
			Mode::Deleting => return "",
			_ => (),
		}
		if self.pending.is_some() {
			return "Esc Назад";
		}
		if self.error.is_none() {
			match self.page {
				Page::Repositories if self.parents.is_empty() => {
					return "↑↓ Выбор ←→ Стр. Enter Теги / Поиск s Сорт. Del Удалить r Esc";
				}
				Page::Repositories => {
					return "↑↓ Выбор ←→ Стр. / Поиск s Сорт. Del Удалить r Обновить Esc";
				}
				page if page.is_tree() && self.delete_target().is_some() => {
					return "↑↓ Выбор ←→ Стр. Enter Папка / Поиск Del Удалить r Обновить Esc";
				}
				page if page.is_tree() => {
					return "↑↓ Выбор ←→ Стр. Enter Папка / Поиск r Обновить Esc Назад";
				}
				Page::Gc => return "↑↓ Выбор  d Проверить  g Очистить  r Обновить  Esc Назад",
				_ => (),
			}
		}
		if self.error.is_some() && !self.list.cursors.is_empty() {
			return "← Предыдущая страница   r Повторить   Esc Назад";
		}
		"r Обновить   Esc Назад"
	}

	pub(super) fn draw(&self, frame: &mut Frame, area: Rect) {
		let title = match self.page {
			Page::Overview => "Обзор".into(),
			Page::Storage => "Хранилище".into(),
			Page::Repositories => self
				.repository()
				.map_or_else(|| "Репозитории".into(), |name| format!("Теги · {name}")),
			Page::Files => "Файлы Generic".into(),
			Page::Maven => "Maven / Gradle".into(),
			Page::Npm => "npm".into(),
			Page::Pypi => "PyPI".into(),
			Page::Gc => "Очистка".into(),
		};
		let title = if self.page.is_tree() {
			let path = format!("/{}", self.directory());
			let width = usize::from(area.width).saturating_sub(title.width() + 8);
			if path.width() > width {
				format!("{title} · …{}", tail(&path, width))
			} else {
				format!("{title} · {path}")
			}
		} else {
			title
		};
		let block = Block::bordered()
			.border_style(Cyan)
			.title(format!(" {title} "))
			.padding(Padding::horizontal(1));
		let inner = block.inner(area);
		frame.render_widget(block, area);
		let prompt;
		let message = match self.mode {
			Mode::ConfirmDelete(ref plan) => {
				let mut title = "Удалить выбранные данные?".to_owned();
				if plan.pages.len() > 1 {
					title.push_str(&format!(
						"   Путь · {}/{}",
						plan.offset + 1,
						plan.pages.len()
					));
				}
				prompt = format!(
					"{title}\n{}\nGC освободит место, если других ссылок нет.\n\n{}",
					plan.summary, plan.pages[plan.offset]
				);
				prompt.as_str()
			}
			Mode::Deleting => "Удаление…",
			Mode::Confirm { dry_run: true } => "Проверить хранилище без удаления данных?",
			Mode::Confirm { dry_run: false } => {
				"Удалить неиспользуемые данные?\n\nСервер заново определит список объектов. На время очистки запись приостановится. Выход не отменит очистку."
			}
			Mode::Running => {
				"Операция выполняется. Выход не отменит её. Результат появится в истории."
			}
			_ if self.pending.is_some() => "Запрос к реестру…",
			_ if let Some(error) = &self.error => error,
			_ => {
				match self.page {
					Page::Overview | Page::Storage => self.draw_disk(frame, inner),
					_ => self.draw_list(frame, inner),
				}
				return;
			}
		};
		frame.render_widget(
			Paragraph::new(message)
				.wrap(Wrap { trim: false })
				.fg(if self.error.is_some() { Red } else { Yellow }),
			inner,
		);
	}

	fn draw_disk(&self, frame: &mut Frame, area: Rect) {
		let overview = self.page == Page::Overview;
		let [summary, gauge, detail] =
			Layout::vertical([Length(if overview { 3 } else { 0 }), Length(1), Min(0)]).areas(area);
		if overview {
			let s = &self.stats;
			frame.render_widget(
				Paragraph::new(vec![
					Line::from(format!(
						"Sitta {} · работает {}",
						text(&s["version"]),
						duration(&s["uptime_seconds"])
					))
					.bold(),
					Line::from(vec![
						"Запись ".into(),
						if s["writes_enabled"] == true {
							"доступна".green()
						} else {
							"приостановлена".yellow()
						},
						"   Очистка по расписанию ".into(),
						if s["scheduled_gc"] == true {
							"вкл".green()
						} else {
							"выкл".into()
						},
					]),
					Line::from(format!(
						"Срок защиты данных · {}",
						duration(&s["grace_seconds"])
					)),
				]),
				summary,
			);
		}
		let d = &self.disk;
		let used = d["used_percent"].as_u64().unwrap_or_default().min(100) as u16;
		let color = match used {
			90.. => Red,
			80.. => Yellow,
			_ => Cyan,
		};
		frame.render_widget(
			Gauge::default()
				.percent(used)
				.gauge_style(color)
				.label(format!("Том · {used}%")),
			gauge,
		);
		let mut lines = vec![
			Line::from(format!(
				"Занято {} из {} · доступно {}",
				bytes(&d["used_bytes"]),
				bytes(&d["total_bytes"]),
				bytes(&d["available_bytes"])
			)),
			Line::from(format!(
				"Уникальных объектов {} · {}",
				d["blobs"],
				bytes(&d["blob_bytes"])
			)),
		];
		if d["registries"]["oci"] == true {
			lines.push(Line::from(format!(
				"OCI · репозиториев {} · тегов {} · манифестов {}",
				d["repositories"], d["tags"], d["manifests"]
			)));
		}
		let mut file_sizes = Vec::new();
		for (key, title) in [
			("generic", "Generic"),
			("maven", "Maven"),
			("npm", "npm"),
			("pypi", "PyPI"),
		] {
			if d["registries"][key] == true {
				let count = &d[format!("{key}_files")];
				let size = bytes(&d[format!("{key}_bytes")]);
				file_sizes.push(format!("{title} · файлов {count} · {size}"));
			}
		}
		if overview && lines.len() + file_sizes.len() + 3 > usize::from(detail.height) {
			for pair in file_sizes.chunks(2) {
				let mut line = pair.join("   ");
				if line.width() > usize::from(detail.width) {
					line = line.replace(" · файлов ", " ");
				}
				lines.push(Line::from(line));
			}
		} else {
			lines.extend(file_sizes.into_iter().map(Line::from));
		}
		if lines.len() < 4 {
			lines.push(Line::default());
		}
		if overview {
			let job = &self.stats["gc"];
			if job.is_null() || lines.len() + 4 <= usize::from(detail.height) {
				lines.push("Последняя операция".cyan().bold().into());
			}
			if job.is_null() {
				lines.push("Операций ещё не было".into());
			} else {
				lines.push(
					format!("{} МСК · {} · {}", started(job), action(job), state(job)).into(),
				);
				lines.extend(report(job).lines().map(|line| Line::from(line.to_string())));
			}
		} else {
			lines.push("Заполнение тома учитывает все файлы на нём. Общий объём уникальных объектов включает данные отключённых реестров. Каждое содержимое учитывается один раз.".into());
		}
		frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), detail);
	}

	fn draw_list(&self, frame: &mut Frame, area: Rect) {
		let gc = self.page == Page::Gc;
		let files = self.page.is_tree();
		let tags = self.page == Page::Repositories && !self.parents.is_empty();
		let list = &self.list;
		let lines = list.current().map_or(4, |row| {
			let width = usize::from(area.width.max(1));
			if gc {
				4
			} else if files {
				(text(&row["name"]).width().div_ceil(width) + 2).clamp(4, 6)
			} else if tags {
				(text(&row["tag"]).len().div_ceil(width) + 2).max(4)
			} else {
				(text(&row["name"]).len().div_ceil(width) + 1).max(4)
			}
		});
		let [heading, grid, detail] =
			Layout::vertical([Length(1), Min(2), Length(lines as u16)]).areas(area);
		let count = list.data.rows.len();
		let position = if count == 0 { 0 } else { list.selected + 1 };
		let heading_text = if matches!(self.mode, Mode::Search(_)) {
			let width = usize::from(heading.width.saturating_sub(9));
			format!("Поиск → {}▏", tail(&list.filter, width))
		} else if gc {
			format!("{position}/{count}   История · до 100 последних операций")
		} else {
			let order = match (tags, list.by_value) {
				(true, true) => "digest ↑",
				(true, false) => "тег ↑",
				(false, true) => "размер ↓",
				(false, false) => "имя ↑",
			};
			let filter = if list.filter.is_empty() {
				"—"
			} else {
				&list.filter
			};
			let previous = if list.cursors.is_empty() { "" } else { "← " };
			let next = if list.data.next.is_some() { " →" } else { "" };
			let number = list.cursors.len() + 1;
			format!("{previous}Стр. {number}{next}  {position}/{count}  {order}  Поиск · {filter}")
		};
		frame.render_widget(Line::from(heading_text).yellow(), heading);

		let Some(row) = list.current() else {
			let empty = if !list.cursors.is_empty() {
				"Страница пуста. ← К предыдущей странице"
			} else if !list.filter.is_empty() {
				"Совпадений нет"
			} else if gc {
				"Операций ещё не было"
			} else if files {
				"Папка пуста"
			} else if tags {
				"Тегов нет"
			} else {
				"Репозиториев нет"
			};
			frame.render_widget(Line::from(empty), grid);
			return;
		};
		let (labels, widths) = if gc {
			(
				vec!["Начало, МСК", "Операция", "Статус", "Объём"],
				vec![Length(16), Min(10), Length(11), Length(11)],
			)
		} else if files {
			(vec!["Имя", "Размер"], vec![Min(12), Length(12)])
		} else if tags {
			(vec!["Тег", "Digest"], vec![Min(12), Length(28)])
		} else {
			(
				vec!["Репозиторий", "Теги", "Манифесты", "Размер"],
				vec![Min(12), Length(7), Length(10), Length(11)],
			)
		};
		let height = grid.height.saturating_sub(1) as usize;
		let start = list
			.selected
			.saturating_sub(height / 2)
			.min(count.saturating_sub(height));
		let rows = list
			.data
			.rows
			.iter()
			.enumerate()
			.skip(start)
			.take(height)
			.map(|(i, r)| {
				let cells = if gc {
					vec![
						started(r),
						action(r).to_owned(),
						state(r).to_owned(),
						bytes(&r["report"]["bytes"]),
					]
				} else if files {
					let name = text(&r["name"]);
					if r["directory"] == true {
						vec![format!("{name}/"), "Папка".to_owned()]
					} else {
						vec![name.to_owned(), bytes(&r["size"])]
					}
				} else if tags {
					vec![text(&r["tag"]).to_owned(), text(&r["digest"]).to_owned()]
				} else {
					vec![
						text(&r["name"]).to_owned(),
						r["tags"].to_string(),
						r["manifests"].to_string(),
						bytes(&r["blob_bytes"]),
					]
				};
				let line = Row::new(cells);
				if i == list.selected {
					line.black().on_cyan().bold()
				} else {
					line
				}
			});
		frame.render_widget(
			Table::new(rows, widths).header(Row::new(labels).cyan().bold()),
			grid,
		);
		let info = if gc {
			format!(
				"№{} · {} · {} · {} МСК\n{}",
				row["id"],
				action(row),
				state(row),
				started(row),
				report(row)
			)
		} else if files {
			if row["directory"] == true {
				format!("Папка · {}/", text(&row["name"]))
			} else {
				format!("{}\n{}", text(&row["digest"]), text(&row["name"]))
			}
		} else if tags {
			format!("{}\n{}", text(&row["digest"]), text(&row["tag"]))
		} else {
			format!(
				"Объектов {} · {}\n{}",
				row["blobs"],
				bytes(&row["blob_bytes"]),
				text(&row["name"])
			)
		};
		frame.render_widget(Paragraph::new(info).wrap(Wrap { trim: false }), detail);
	}
}

fn tail(value: &str, width: usize) -> &str {
	let mut used = 0;
	for (i, c) in value.char_indices().rev() {
		used += c.width().unwrap_or_default();
		if used > width {
			return &value[i + c.len_utf8()..];
		}
	}
	value
}

fn text(value: &Value) -> &str {
	value.as_str().unwrap_or("—")
}

fn duration(v: &Value) -> String {
	let seconds = v.as_u64().unwrap_or_default();
	let days = seconds / 86_400;
	let time = format!(
		"{:02}:{:02}:{:02}",
		seconds / 3600 % 24,
		seconds / 60 % 60,
		seconds % 60
	);
	if days == 0 {
		time
	} else {
		format!("{days} д {time}")
	}
}

fn bytes(v: &Value) -> String {
	let Some(mut size) = v.as_f64() else {
		return "—".into();
	};
	if size < 1024.0 {
		return format!("{size} Б");
	}
	for unit in ["КиБ", "МиБ", "ГиБ", "ТиБ", "ПиБ"] {
		size /= 1024.0;
		if size < 1024.0 {
			return format!("{size:.1} {unit}");
		}
	}
	format!("{:.1} ЭиБ", size / 1024.0)
}

fn started(job: &Value) -> String {
	job["started"]
		.as_i64()
		.and_then(|v| DateTime::from_timestamp(v, 0))
		.map(|v| {
			v.with_timezone(&Moscow)
				.format("%d.%m.%Y %H:%M")
				.to_string()
		})
		.unwrap_or_else(|| "—".into())
}

fn action(job: &Value) -> &'static str {
	if job["dry_run"] == true {
		"Проверка"
	} else if job["scheduled"] == true {
		"По расписанию"
	} else {
		"Очистка"
	}
}

fn state(job: &Value) -> &'static str {
	match text(&job["status"]) {
		"success" => "Завершена",
		"running" => "Выполняется",
		_ => "Ошибка",
	}
}

fn report(job: &Value) -> String {
	if let Some(error) = job["error"].as_str() {
		return error.to_owned();
	}
	if job["status"] != "success" {
		return String::new();
	}
	let data = &job["report"];
	let summary = if job["dry_run"] == true {
		"Можно освободить"
	} else {
		"Освобождено"
	};
	format!(
		"{summary} {}\nМанифестов {} · объектов {} · загрузок {}",
		bytes(&data["bytes"]),
		data["manifests"],
		data["blobs"],
		data["uploads"]
	)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crossterm::event::KeyCode::*;
	use ratatui::{Terminal, backend::TestBackend};
	use serde_json::json;
	use std::time::Duration;
	use tokio::{
		io::{AsyncReadExt, AsyncWriteExt},
		net::UnixListener,
		time::timeout,
	};

	async fn reply(socket: &UnixListener, view: &mut Registry, response: Value) -> Action {
		timeout(Duration::from_secs(3), async {
			let (mut client, _) = socket.accept().await.unwrap();
			let mut raw = Vec::new();
			client.read_to_end(&mut raw).await.unwrap();
			client
				.write_all(response.to_string().as_bytes())
				.await
				.unwrap();
			client.shutdown().await.unwrap();
			let action = serde_json::from_slice(&raw).unwrap();
			if !matches!(action, Action::Status) {
				while !view.poll() {
					tokio::task::yield_now().await;
				}
			}
			action
		})
		.await
		.unwrap()
	}

	async fn answer(socket: &UnixListener, view: &mut Registry, value: Value) -> Action {
		let action = reply(socket, view, json!({"Ok":value})).await;
		assert!(view.error.is_none(), "{:?}", view.error);
		action
	}

	fn screen(view: &Registry) -> String {
		let mut terminal = Terminal::new(TestBackend::new(64, 14)).unwrap();
		terminal
			.draw(|frame| view.draw(frame, frame.area()))
			.unwrap();
		terminal.backend().to_string()
	}

	#[tokio::test]
	async fn overview_and_storage_show_volume_and_unique_sizes_separately() {
		let tmp = tempfile::tempdir().unwrap();
		let socket = UnixListener::bind(tmp.path().join("sitta.sock")).unwrap();
		for page in [Page::Overview, Page::Storage] {
			let mut view = Registry::new(tmp.path().into(), page);
			if page == Page::Overview {
				let stats = json!({"version":"1.0", "uptime_seconds":60, "writes_enabled":false,
					"scheduled_gc":true, "grace_seconds":3600,
					"gc":{"started":1, "status":"success", "dry_run":true,
						"report":{"manifests":1, "blobs":2, "uploads":3, "bytes":5}}});
				assert!(matches!(
					answer(&socket, &mut view, stats).await,
					Action::Status
				));
			}
			let disk = json!({"used_bytes":4096, "total_bytes":8192,"available_bytes":2048,
				"used_percent":50,"blobs":2,"blob_bytes":1024,"repositories":1,"tags":1,"manifests":1,
				"registries":{"oci":page == Page::Overview, "generic": true, "maven":page == Page::Overview,"npm":true,"pypi":page == Page::Overview},
				"generic_files":3,"generic_bytes":2048,"maven_files":5,"maven_bytes":3072,
				"npm_files":7,"npm_bytes":4096,"pypi_files":9,"pypi_bytes":5120});
			assert!(matches!(
				answer(&socket, &mut view, disk).await,
				Action::Storage
			));
			let text = screen(&view);
			assert!(
				text.contains("50%") && text.contains("4.0 КиБ") && text.contains("1.0 КиБ"),
				"{text}"
			);
			assert_eq!(text.contains("OCI ·"), page == Page::Overview, "{text}");
			assert!(text.contains("npm · файлов 7 · 4.0 КиБ"), "{text}");
			assert_eq!(
				text.contains("PyPI · файлов 9 · 5.0 КиБ"),
				page == Page::Overview,
				"{text}"
			);
			assert!(text.contains("Generic · файлов 3 · 2.0 КиБ"), "{text}");
			assert_eq!(
				text.contains("Maven · файлов 5 · 3.0 КиБ"),
				page == Page::Overview,
				"{text}"
			);
			if page == Page::Overview {
				assert!(
					text.contains("приостановлена") && text.contains("загрузок 3"),
					"{text}"
				);
			}
		}
	}

	#[tokio::test]
	async fn navigate_tags_and_restore_repository_selection() {
		let tmp = tempfile::tempdir().unwrap();
		let socket = UnixListener::bind(tmp.path().join("sitta.sock")).unwrap();
		let mut view = Registry::new(tmp.path().into(), Page::Repositories);
		let first = json!({"rows":[{"name":"a"}],"next":"after-a"});
		assert!(matches!(
			answer(&socket, &mut view, first.clone()).await,
			Action::Catalog {
				repository: None,
				cursor: None,
				by_value: false,
				..
			}
		));
		view.key(Right.into());
		let second = json!({"rows":[{"name":"b"}, {"name":"c"}],"next":null});
		assert!(matches!(
			answer(&socket, &mut view, second).await,
			Action::Catalog { repository: None, cursor: Some(c), .. } if c == "after-a"
		));
		view.key(Down.into());
		view.key(Enter.into());
		let tag = json!({"tag":"latest","digest": format!("sha256:{}deadbeef", "a".repeat(56))});
		let tags = json!({"rows":[tag],"next":"after-latest"});
		assert!(matches!(
			answer(&socket, &mut view, tags.clone()).await,
			Action::Catalog { repository: Some(repository), cursor: None, .. } if repository == "c"
		));
		view.key(Right.into());
		let last_tag = json!({"rows":[{"tag":"v1","digest":"sha256:0123"}],"next":null});
		assert!(matches!(
			answer(&socket, &mut view, last_tag).await,
			Action::Catalog { cursor: Some(c), .. } if c == "after-latest"
		));
		view.key(Char('s').into());
		assert!(matches!(
			answer(&socket, &mut view, tags).await,
			Action::Catalog {
				by_value: true,
				cursor: None,
				..
			}
		));
		view.key(Char('/').into());
		view.key(Char('D').into());
		view.paste("EAD\n");
		assert!(view.pending.is_none());
		view.key(Enter.into());
		assert!(matches!(
			answer(&socket, &mut view, json!({"rows":[tag],"next":null})).await,
			Action::Catalog { repository: Some(repository), filter, by_value: true, cursor: None }
				if repository == "c" && filter == "DEAD"
		));
		let text = screen(&view);
		assert!(
			text.contains("latest") && text.contains("deadbeef"),
			"{text}"
		);
		assert!(view.key(Esc.into()));
		assert_eq!(view.list.current().unwrap()["name"], "c");
		assert!(screen(&view).contains("← Стр. 2"));
		view.key(Left.into());
		assert!(matches!(
			answer(&socket, &mut view, first).await,
			Action::Catalog { repository: None, cursor: None, by_value: false, filter } if filter.is_empty()
		));
		view.key(Enter.into());
		assert!(view.pending.is_some());
		assert!(view.key(Esc.into()));
		assert!(view.pending.is_none());
		assert_eq!(view.list.current().unwrap()["name"], "a");
		assert!(!view.key(Esc.into()));
	}

	#[tokio::test]
	async fn delete_tag_requires_confirmation_and_refreshes_repository_stats() {
		let tmp = tempfile::tempdir().unwrap();
		let socket = UnixListener::bind(tmp.path().join("sitta.sock")).unwrap();
		let mut view = Registry::new(tmp.path().into(), Page::Repositories);
		let catalog = |tags| json!({"rows":[{"name":"team/app","tags":tags}],"next":null});
		answer(&socket, &mut view, catalog(1)).await;
		assert!(
			matches!(view.delete_target(), Some(DeleteTarget::Repository {repository}) if repository == "team/app")
		);
		view.key(Enter.into());
		answer(
			&socket,
			&mut view,
			json!({"rows":[{"tag":"latest","digest":"sha256:current"}],"next":null}),
		)
		.await;
		assert!(view.help().contains("Del"));
		let plan = json!({"target":"Тег team/app:latest","tags":1,"files":2,"bytes":4096,
			"revision":"v1","digest":"sha256:current","dry_run":true});
		view.key(Delete.into());
		let mut moved = plan.clone();
		moved["digest"] = json!("sha256:moved");
		reply(&socket, &mut view, json!({"Ok":moved})).await;
		assert!(view.error.as_ref().unwrap().contains("изменился"));
		assert!(matches!(view.mode, Mode::Browse));
		view.key(Char('r').into());
		answer(
			&socket,
			&mut view,
			json!({"rows":[{"tag":"latest","digest":"sha256:current"}],"next":null}),
		)
		.await;
		for key in [Enter, Esc, Char('д')] {
			view.key(Delete.into());
			view.key(Char('y').into());
			assert!(matches!(
				answer(&socket, &mut view, plan.clone()).await,
				Action::Delete {
					target: DeleteTarget::Tag {repository, tag},
					dry_run: true, yes: false, revision: None
				} if repository == "team/app" && tag == "latest"
			));
			let text = screen(&view);
			assert!(
				text.contains("team/app:latest") && text.contains("Тегов 1 · файлов 2 · 4.0 КиБ"),
				"{text}"
			);
			view.key(key.into());
			if key != Char('д') {
				assert!(view.pending.is_none());
				assert!(matches!(view.mode, Mode::Browse));
			}
		}
		assert!(matches!(
			answer(&socket, &mut view, json!({"dry_run":false})).await,
			Action::Delete {
				target: DeleteTarget::Tag {repository, tag},
				dry_run: false, yes: true, revision: Some(revision)
			} if repository == "team/app" && tag == "latest" && revision == "v1"
		));
		assert!(matches!(
			answer(&socket, &mut view, json!({"rows":[],"next":null})).await,
			Action::Catalog { repository: Some(repo), .. } if repo == "team/app"
		));
		assert!(screen(&view).contains("Тегов нет"));
		assert!(view.key(Esc.into()));
		assert!(matches!(
			answer(&socket, &mut view, catalog(0)).await,
			Action::Catalog {
				repository: None,
				..
			}
		));
		assert_eq!(view.list.current().unwrap()["tags"], 0);
	}

	#[tokio::test]
	async fn delete_generic_file_refreshes_empty_pages_and_pruned_directories() {
		let tmp = tempfile::tempdir().unwrap();
		let socket = UnixListener::bind(tmp.path().join("sitta.sock")).unwrap();
		let mut view = Registry::new(tmp.path().into(), Page::Files);
		answer(
			&socket,
			&mut view,
			json!({"rows":[{"name":"архив","directory":true}],"next":null}),
		)
		.await;
		assert!(
			matches!(view.delete_target(), Some(DeleteTarget::Directory {path}) if path == "архив")
		);
		view.key(Enter.into());
		let filename = format!("{}библиотека.zip", "я".repeat(165));
		let file = json!({"name":filename, "directory":false});
		let first = json!({"rows":[{"name":"before","directory":false}],"next":"before"});
		answer(&socket, &mut view, first).await;
		view.key(Right.into());
		answer(&socket, &mut view, json!({"rows":[file],"next":null})).await;
		view.key(Delete.into());
		let name = format!("Файл Generic архив/{filename}");
		let plan =
			json!({"target":name,"tags":0,"files":1,"bytes":42,"revision":"v2","dry_run":true});
		assert!(matches!(
			answer(&socket, &mut view, plan).await,
			Action::Delete {target: DeleteTarget::File {path}, dry_run: true, ..}
				if path == format!("архив/{filename}")
		));
		assert!(screen(&view).contains("Путь · 1/2"));
		view.key(Right.into());
		assert!(screen(&view).contains("библиотека.zip"));
		view.key(Char('y').into());
		assert!(matches!(
			answer(&socket, &mut view, json!({"dry_run":false})).await,
			Action::Delete {dry_run:false, yes:true, revision:Some(s), ..} if s=="v2"
		));
		for (dir, cursor) in [("архив", Some("before")), ("архив", None), ("", None)] {
			assert!(matches!(
				answer(&socket, &mut view, json!({"rows":[],"next":null})).await,
				Action::Files {directory, cursor:c, ..} if directory == dir && c.as_deref() == cursor
			));
		}
		assert!(view.parents.is_empty() && view.pending.is_none());
		assert!(view.delete_target().is_none());
	}

	#[tokio::test]
	async fn browse_generic_directories_with_unicode_search_and_paging() {
		let tmp = tempfile::tempdir().unwrap();
		let socket = UnixListener::bind(tmp.path().join("sitta.sock")).unwrap();
		let mut view = Registry::new(tmp.path().into(), Page::Files);
		let top = json!({"rows":[{"name":"архив", "directory":true}],"next":null});
		assert!(matches!(
			answer(&socket, &mut view, top).await,
			Action::Files {directory, filter, cursor:None} if directory.is_empty() && filter.is_empty()
		));
		view.key(Enter.into());
		let child = json!({"rows":[{"name":"документы 1", "directory":true}],"next":"after"});
		assert!(matches!(
			answer(&socket, &mut view, child.clone()).await,
			Action::Files {directory,..} if directory=="архив"
		));
		view.key(Right.into());
		assert!(matches!(
			answer(&socket, &mut view, json!({"rows":[{"name":"документы 2","directory":true}],"next":null})).await,
			Action::Files {directory,cursor:Some(c),..} if directory=="архив" && c=="after"
		));
		view.key(Enter.into());
		let page = json!({"rows":[{"name":"капля воды.zip","directory":false,
			"size":2048,"digest": format!("sha256:{}deadbeef", "f".repeat(56))}],"next":null});
		assert!(matches!(
			answer(&socket, &mut view, page.clone()).await,
			Action::Files {directory,cursor:None,..} if directory=="архив/документы 2"
		));
		let text = screen(&view);
		assert!(
			text.contains("/архив/документы 2")
				&& text.contains("капля воды.zip")
				&& text.contains("2.0 КиБ")
				&& text.contains("deadbeef"),
			"{text}"
		);
		view.key(Enter.into());
		view.key(Char('s').into());
		assert!(view.pending.is_none());
		view.key(Char('/').into());
		view.paste(&"я".repeat(160));
		assert_eq!(view.list.filter.len(), 256);
		assert!(screen(&view).contains("я▏"));
		view.key(Esc.into());
		view.key(Char('/').into());
		view.key(Char('к').into());
		view.paste("апля во\n");
		assert!(view.pending.is_none());
		view.key(Enter.into());
		assert!(matches!(
			answer(&socket, &mut view, page).await,
			Action::Files {directory, filter,cursor:None} if directory=="архив/документы 2" && filter=="капля во"
		));
		assert!(view.key(Esc.into()));
		assert!(view.list.filter.is_empty());
		assert_eq!(view.list.cursors, ["after"]);
		assert_eq!(view.list.current().unwrap()["name"], "документы 2");
		assert!(view.key(Esc.into()));
		assert_eq!(view.list.current().unwrap()["name"], "архив");
		assert!(!view.key(Esc.into()));
	}

	#[tokio::test]
	async fn browse_maven_repositories_and_filter_artifacts() {
		let tmp = tempfile::tempdir().unwrap();
		let socket = UnixListener::bind(tmp.path().join("sitta.sock")).unwrap();
		let mut view = Registry::new(tmp.path().into(), Page::Maven);
		let top = json!({"rows":[{"name":"releases", "directory":true}, {"name":"snapshots", "directory":true}], "next":null});
		assert!(matches!(
			answer(&socket, &mut view, top).await,
			Action::Maven {directory, filter, cursor:None} if directory.is_empty() && filter.is_empty()
		));
		view.key(Down.into());
		view.key(Enter.into());
		for (parent, name) in [
			("snapshots", "org"),
			("snapshots/org", "lib"),
			("snapshots/org/lib", "1.0-SNAPSHOT"),
		] {
			let data = json!({"rows":[{"name": name, "directory":true}], "next":null});
			assert!(matches!(
				answer(&socket, &mut view, data).await,
				Action::Maven {directory, ..} if directory == parent
			));
			assert_eq!(view.delete_target().is_some(), name != "org");
			view.key(Enter.into());
		}
		let path = "snapshots/org/lib/1.0-SNAPSHOT";
		let data = json!({"rows":[{"name":"lib-1.0-20260101.000000-1.jar","directory":false,
			"size":2048,"digest": format!("sha256:{}deadbeef", "f".repeat(56))}], "next":null});
		assert!(matches!(
			answer(&socket, &mut view, data.clone()).await,
			Action::Maven {directory, ..} if directory == path
		));
		assert!(matches!(
			view.delete_target(),
			Some(DeleteTarget::Maven {path:p}) if p==format!("{path}/lib-1.0-20260101.000000-1.jar")
		));
		let text = screen(&view);
		assert!(
			text.contains("Maven / Gradle")
				&& text.contains(path)
				&& text.contains("2.0 КиБ")
				&& text.contains("deadbeef"),
			"{text}"
		);
		view.key(Char('/').into());
		view.paste(".jar");
		view.key(Enter.into());
		assert!(matches!(
			answer(&socket, &mut view, data).await,
			Action::Maven {directory, filter, cursor:None} if directory == path && filter == ".jar"
		));
		assert!(view.key(Esc.into()));
		assert_eq!(view.directory(), "snapshots/org/lib");
	}

	#[tokio::test]
	async fn browse_scoped_npm_package() {
		let tmp = tempfile::tempdir().unwrap();
		let socket = UnixListener::bind(tmp.path().join("sitta.sock")).unwrap();
		let mut view = Registry::new(tmp.path().into(), Page::Npm);
		for (parent, name) in [("", "@test"), ("@test", "pkg"), ("@test/pkg", "1.0.0")] {
			let data = json!({"rows":[{"name": name, "directory":true}], "next":null});
			assert!(matches!(
				answer(&socket, &mut view, data).await,
				Action::Npm {directory, ..} if directory == parent
			));
			if parent.is_empty() {
				assert!(view.delete_target().is_none());
			} else {
				assert!(matches!(
					view.delete_target(),
					Some(DeleteTarget::Npm {name,version}) if name=="@test/pkg"
						&& version.as_deref()==(parent=="@test/pkg").then_some("1.0.0")
				));
			}
			view.key(Enter.into());
		}
		let data = json!({"rows":[{"name":"pkg-1.0.0.tgz","directory":false,
			"size":2048,"digest": format!("sha256:{}deadbeef", "f".repeat(56))}], "next":null});
		assert!(matches!(
			answer(&socket, &mut view, data).await,
			Action::Npm {directory, ..} if directory == "@test/pkg/1.0.0"
		));
		assert!(view.delete_target().is_none());
		let text = screen(&view);
		assert!(
			text.contains("npm · /@test/pkg/1.0.0") && text.contains("deadbeef"),
			"{text}"
		);
	}

	#[tokio::test]
	async fn browse_pypi_package() {
		let tmp = tempfile::tempdir().unwrap();
		let socket = UnixListener::bind(tmp.path().join("sitta.sock")).unwrap();
		let mut view = Registry::new(tmp.path().into(), Page::Pypi);
		for (parent, name) in [("", "pkg"), ("pkg", "1.0.0")] {
			let data = json!({"rows":[{"name": name, "directory":true}], "next":null});
			assert!(matches!(
				answer(&socket, &mut view, data).await,
				Action::Pypi {directory, ..} if directory == parent
			));
			assert!(matches!(
				view.delete_target(),
				Some(DeleteTarget::Pypi {name,version}) if name=="pkg"
					&& version.as_deref()==(parent=="pkg").then_some("1.0.0")
			));
			view.key(Enter.into());
		}
		let data = json!({"rows":[{"name":"pkg-1.0.0-py3-none-any.whl","directory":false,
			"size":2048,"digest": format!("sha256:{}deadbeef", "f".repeat(56))}], "next":null});
		assert!(matches!(
			answer(&socket, &mut view, data).await,
			Action::Pypi {directory, ..} if directory == "pkg/1.0.0"
		));
		assert!(view.delete_target().is_none());
		let text = screen(&view);
		assert!(
			text.contains("PyPI · /pkg/1.0.0") && text.contains("deadbeef"),
			"{text}"
		);
	}

	#[tokio::test]
	async fn catalog_page_boundaries_and_search() {
		let tmp = tempfile::tempdir().unwrap();
		let socket = UnixListener::bind(tmp.path().join("sitta.sock")).unwrap();
		let mut view = Registry::new(tmp.path().into(), Page::Repositories);
		let first = json!({"rows":[{"name":"a"},{"name":"b"}],"next":"b"});
		let second = json!({"rows":[{"name":"c"}],"next":null});
		answer(&socket, &mut view, first.clone()).await;
		assert!(screen(&view).contains("Стр. 1 →"));
		view.key(Up.into());
		assert!(view.pending.is_none());
		view.key(End.into());
		view.key(Down.into());
		assert!(matches!(
			answer(&socket, &mut view, second.clone()).await,
			Action::Catalog { cursor: Some(c), .. } if c == "b"
		));
		view.key(Down.into());
		assert!(view.pending.is_none());
		view.key(Up.into());
		assert!(matches!(
			answer(&socket, &mut view, first).await,
			Action::Catalog { cursor: None, .. }
		));
		assert_eq!(view.list.current().unwrap()["name"], "b");
		view.key(Down.into());
		answer(&socket, &mut view, second).await;
		view.key(Char('/').into());
		view.paste("x");
		view.key(Esc.into());
		assert!(view.pending.is_none());
		assert!(view.list.filter.is_empty());
		assert_eq!(view.list.cursors.len(), 1);
		view.key(Char('/').into());
		view.paste("xyz");
		view.key(Enter.into());
		assert!(matches!(
			answer(&socket, &mut view, json!({"rows":[],"next":null})).await,
			Action::Catalog { filter, cursor: None, .. } if filter == "xyz"
		));
		assert!(screen(&view).contains("Совпадений нет"));
		assert!(view.list.cursors.is_empty());
	}

	#[tokio::test]
	async fn catalog_retry_keeps_cursor_and_allows_going_back() {
		let tmp = tempfile::tempdir().unwrap();
		let socket = UnixListener::bind(tmp.path().join("sitta.sock")).unwrap();
		let mut view = Registry::new(tmp.path().into(), Page::Repositories);
		let first = json!({"rows":[{"name":"a"}],"next":"a"});
		answer(&socket, &mut view, first.clone()).await;
		view.key(Right.into());
		for attempt in 0..2 {
			if attempt == 1 {
				view.key(Char('r').into());
			}
			assert!(matches!(
				reply(&socket, &mut view, json!({"Err":"Ошибка чтения"})).await,
				Action::Catalog { cursor: Some(c), .. } if c == "a"
			));
			assert!(screen(&view).contains("Ошибка чтения"));
		}
		view.key(Left.into());
		assert!(matches!(
			answer(&socket, &mut view, first).await,
			Action::Catalog { cursor: None, .. }
		));
		assert_eq!(view.list.current().unwrap()["name"], "a");
	}

	#[tokio::test]
	async fn gc_confirmation_selects_only_the_requested_operation() {
		let tmp = tempfile::tempdir().unwrap();
		let socket = UnixListener::bind(tmp.path().join("sitta.sock")).unwrap();
		let mut view = Registry::new(tmp.path().into(), Page::Gc);
		answer(&socket, &mut view, json!([])).await;
		view.key(Char('g').into());
		assert!(screen(&view).contains("приостановится"));
		view.key(Esc.into());
		view.key(Char('y').into());
		assert!(view.pending.is_none());
		for (key, confirm, preview) in [('d', 'д', true), ('g', 'y', false)] {
			view.key(Char(key).into());
			assert!(view.pending.is_none());
			view.key(Char(confirm).into());
			let job = json!({"id":1,"status":"success","dry_run":preview,"started":1,
				"report":{"bytes":1024,"manifests":1,"blobs":2,"uploads":0}});
			assert!(matches!(answer(&socket, &mut view, job.clone()).await,
				Action::Gc { dry_run, command: None } if dry_run == preview));
			assert!(matches!(
				answer(&socket, &mut view, json!([job])).await,
				Action::Gc {
					command: Some(GcCommand::History { .. }),
					..
				}
			));
			let text = screen(&view);
			let expected = if preview {
				"Можно освободить"
			} else {
				"Освобождено"
			};
			assert!(
				text.contains(expected) && text.contains("1.0 КиБ"),
				"{text}"
			);
		}
	}
}
