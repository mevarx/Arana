//! Interactive read-only terminal UI (`arana tui`).

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, List, ListItem, ListState, Paragraph, Row, Table, Tabs, Wrap},
    Frame,
};
use reach_core::{
    cache::{now_epoch, CachedPage, PageCache},
    state::Store,
    ReachError, Result,
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::mpsc;

const TAB_TITLES: [&str; 4] = ["1 Channels", "2 Reader", "3 Cache", "4 Health"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Channels,
    Reader,
    Cache,
    Health,
}

impl Tab {
    fn index(self) -> usize {
        match self {
            Tab::Channels => 0,
            Tab::Reader => 1,
            Tab::Cache => 2,
            Tab::Health => 3,
        }
    }

    fn next(self) -> Self {
        match self {
            Tab::Channels => Tab::Reader,
            Tab::Reader => Tab::Cache,
            Tab::Cache => Tab::Health,
            Tab::Health => Tab::Channels,
        }
    }

    fn prev(self) -> Self {
        match self {
            Tab::Channels => Tab::Health,
            Tab::Reader => Tab::Channels,
            Tab::Cache => Tab::Reader,
            Tab::Health => Tab::Cache,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReaderMode {
    Read,
    Search,
    Feed,
    Find,
}

impl ReaderMode {
    fn label(self) -> &'static str {
        match self {
            ReaderMode::Read => "read",
            ReaderMode::Search => "search",
            ReaderMode::Feed => "feed",
            ReaderMode::Find => "find (url | query)",
        }
    }

    fn next(self) -> Self {
        match self {
            ReaderMode::Read => ReaderMode::Search,
            ReaderMode::Search => ReaderMode::Feed,
            ReaderMode::Feed => ReaderMode::Find,
            ReaderMode::Find => ReaderMode::Read,
        }
    }
}

struct CacheRow {
    url: String,
    backend: String,
    age_seconds: u64,
    bytes: u64,
    sha_prefix: String,
    entry: CachedPage,
}

struct FetchResult {
    title: String,
    body: String,
    status: String,
}

struct App {
    root: PathBuf,
    tab: Tab,
    should_quit: bool,
    channel_index: usize,
    mode: ReaderMode,
    input: String,
    editing: bool,
    busy: bool,
    reader_title: String,
    reader_body: String,
    reader_scroll: u16,
    status: String,
    cache_rows: Vec<CacheRow>,
    cache_index: usize,
    health_lines: Vec<String>,
    health_scroll: u16,
}

impl App {
    fn new(root: PathBuf) -> Self {
        let mut app = Self {
            root,
            tab: Tab::Channels,
            should_quit: false,
            channel_index: 0,
            mode: ReaderMode::Read,
            input: String::new(),
            editing: false,
            busy: false,
            reader_title: "Output".into(),
            reader_body: "Press '/' to enter a URL or query, 'm' to switch mode (read/search/feed/find), Enter to run.".into(),
            reader_scroll: 0,
            status: "Ready | Tab: switch | q: quit".into(),
            cache_rows: Vec::new(),
            cache_index: 0,
            health_lines: Vec::new(),
            health_scroll: 0,
        };
        app.refresh_cache();
        app.refresh_health();
        app
    }

    fn refresh_cache(&mut self) {
        let dir = PageCache::new(&self.root).dir().to_path_buf();
        let now = now_epoch();
        let mut rows = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.file_type().is_file() {
                    continue;
                }
                let Ok(raw) = fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(page) = serde_json::from_str::<CachedPage>(&raw) else {
                    continue;
                };
                let sha_prefix = page.content_sha256.chars().take(12).collect();
                rows.push(CacheRow {
                    url: page.url.clone(),
                    backend: page.backend.clone(),
                    age_seconds: page.age_seconds(now),
                    bytes: meta.len(),
                    sha_prefix,
                    entry: page,
                });
            }
        }
        rows.sort_by_key(|r| r.age_seconds);
        self.cache_rows = rows;
        if self.cache_index >= self.cache_rows.len() {
            self.cache_index = self.cache_rows.len().saturating_sub(1);
        }
    }

    fn refresh_health(&mut self) {
        let mut lines = Vec::new();
        let state = match Store::new(&self.root).load() {
            Ok(v) => v,
            Err(e) => {
                self.health_lines = vec![format!("Failed to load state.json: {e}")];
                return;
            }
        };

        lines.push(format!("State root: {}", self.root.display()));
        lines.push(format!(
            "Cached pages: {} (under cache/pages/)",
            self.cache_rows.len()
        ));
        lines.push(String::new());

        lines.push("Added channels:".into());
        if let Some(chans) = state["channels"].as_object() {
            if chans.is_empty() {
                lines.push("  (none recorded)".into());
            } else {
                for name in chans.keys() {
                    lines.push(format!("  - {name}"));
                }
            }
        }
        lines.push(String::new());

        lines.push("Installed tools:".into());
        if let Some(tools) = state["tools"].as_object() {
            if tools.is_empty() {
                lines.push("  (none recorded)".into());
            } else {
                for (name, info) in tools {
                    let version = info["version"].as_str().unwrap_or("unknown");
                    let scope = info["scope"].as_str().unwrap_or("unknown");
                    lines.push(format!("  - {name} ({version}, {scope})"));
                }
            }
        }
        lines.push(String::new());

        lines.push("Channel cooldowns:".into());
        if let Some(cool) = state["cooldowns"].as_object() {
            if cool.is_empty() {
                lines.push("  (none)".into());
            } else {
                for (chan, row) in cool {
                    let code = row["code"].as_str().unwrap_or("?");
                    let retry = row["retry_after"].as_u64().unwrap_or(3600);
                    lines.push(format!("  - {chan}: {code} ({retry}s window)"));
                }
            }
        }
        lines.push(String::new());

        lines.push("Backend health pauses:".into());
        let mut paused_any = false;
        if let Some(health) = state["backend_health"].as_object() {
            for (chan, actions) in health {
                if let Some(action_map) = actions.as_object() {
                    for (action, backends) in action_map {
                        if let Some(backend_map) = backends.as_object() {
                            for (backend, row) in backend_map {
                                let code = row["code"].as_str().unwrap_or("?");
                                lines.push(format!("  - {chan}/{action}/{backend}: {code}"));
                                paused_any = true;
                            }
                        }
                    }
                }
            }
        }
        if !paused_any {
            lines.push("  (none)".into());
        }

        self.health_lines = lines;
    }

    fn open_selected_cache(&mut self) {
        let Some(row) = self.cache_rows.get(self.cache_index) else {
            return;
        };
        let text = format_items(&row.entry.items);
        self.reader_title = format!(
            "Cached: {} [{} | sha256:{}]",
            row.url, row.backend, row.sha_prefix
        );
        self.reader_body = text;
        self.reader_scroll = 0;
        self.tab = Tab::Reader;
        self.status = format!("Loaded cached page ({}s old)", row.age_seconds);
    }

    fn handle_key(&mut self, key: KeyEvent, tx: &mpsc::UnboundedSender<FetchResult>) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        if self.editing {
            match key.code {
                KeyCode::Esc => {
                    self.editing = false;
                    self.status = "Edit cancelled".into();
                }
                KeyCode::Enter => {
                    self.editing = false;
                    self.start_fetch(tx);
                }
                KeyCode::Backspace => {
                    self.input.pop();
                }
                KeyCode::Char(c) => self.input.push(c),
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
            KeyCode::Tab => self.tab = self.tab.next(),
            KeyCode::BackTab => self.tab = self.tab.prev(),
            KeyCode::Char('1') => self.tab = Tab::Channels,
            KeyCode::Char('2') => self.tab = Tab::Reader,
            KeyCode::Char('3') => {
                self.refresh_cache();
                self.tab = Tab::Cache;
            }
            KeyCode::Char('4') => {
                self.refresh_cache();
                self.refresh_health();
                self.tab = Tab::Health;
            }
            KeyCode::Char('/') | KeyCode::Char('i') => {
                self.tab = Tab::Reader;
                self.editing = true;
                self.status = format!("Editing {} input (Enter: run, Esc: cancel)", self.mode.label());
            }
            KeyCode::Char('m') if self.tab == Tab::Reader => {
                self.mode = self.mode.next();
                self.status = format!("Mode: {}", self.mode.label());
            }
            KeyCode::Char('r') => {
                self.refresh_cache();
                self.refresh_health();
                self.status = "Refreshed cache & health".into();
            }
            KeyCode::Down | KeyCode::Char('j') => self.scroll_down(1),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_up(1),
            KeyCode::PageDown => self.scroll_down(10),
            KeyCode::PageUp => self.scroll_up(10),
            KeyCode::Enter => match self.tab {
                Tab::Reader => self.start_fetch(tx),
                Tab::Cache => self.open_selected_cache(),
                Tab::Channels => {
                    self.tab = Tab::Reader;
                    self.editing = true;
                    self.status =
                        format!("Editing {} input (Enter: run, Esc: cancel)", self.mode.label());
                }
                Tab::Health => {
                    self.refresh_cache();
                    self.refresh_health();
                }
            },
            _ => {}
        }
    }

    fn scroll_down(&mut self, n: u16) {
        match self.tab {
            Tab::Channels => {
                let len = reach_channels::registry().len();
                if len > 0 {
                    self.channel_index = (self.channel_index + n as usize).min(len - 1);
                }
            }
            Tab::Reader => self.reader_scroll = self.reader_scroll.saturating_add(n),
            Tab::Cache => {
                if !self.cache_rows.is_empty() {
                    self.cache_index =
                        (self.cache_index + n as usize).min(self.cache_rows.len() - 1);
                }
            }
            Tab::Health => self.health_scroll = self.health_scroll.saturating_add(n),
        }
    }

    fn scroll_up(&mut self, n: u16) {
        match self.tab {
            Tab::Channels => {
                self.channel_index = self.channel_index.saturating_sub(n as usize);
            }
            Tab::Reader => self.reader_scroll = self.reader_scroll.saturating_sub(n),
            Tab::Cache => {
                self.cache_index = self.cache_index.saturating_sub(n as usize);
            }
            Tab::Health => self.health_scroll = self.health_scroll.saturating_sub(n),
        }
    }

    fn start_fetch(&mut self, tx: &mpsc::UnboundedSender<FetchResult>) {
        if self.busy {
            self.status = "Request already in flight...".into();
            return;
        }
        let query = self.input.trim().to_string();
        if query.is_empty() {
            self.status = "Input is empty; press '/' to enter a URL or query".into();
            return;
        }
        self.busy = true;
        self.reader_scroll = 0;
        self.status = format!("Running {}...", self.mode.label());
        let mode = self.mode;
        let root = self.root.clone();
        let sender = tx.clone();

        tokio::spawn(async move {
            let result = run_fetch(mode, &query, &root).await;
            let _ = sender.send(result);
        });
    }
}

async fn run_fetch(mode: ReaderMode, raw: &str, root: &Path) -> FetchResult {
    let envelope = match mode {
        ReaderMode::Read => {
            let Some(web) = reach_channels::channel("web") else {
                return FetchResult {
                    title: "Error".into(),
                    body: "web channel missing".into(),
                    status: "Error".into(),
                };
            };
            crate::invoke_action(
                web,
                "read",
                json!({"target": raw}),
                Duration::from_secs(30),
                None,
                crate::ActionSurface::PublicMcp,
                root,
            )
            .await
        }
        ReaderMode::Search => {
            let Some(web) = reach_channels::channel("web") else {
                return FetchResult {
                    title: "Error".into(),
                    body: "web channel missing".into(),
                    status: "Error".into(),
                };
            };
            crate::invoke_action(
                web,
                "search",
                json!({"query": raw, "limit": 8}),
                Duration::from_secs(30),
                None,
                crate::ActionSurface::PublicMcp,
                root,
            )
            .await
        }
        ReaderMode::Feed => crate::feed::command(&[raw.to_string()]).await,
        ReaderMode::Find => {
            let Some((url, query)) = raw.split_once('|') else {
                return FetchResult {
                    title: "Usage".into(),
                    body: "For find mode, enter: <url> | <query>".into(),
                    status: "BAD_INPUT".into(),
                };
            };
            crate::find_command(
                &[url.trim().to_string(), query.trim().to_string()],
                root,
            )
            .await
        }
    };

    let ok = envelope["ok"] == true;
    let backend = envelope["backend"].as_str().unwrap_or("-");
    let elapsed = envelope["meta"]["elapsed_ms"].as_u64().unwrap_or(0);
    let cache_tag = match envelope["meta"]["cache"]["hit"].as_bool() {
        Some(true) => " | cache hit",
        Some(false) => " | fetched",
        None => "",
    };

    if ok {
        let items = envelope["items"].as_array().cloned().unwrap_or_default();
        let count = items.len();
        FetchResult {
            title: format!("{} ({count} item(s), {backend}, {elapsed}ms{cache_tag})", mode.label()),
            body: format_items(&items),
            status: format!("OK ({count} item(s), {elapsed}ms{cache_tag})"),
        }
    } else {
        let code = envelope["error"]["code"].as_str().unwrap_or("ERROR");
        let msg = envelope["error"]["message"].as_str().unwrap_or("");
        let hint = envelope["error"]["hint"].as_str().unwrap_or("");
        let body = if hint.is_empty() {
            format!("{code}: {msg}")
        } else {
            format!("{code}: {msg}\n\nHint: {hint}")
        };
        FetchResult {
            title: format!("Error ({code})"),
            body,
            status: format!("{code} ({elapsed}ms)"),
        }
    }
}

fn format_items(items: &[Value]) -> String {
    if items.is_empty() {
        return "(no items returned)".into();
    }
    items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let mut out = String::new();
            let title = item["title"].as_str().unwrap_or("");
            let url = item["url"].as_str().unwrap_or("");
            let author = item["author"].as_str().unwrap_or("");
            let published = item["published_at"].as_str().unwrap_or("");
            let text = item["text"].as_str().unwrap_or("");

            if !title.is_empty() {
                out.push_str(&format!("[{}] {title}\n", i + 1));
            } else {
                out.push_str(&format!("[{}]\n", i + 1));
            }
            if !url.is_empty() {
                out.push_str(&format!("URL: {url}\n"));
            }
            let mut meta = Vec::new();
            if !author.is_empty() {
                meta.push(format!("by {author}"));
            }
            if !published.is_empty() {
                meta.push(published.to_string());
            }
            if let Some(offset) = item["raw"]["offset"].as_u64() {
                let end = item["raw"]["end_offset"].as_u64().unwrap_or(offset);
                meta.push(format!("chars {offset}..{end}"));
            }
            if let Some(score) = item["raw"]["score"].as_f64() {
                meta.push(format!("score {score:.3}"));
            }
            if !meta.is_empty() {
                out.push_str(&format!("{}\n", meta.join(" | ")));
            }
            if !text.is_empty() {
                out.push('\n');
                out.push_str(text);
                out.push('\n');
            }
            out
        })
        .collect::<Vec<_>>()
        .join("\n────────────────────────────────────────\n\n")
}

