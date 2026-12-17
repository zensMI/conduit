//! Interactive terminal UI (`conduit tui`) built with `ratatui` and `crossterm`.

use std::io::{self, Stdout};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Gauge, List, ListItem, ListState, Paragraph, Row, Table, TableState,
    Tabs, Wrap,
};
use ratatui::{Frame, Terminal};

const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Active tab in the Conduit TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TuiTab {
    #[default]
    ActiveMcps,
    Skills,
    Logs,
    FinOpsMetrics,
}

impl TuiTab {
    /// All tabs in display order.
    pub const ALL: [TuiTab; 4] = [
        TuiTab::ActiveMcps,
        TuiTab::Skills,
        TuiTab::Logs,
        TuiTab::FinOpsMetrics,
    ];

    /// Human-readable tab title.
    pub const fn title(self) -> &'static str {
        match self {
            TuiTab::ActiveMcps => "Active MCPs",
            TuiTab::Skills => "Skills",
            TuiTab::Logs => "Logs",
            TuiTab::FinOpsMetrics => "FinOps & Metrics",
        }
    }

    /// Zero-based index of this tab.
    pub const fn index(self) -> usize {
        match self {
            TuiTab::ActiveMcps => 0,
            TuiTab::Skills => 1,
            TuiTab::Logs => 2,
            TuiTab::FinOpsMetrics => 3,
        }
    }

    /// Returns the next tab, wrapping around.
    pub const fn next(self) -> Self {
        match self {
            TuiTab::ActiveMcps => TuiTab::Skills,
            TuiTab::Skills => TuiTab::Logs,
            TuiTab::Logs => TuiTab::FinOpsMetrics,
            TuiTab::FinOpsMetrics => TuiTab::ActiveMcps,
        }
    }

    /// Returns the previous tab, wrapping around.
    pub const fn prev(self) -> Self {
        match self {
            TuiTab::ActiveMcps => TuiTab::FinOpsMetrics,
            TuiTab::Skills => TuiTab::ActiveMcps,
            TuiTab::Logs => TuiTab::Skills,
            TuiTab::FinOpsMetrics => TuiTab::Logs,
        }
    }
}

/// Summary row for a downstream MCP server displayed in the `Active MCPs` tab.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct McpRow {
    pub name: String,
    pub status: String,
    pub transport: String,
    pub tools_count: usize,
    pub calls: u64,
    pub uptime_secs: u64,
}

/// Summary row for an indexed skill displayed in the `Skills` tab.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SkillRow {
    pub name: String,
    pub category: String,
    pub source: String,
    pub loaded: bool,
    pub description: String,
}

/// Log entry displayed in the `Logs` tab.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LogRow {
    pub timestamp: String,
    pub level: String,
    pub target: String,
    pub message: String,
}

/// FinOps & performance summary displayed in the `FinOps & Metrics` tab.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FinOpsSummary {
    pub total_calls: u64,
    pub tokens_saved: u64,
    pub usd_saved: f64,
    pub reduction_percent: f64,
    pub avg_latency_ms: f64,
    pub error_rate_percent: f64,
    pub top_tools: Vec<(String, u64, f64)>,
}

/// Full application state rendered by [`draw_ui`] and driven by [`run_tui`].
#[derive(Debug, Clone, PartialEq)]
pub struct TuiState {
    pub active_tab: TuiTab,
    pub selected_index: usize,
    pub mcps: Vec<McpRow>,
    pub skills: Vec<SkillRow>,
    pub logs: Vec<LogRow>,
    pub finops: FinOpsSummary,
    pub daemon_status: String,
    pub version: String,
    pub should_quit: bool,
}

impl Default for TuiState {
    fn default() -> Self {
        Self {
            active_tab: TuiTab::ActiveMcps,
            selected_index: 0,
            mcps: Vec::new(),
            skills: Vec::new(),
            logs: Vec::new(),
            finops: FinOpsSummary::default(),
            daemon_status: "connected".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            should_quit: false,
        }
    }
}

impl TuiState {
    /// Creates an empty default [`TuiState`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Switches to the next tab and resets row selection.
    pub fn next_tab(&mut self) {
        self.active_tab = self.active_tab.next();
        self.selected_index = 0;
    }

    /// Switches to the previous tab and resets row selection.
    pub fn prev_tab(&mut self) {
        self.active_tab = self.active_tab.prev();
        self.selected_index = 0;
    }

    /// Selects a specific tab and resets row selection.
    pub fn select_tab(&mut self, tab: TuiTab) {
        self.active_tab = tab;
        self.selected_index = 0;
    }

    /// Number of selectable rows on the active tab.
    pub fn current_list_len(&self) -> usize {
        match self.active_tab {
            TuiTab::ActiveMcps => self.mcps.len(),
            TuiTab::Skills => self.skills.len(),
            TuiTab::Logs => self.logs.len(),
            TuiTab::FinOpsMetrics => self.finops.top_tools.len(),
        }
    }

    /// Moves selection up within the current tab's list.
    pub fn move_up(&mut self) {
        if self.selected_index > 0 {
            self.selected_index -= 1;
        }
    }

    /// Moves selection down within the current tab's list, clamped to the last item.
    pub fn move_down(&mut self) {
        let len = self.current_list_len();
        if len > 0 && self.selected_index + 1 < len {
            self.selected_index += 1;
        }
    }

    /// Applies a keyboard event to the TUI state.
    pub fn handle_key_event(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.should_quit = true;
            }
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                self.next_tab();
            }
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                self.prev_tab();
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_up();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_down();
            }
            KeyCode::Char('1') => self.select_tab(TuiTab::ActiveMcps),
            KeyCode::Char('2') => self.select_tab(TuiTab::Skills),
            KeyCode::Char('3') => self.select_tab(TuiTab::Logs),
            KeyCode::Char('4') => self.select_tab(TuiTab::FinOpsMetrics),
            _ => {}
        }
    }
}

/// Pure render function for the Conduit TUI.
pub fn draw_ui(frame: &mut Frame, state: &TuiState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(6),
            Constraint::Length(3),
        ])
        .split(frame.area());

    render_header(frame, chunks[0], state);
    render_tabs(frame, chunks[1], state);

    match state.active_tab {
        TuiTab::ActiveMcps => render_mcps_tab(frame, chunks[2], state),
        TuiTab::Skills => render_skills_tab(frame, chunks[2], state),
        TuiTab::Logs => render_logs_tab(frame, chunks[2], state),
        TuiTab::FinOpsMetrics => render_finops_tab(frame, chunks[2], state),
    }

    render_footer(frame, chunks[3], state);
}

fn render_header(frame: &mut Frame, area: Rect, state: &TuiState) {
    let status_color = match state.daemon_status.to_ascii_lowercase().as_str() {
        "running" | "connected" | "ok" | "healthy" => Color::Green,
        "idle" | "standby" => Color::Yellow,
        _ => Color::Red,
    };

    let line = Line::from(vec![
        Span::styled(
            " CONDUIT ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" v{}  ", state.version)),
        Span::styled("Daemon: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            state.daemon_status.as_str(),
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "  |  MCPs: {}  |  Skills: {}  |  Calls: {}",
            state.mcps.len(),
            state.skills.len(),
            state.finops.total_calls
        )),
    ]);

    let header = Paragraph::new(line).block(
        Block::default()
            .borders(Borders::ALL)
            .title("Conduit Meta-MCP Hub"),
    );
    frame.render_widget(header, area);
}

fn render_tabs(frame: &mut Frame, area: Rect, state: &TuiState) {
    let titles: Vec<Line> = TuiTab::ALL
        .iter()
        .enumerate()
        .map(|(idx, tab)| Line::from(format!(" {} {} ", idx + 1, tab.title())))
        .collect();

    let tabs = Tabs::new(titles)
        .block(Block::default().borders(Borders::ALL).title("Views"))
        .select(state.active_tab.index())
        .style(Style::default().fg(Color::Gray))
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_widget(tabs, area);
}