fn render(frame: &mut Frame, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(frame.area());

    let titles: Vec<Line> = TAB_TITLES
        .iter()
        .map(|t| Line::from(Span::styled(*t, Style::default().fg(Color::Gray))))
        .collect();
    let tabs = Tabs::new(titles)
        .block(Block::default().borders(Borders::ALL).title(format!(
            " Arana v{} (read-only) ",
            env!("CARGO_PKG_VERSION")
        )))
        .select(app.tab.index())
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_widget(tabs, chunks[0]);

    match app.tab {
        Tab::Channels => render_channels(frame, app, chunks[1]),
        Tab::Reader => render_reader(frame, app, chunks[1]),
        Tab::Cache => render_cache(frame, app, chunks[1]),
        Tab::Health => render_health(frame, app, chunks[1]),
    }

    let status_style = if app.busy {
        Style::default().fg(Color::Yellow)
    } else if app.editing {
        Style::default().fg(Color::Green)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    frame.render_widget(Paragraph::new(app.status.as_str()).style(status_style), chunks[2]);
}

fn render_channels(frame: &mut Frame, app: &App, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(26), Constraint::Min(0)])
        .split(area);

    let registry = reach_channels::registry();
    let items: Vec<ListItem> = registry
        .iter()
        .map(|ch| {
            let suffix = format!(" ({})", ch.actions.len());
            ListItem::new(format!("{}{suffix}", ch.name))
        })
        .collect();
    let mut state = ListState::default();
    if !registry.is_empty() {
        state.select(Some(app.channel_index.min(registry.len() - 1)));
    }
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(" Channels "))
        .highlight_symbol("> ")
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_stateful_widget(list, cols[0], &mut state);

    let detail = if let Some(ch) = registry.get(app.channel_index) {
        let mut lines = vec![
            Line::from(vec![
                Span::styled("Channel: ", Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(ch.name.as_str()),
                Span::raw(format!("  [level: {}]", ch.level)),
            ]),
            Line::from(""),
        ];
        for action in &ch.actions {
            let backends = action
                .backends
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(" -> ");
            let timeout = action
                .timeout
                .map(|t| format!("(timeout {t}s)"))
                .unwrap_or_default();
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {} ", action.name),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(timeout),
            ]));
            lines.push(Line::from(format!("    backends: {backends}")));
            if !action.params.is_empty() {
                let params = action
                    .params
                    .iter()
                    .map(|p| {
                        if p.required {
                            format!("<{}>", p.name)
                        } else {
                            format!("[--{}]", p.name)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                lines.push(Line::from(format!("    params:   {params}")));
            }
            lines.push(Line::from(""));
        }
        lines
    } else {
        vec![Line::from("No channels registered")]
    };
    let paragraph = Paragraph::new(detail)
        .block(Block::default().borders(Borders::ALL).title(" Actions "))
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, cols[1]);
}