fn render_mcps_tab(frame: &mut Frame, area: Rect, state: &TuiState) {
    if state.mcps.is_empty() {
        let empty = Paragraph::new(
            "No active MCP servers registered. Activate one via `hub_activate_mcp` or configure servers in config.toml.",
        )
        .wrap(Wrap { trim: true })
        .block(Block::default().borders(Borders::ALL).title("Active MCPs"));
        frame.render_widget(empty, area);
        return;
    }

    let rows: Vec<Row> = state
        .mcps
        .iter()
        .map(|mcp| {
            let status_style = match mcp.status.to_ascii_lowercase().as_str() {
                "running" | "ready" | "active" | "healthy" => Style::default().fg(Color::Green),
                "idle" | "starting" | "lazy" => Style::default().fg(Color::Yellow),
                _ => Style::default().fg(Color::Red),
            };
            Row::new(vec![
                Cell::from(mcp.name.as_str()),
                Cell::from(Span::styled(mcp.status.as_str(), status_style)),
                Cell::from(mcp.transport.as_str()),
                Cell::from(mcp.tools_count.to_string()),
                Cell::from(mcp.calls.to_string()),
                Cell::from(format!("{}s", mcp.uptime_secs)),
            ])
        })
        .collect();

    let header = Row::new(["Server", "Status", "Transport", "Tools", "Calls", "Uptime"])
        .style(Style::default().add_modifier(Modifier::BOLD))
        .bottom_margin(1);

    let table = Table::new(
        rows,
        [
            Constraint::Percentage(24),
            Constraint::Percentage(14),
            Constraint::Percentage(16),
            Constraint::Percentage(12),
            Constraint::Percentage(16),
            Constraint::Percentage(18),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title("Active MCPs"))
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    )
    .highlight_symbol("▶ ");

    let mut table_state = TableState::default();
    table_state.select(Some(
        state.selected_index.min(state.mcps.len().saturating_sub(1)),
    ));
    frame.render_stateful_widget(table, area, &mut table_state);
}

fn render_skills_tab(frame: &mut Frame, area: Rect, state: &TuiState) {
    if state.skills.is_empty() {
        let empty = Paragraph::new(
            "No indexed skills found. Run `conduit index` or verify `skills.paths` in config.toml.",
        )
        .wrap(Wrap { trim: true })
        .block(Block::default().borders(Borders::ALL).title("Skills"));
        frame.render_widget(empty, area);
        return;
    }

    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);

    let selected = state
        .selected_index
        .min(state.skills.len().saturating_sub(1));

    let items: Vec<ListItem> = state
        .skills
        .iter()
        .map(|skill| {
            let badge = if skill.loaded { "[loaded]" } else { "[index]" };
            let badge_color = if skill.loaded {
                Color::Green
            } else {
                Color::DarkGray
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!("{badge} "), Style::default().fg(badge_color)),
                Span::styled(
                    skill.name.as_str(),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" ({})", skill.category),
                    Style::default().fg(Color::Cyan),
                ),
            ]))
        })
        .collect();

    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title("Skills"))
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

    let mut list_state = ListState::default();
    list_state.select(Some(selected));
    frame.render_stateful_widget(list, panes[0], &mut list_state);

    let detail_skill = &state.skills[selected];
    let detail_text = format!(
        "Name: {}\nCategory: {}\nSource: {}\nState: {}\n\n{}",
        detail_skill.name,
        detail_skill.category,
        detail_skill.source,
        if detail_skill.loaded {
            "Loaded in context"
        } else {
            "Indexed (on-demand)"
        },
        detail_skill.description
    );
    let detail = Paragraph::new(detail_text).wrap(Wrap { trim: true }).block(
        Block::default()
            .borders(Borders::ALL)
            .title("Skill Details"),
    );
    frame.render_widget(detail, panes[1]);
}