fn render_reader(frame: &mut Frame, app: &App, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(0)])
        .split(area);

    let border_color = if app.editing {
        Color::Green
    } else {
        Color::Gray
    };
    let input_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(format!(
            " Mode: {}  ('/': edit, 'm': mode, Enter: run) ",
            app.mode.label()
        ));
    let display = if app.input.is_empty() && !app.editing {
        "Enter URL or query..."
    } else {
        app.input.as_str()
    };
    let input = Paragraph::new(display).block(input_block);
    frame.render_widget(input, rows[0]);

    let body = Paragraph::new(app.reader_body.as_str())
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" {} ", app.reader_title)),
        )
        .wrap(Wrap { trim: false })
        .scroll((app.reader_scroll, 0));
    frame.render_widget(body, rows[1]);
}

fn render_cache(frame: &mut Frame, app: &App, area: Rect) {
    let header = Row::new(vec!["URL", "Backend", "Age", "Size", "SHA-256"])
        .style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = app
        .cache_rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let style = if i == app.cache_index {
                Style::default()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Row::new(vec![
                Cell::from(row.url.as_str()),
                Cell::from(row.backend.as_str()),
                Cell::from(format!("{}s", row.age_seconds)),
                Cell::from(format!("{} B", row.bytes)),
                Cell::from(row.sha_prefix.as_str()),
            ])
            .style(style)
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Min(30),
            Constraint::Length(10),
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Length(14),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title(format!(
        " Page Cache ({} entries | Enter: open, r: refresh) ",
        app.cache_rows.len()
    )));
    frame.render_widget(table, area);
}

fn render_health(frame: &mut Frame, app: &App, area: Rect) {
    let text = app.health_lines.join("\n");
    let widget = Paragraph::new(text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Health & State (r: refresh) "),
        )
        .wrap(Wrap { trim: false })
        .scroll((app.health_scroll, 0));
    frame.render_widget(widget, area);
}

struct RestoreGuard;

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

pub async fn run(root: &Path) -> Result<()> {
    let mut terminal = ratatui::init();
    let _guard = RestoreGuard;
    let (tx, mut rx) = mpsc::unbounded_channel::<FetchResult>();
    let mut app = App::new(root.to_path_buf());

    loop {
        while let Ok(res) = rx.try_recv() {
            app.busy = false;
            app.reader_title = res.title;
            app.reader_body = res.body;
            app.reader_scroll = 0;
            app.status = res.status;
            app.refresh_cache();
            app.refresh_health();
        }

        terminal
            .draw(|frame| render(frame, &app))
            .map_err(|e| ReachError::new("UPSTREAM_BROKEN", format!("terminal draw failed: {e}")))?;

        if app.should_quit {
            break;
        }

        if event::poll(Duration::from_millis(50))
            .map_err(|e| ReachError::new("UPSTREAM_BROKEN", format!("terminal poll failed: {e}")))?
        {
            if let Event::Key(key) = event::read().map_err(|e| {
                ReachError::new("UPSTREAM_BROKEN", format!("terminal read failed: {e}"))
            })? {
                app.handle_key(key, &tx);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn renders_all_tabs_without_panic() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().to_path_buf());
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();

        for tab in [Tab::Channels, Tab::Reader, Tab::Cache, Tab::Health] {
            app.tab = tab;
            terminal.draw(|frame| render(frame, &app)).unwrap();
        }
    }

    #[test]
    fn formats_items_with_passage_metadata() {
        let items = vec![json!({
            "title": "Sample",
            "url": "https://example.com",
            "author": "Ada",
            "text": "Hello",
            "raw": {"offset": 10, "end_offset": 15, "score": 1.25}
        })];
        let out = format_items(&items);
        assert!(out.contains("Sample"));
        assert!(out.contains("https://example.com"));
        assert!(out.contains("chars 10..15"));
        assert!(out.contains("score 1.250"));
    }
}