fn render_logs_tab(frame: &mut Frame, area: Rect, state: &TuiState) {
    if state.logs.is_empty() {
        let empty = Paragraph::new("No log events captured yet.")
            .block(Block::default().borders(Borders::ALL).title("Logs"));
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem> = state
        .logs
        .iter()
        .map(|entry| {
            let level_style = match entry.level.to_ascii_uppercase().as_str() {
                "ERROR" => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                "WARN" => Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
                "INFO" => Style::default().fg(Color::Cyan),
                _ => Style::default().fg(Color::Gray),
            };
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!("{} ", entry.timestamp),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(format!("{:<5} ", entry.level), level_style),
                Span::styled(
                    format!("[{}] ", entry.target),
                    Style::default().fg(Color::Magenta),
                ),
                Span::raw(entry.message.as_str()),
            ]))
        })
        .collect();

    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title("Logs"))
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

    let mut list_state = ListState::default();
    list_state.select(Some(
        state.selected_index.min(state.logs.len().saturating_sub(1)),
    ));
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_finops_tab(frame: &mut Frame, area: Rect, state: &TuiState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(5),
            Constraint::Min(5),
        ])
        .split(area);

    let clamped_pct = state.finops.reduction_percent.clamp(0.0, 100.0);
    let gauge = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Prompt Token Reduction"),
        )
        .gauge_style(Style::default().fg(Color::Green).bg(Color::Black))
        .percent(clamped_pct.round() as u16)
        .label(format!("{clamped_pct:.1}% tokens saved"));
    frame.render_widget(gauge, chunks[0]);

    let summary_text = format!(
        "Total Calls: {}   |   Tokens Saved: {}   |   Est. USD Saved: ${:.2}\nAvg Latency: {:.1} ms   |   Error Rate: {:.2}%",
        state.finops.total_calls,
        state.finops.tokens_saved,
        state.finops.usd_saved,
        state.finops.avg_latency_ms,
        state.finops.error_rate_percent,
    );
    let summary = Paragraph::new(summary_text)
        .wrap(Wrap { trim: true })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("FinOps & Metrics Summary"),
        );
    frame.render_widget(summary, chunks[1]);

    if state.finops.top_tools.is_empty() {
        let empty = Paragraph::new("No tool invocation metrics recorded yet.")
            .block(Block::default().borders(Borders::ALL).title("Top Tools"));
        frame.render_widget(empty, chunks[2]);
        return;
    }

    let rows: Vec<Row> = state
        .finops
        .top_tools
        .iter()
        .map(|(tool, calls, usd)| {
            Row::new(vec![
                Cell::from(tool.as_str()),
                Cell::from(calls.to_string()),
                Cell::from(format!("${usd:.2}")),
            ])
        })
        .collect();

    let header = Row::new(["Tool", "Calls", "USD Saved"])
        .style(Style::default().add_modifier(Modifier::BOLD))
        .bottom_margin(1);

    let table = Table::new(
        rows,
        [
            Constraint::Percentage(55),
            Constraint::Percentage(22),
            Constraint::Percentage(23),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title("Top Tools"))
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    )
    .highlight_symbol("▶ ");

    let mut table_state = TableState::default();
    table_state.select(Some(
        state
            .selected_index
            .min(state.finops.top_tools.len().saturating_sub(1)),
    ));
    frame.render_stateful_widget(table, chunks[2], &mut table_state);
}

fn render_footer(frame: &mut Frame, area: Rect, state: &TuiState) {
    let hints = format!(
        "Tab / ← → : Switch Tab   |   ↑ ↓ : Navigate ({}/{})   |   1-4 : Jump   |   q / Esc : Quit",
        if state.current_list_len() == 0 {
            0
        } else {
            state.selected_index + 1
        },
        state.current_list_len()
    );
    let footer = Paragraph::new(hints)
        .style(Style::default().fg(Color::DarkGray))
        .block(Block::default().borders(Borders::ALL));
    frame.render_widget(footer, area);
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen);
    }
}

/// Enters raw mode and the alternate screen, runs the interactive TUI event loop,
/// and cleanly restores the terminal on exit.
pub fn run_tui(mut state: TuiState) -> anyhow::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(err) = execute!(stdout, EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(err.into());
    }
    let _guard = TerminalGuard;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal: Terminal<CrosstermBackend<Stdout>> = Terminal::new(backend)?;
    terminal.clear()?;

    while !state.should_quit {
        terminal.draw(|frame| draw_ui(frame, &state))?;

        if event::poll(POLL_INTERVAL)? {
            if let Event::Key(key) = event::read()? {
                state.handle_key_event(key);
            }
        }
    }

    terminal.show_cursor()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn sample_state() -> TuiState {
        TuiState {
            active_tab: TuiTab::ActiveMcps,
            selected_index: 0,
            mcps: vec![
                McpRow {
                    name: "github".to_string(),
                    status: "running".to_string(),
                    transport: "stdio".to_string(),
                    tools_count: 14,
                    calls: 42,
                    uptime_secs: 360,
                },
                McpRow {
                    name: "postgres".to_string(),
                    status: "idle".to_string(),
                    transport: "http".to_string(),
                    tools_count: 6,
                    calls: 9,
                    uptime_secs: 120,
                },
            ],
            skills: vec![SkillRow {
                name: "rust-pro".to_string(),
                category: "systems".to_string(),
                source: "~/.agents/skills/rust-pro/SKILL.md".to_string(),
                loaded: true,
                description: "Idiomatic Rust development guidelines.".to_string(),
            }],
            logs: vec![
                LogRow {
                    timestamp: "12:00:01".to_string(),
                    level: "INFO".to_string(),
                    target: "conduit::daemon".to_string(),
                    message: "daemon ready".to_string(),
                },
                LogRow {
                    timestamp: "12:00:05".to_string(),
                    level: "WARN".to_string(),
                    target: "conduit::pool".to_string(),
                    message: "slow downstream response".to_string(),
                },
            ],
            finops: FinOpsSummary {
                total_calls: 51,
                tokens_saved: 870_000,
                usd_saved: 2.61,
                reduction_percent: 96.7,
                avg_latency_ms: 14.2,
                error_rate_percent: 0.0,
                top_tools: vec![
                    ("github__search_code".to_string(), 30, 1.85),
                    ("postgres__query".to_string(), 21, 0.76),
                ],
            },
            daemon_status: "running".to_string(),
            version: "1.0.0".to_string(),
            should_quit: false,
        }
    }

    fn buffer_to_string(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn all_four_tabs_render_without_panic() {
        let mut state = sample_state();
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();

        for tab in TuiTab::ALL {
            state.select_tab(tab);
            terminal.draw(|frame| draw_ui(frame, &state)).unwrap();
            let rendered = buffer_to_string(&terminal);
            assert!(
                rendered.contains(tab.title()),
                "expected tab title '{}' in rendered buffer",
                tab.title()
            );
        }
    }

    #[test]
    fn empty_state_renders_all_tabs_without_panic() {
        let mut state = TuiState::new();
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();

        for tab in TuiTab::ALL {
            state.select_tab(tab);
            terminal.draw(|frame| draw_ui(frame, &state)).unwrap();
        }
    }

    #[test]
    fn keyboard_navigation_switches_tabs_moves_rows_and_quits() {
        let mut state = sample_state();
        assert_eq!(state.active_tab, TuiTab::ActiveMcps);

        state.handle_key_event(KeyEvent::from(KeyCode::Down));
        assert_eq!(state.selected_index, 1);

        state.handle_key_event(KeyEvent::from(KeyCode::Down));
        assert_eq!(state.selected_index, 1); // clamped

        state.handle_key_event(KeyEvent::from(KeyCode::Up));
        assert_eq!(state.selected_index, 0);

        state.handle_key_event(KeyEvent::from(KeyCode::Tab));
        assert_eq!(state.active_tab, TuiTab::Skills);
        assert_eq!(state.selected_index, 0);

        state.handle_key_event(KeyEvent::from(KeyCode::Right));
        assert_eq!(state.active_tab, TuiTab::Logs);

        state.handle_key_event(KeyEvent::from(KeyCode::Right));
        assert_eq!(state.active_tab, TuiTab::FinOpsMetrics);

        state.handle_key_event(KeyEvent::from(KeyCode::Left));
        assert_eq!(state.active_tab, TuiTab::Logs);

        state.handle_key_event(KeyEvent::from(KeyCode::Char('q')));
        assert!(state.should_quit);

        let mut esc_state = sample_state();
        esc_state.handle_key_event(KeyEvent::from(KeyCode::Esc));
        assert!(esc_state.should_quit);
    }
}
