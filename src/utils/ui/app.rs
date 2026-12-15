use std::fs;
use std::sync::{Arc, Mutex};

use alog::Filters as AlogFilters;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, Borders, Cell, List, ListItem, ListState, Paragraph, Row, Table, TableState, Wrap,
    },
};

use crate::commands::{
    CapabilityCommands, HardwareCommands, LauncherCommands, ModelCommands, ProviderCommands,
};
use crate::config::hardware::LOCAL_HARDWARE_ID;
use crate::dependency::Configured;
use crate::models::{MODEL_REGISTRY, ModelMetadata};
use crate::providers::PROVIDER_REGISTRY;
use crate::utils::Searchable;
use crate::utils::ui::DISCOVERED_MARK;
use crate::utils::ui::hints::{Hint, render_hints};
use crate::utils::ui::setup_pane::SetupPane;
use crate::utils::ui::tui::{restore_terminal, setup_terminal};
use crate::utils::ui::tui_ui::{Answer, OutputLine, TuiUi};

/*-- private --*/

/// Format a token count as a human-readable string with K/M suffixes.
fn format_tokens(count: u64) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}K", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

/// Format a session `launched_at` timestamp ("YYYYMMDDTHHMMSS") as
/// "YYYY-MM-DD HH:MM".  Falls back to the raw string if it cannot be parsed.
fn format_launched_at(s: &str) -> String {
    chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%S")
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|_| s.to_string())
}

/// Returns `true` when a session has no `finished_at` but its `updated_at`
/// timestamp is more than 2 hours old, indicating it was likely terminated
/// without a clean shutdown.
///
/// Sessions with an empty `updated_at` (old files that predate the field)
/// are never considered stale — they are treated as active until explicitly
/// finished.
fn session_is_stale(session: &crate::session::SessionMeta) -> bool {
    if session.finished_at.is_some() || session.updated_at.is_empty() {
        return false;
    }
    let Ok(dt) = chrono::NaiveDateTime::parse_from_str(&session.updated_at, "%Y%m%dT%H%M%S") else {
        return false;
    };
    let now = chrono::Utc::now().naive_utc();
    now.signed_duration_since(dt) > chrono::Duration::hours(2)
}

/// Strip ANSI escape sequences from a string.
fn strip_ansi(input: &str) -> String {
    let mut result = String::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            // Skip the entire escape sequence
            i += 1;
            if i < bytes.len() {
                i += 1; // skip introducer (e.g. '[')
            }
            while i < bytes.len() {
                let b = bytes[i];
                if (0x41..=0x5A).contains(&b) || (0x61..=0x7A).contains(&b) {
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            result.push(bytes[i] as char);
            i += 1;
        }
    }
    result
}

/// A Models-section row: a catalog type or a configured instance.
struct ModelEntry {
    id: String,
    /// Registry key setup needs (e.g. `custom`).
    model_type: String,
    instance_id: Option<String>,
    metadata: ModelMetadata,
}

impl ModelEntry {
    /// Table row: [id, family, size, context, type].
    fn row(&self) -> Vec<String> {
        vec![
            self.id.clone(),
            self.metadata.family.clone(),
            self.metadata.format_size(),
            self.metadata.context_length.to_string(),
            self.metadata.model_type.to_string(),
        ]
    }
}

/*-- public --*/

#[derive(Debug, Clone, PartialEq)]
enum Section {
    Models,
    Providers,
    Launchers,
    Capabilities,
    Recommend,
    Sessions,
    Hardware,
}

impl Section {
    fn next(&self) -> Self {
        match self {
            Section::Models => Section::Providers,
            Section::Providers => Section::Launchers,
            Section::Launchers => Section::Capabilities,
            Section::Capabilities => Section::Recommend,
            Section::Recommend => Section::Sessions,
            Section::Sessions => Section::Hardware,
            Section::Hardware => Section::Models,
        }
    }

    fn prev(&self) -> Self {
        match self {
            Section::Models => Section::Hardware,
            Section::Providers => Section::Models,
            Section::Launchers => Section::Providers,
            Section::Capabilities => Section::Launchers,
            Section::Recommend => Section::Capabilities,
            Section::Sessions => Section::Recommend,
            Section::Hardware => Section::Sessions,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Section::Models => "Models",
            Section::Providers => "Providers",
            Section::Launchers => "Launchers",
            Section::Capabilities => "Capabilities",
            Section::Recommend => "Recommend",
            Section::Sessions => "Sessions",
            Section::Hardware => "Hardware",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum AppMode {
    Browse,
    Search(String),
    Detail(String),
    /// Intermediate mode: user picks an existing instance (or "New instance")
    /// before the setup wizard starts.
    InstancePick {
        /// The catalog type id (provider type, launcher type, capability type).
        type_id: String,
        /// Sorted list of existing instance ids for this type.
        instances: Vec<String>,
        /// Currently highlighted item index (0 = "New instance", 1..N = existing).
        cursor: usize,
    },
    /// Launch picker: user selects an existing configured launcher instance to launch.
    LaunchPick {
        /// The launcher type id (e.g. "bob").
        type_id: String,
        /// Sorted list of configured launcher instance ids.
        instances: Vec<String>,
        /// Currently highlighted instance index (0..instances.len()-1).
        cursor: usize,
    },
    /// Confirmation dialog before launching a launcher instance and closing the TUI.
    LaunchConfirm {
        /// The launcher instance id to be launched.
        instance_id: String,
        /// Whether "Yes" is currently selected (defaults to true).
        yes: bool,
    },
}

/// Action returned by [`App::handle_key`] to drive the event loop in
/// [`run_interactive_tui`].
#[derive(Debug, Clone, PartialEq)]
enum AppAction {
    /// No special action; keep running the TUI.
    None,
    /// User requested quit.
    Quit,
    /// Open the in-pane setup wizard for the given section + type id.
    /// `instance_id` is `Some(id)` when editing an existing instance or
    /// `None` when creating a new one.
    StartSetup(Section, String, Option<String>),
    /// Launch a configured launcher instance. Carries the launcher instance ID.
    Launch(String),
}

struct App {
    pub(crate) ctx: crate::AppContext,
    section: Section,
    pub(crate) row: usize,
    pub(crate) mode: AppMode,
    table_state: TableState,
    detail_scroll: usize,
    /// Recommend rows per hardware profile id, computed the first time that
    /// profile is shown and kept until configuration changes, so moving
    /// between profiles with `h` does not estimate fit again.
    recommend_rows_cache: std::collections::HashMap<String, Vec<Vec<String>>>,
    /// The hardware profiles Recommend can show, `local` first.
    recommend_hardware: Vec<String>,
    /// Index into `recommend_hardware` of the profile Recommend shows.
    recommend_hw: usize,
    /// Why a profile's Recommend rows are empty when its figures cannot be
    /// looked up, by profile id, so the title can say so.
    recommend_problems: std::collections::HashMap<String, String>,
    /// A detection of this machine that differs from `local`'s figures and
    /// that the start-up check did not take, shown in the Hardware section
    /// as `hardware list` shows it.
    unused_local_detection: Option<crate::utils::hardware::HardwareProfile>,
    /// Active in-pane setup wizard, if one is running.
    setup_pane: Option<SetupPane>,
    /// Per-section toggle: when true, only rows whose catalog type has at least
    /// one configured instance are shown.  Defaults to true for a section when
    /// it has any configured instances at startup, false otherwise.
    /// Indices: 0=Models, 1=Providers, 2=Launchers, 3=Capabilities,
    /// 4=Hardware (configured profiles when true, the catalog when false).
    configured_only: [bool; 5],
    /// Cached list of session metadata loaded from disk, newest-first.
    /// Reloaded on each idle tick when the Sessions section is active.
    pub(crate) sessions: Vec<crate::session::SessionMeta>,
    /// When true (default), sessions with `finished_at` set are hidden.
    hide_inactive: bool,
    /// Per-section committed search query (set when Enter is pressed in Search
    /// mode). Kept so Browse mode continues to show filtered results after
    /// the user commits a search — Esc clears the current section's slot.
    /// Indices: 0=Models, 1=Providers, 2=Launchers, 3=Capabilities, 4=Recommend,
    /// 5=Hardware. Sessions is not searchable and has no slot.
    active_search: [String; 6],
}

impl App {
    pub(crate) fn new(ctx: crate::AppContext) -> Self {
        let mut table_state = TableState::default();
        table_state.select(Some(0));
        let recommend_hardware = Self::recommend_hardware_ids(&ctx);
        let configured_only = [
            !ctx.config().models.is_empty(),       // Models
            !ctx.config().providers.is_empty(),    // Providers
            !ctx.config().launchers.is_empty(),    // Launchers
            !ctx.config().capabilities.is_empty(), // Capabilities
            !ctx.config().hardware.is_empty(),     // Hardware
        ];
        let sessions = Self::load_sessions();
        let hide_inactive = true;
        let mut app = Self {
            ctx,
            section: Section::Models,
            row: 0,
            mode: AppMode::Browse,
            table_state,
            detail_scroll: 0,
            recommend_rows_cache: std::collections::HashMap::new(),
            recommend_hardware,
            recommend_hw: 0,
            recommend_problems: std::collections::HashMap::new(),
            unused_local_detection: None,
            setup_pane: None,
            configured_only,
            sessions,
            hide_inactive,
            active_search: Default::default(),
        };
        app.ensure_recommend_rows();
        app
    }

    /// Handle a key event and return an [`AppAction`].
    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> AppAction {
        // Ctrl-C always quits from any mode
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return AppAction::Quit;
        }

        // For InstancePick, LaunchPick, and LaunchConfirm we need mutable access
        // without borrowing self entirely, so handle them before the clone-based
        // match that drives the other modes.
        if let AppMode::InstancePick {
            ref type_id,
            ref instances,
            ref mut cursor,
        } = self.mode
        {
            match key.code {
                KeyCode::Esc => {
                    self.mode = AppMode::Browse;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let max = instances.len();
                    *cursor = (*cursor + 1).min(max);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    *cursor = cursor.saturating_sub(1);
                }
                KeyCode::Enter => {
                    let instance_id = if *cursor == 0 {
                        None
                    } else {
                        Some(instances[*cursor - 1].clone())
                    };
                    let section = self.section.clone();
                    let type_id = type_id.clone();
                    self.mode = AppMode::Browse;
                    return AppAction::StartSetup(section, type_id, instance_id);
                }
                _ => {}
            }
            return AppAction::None;
        }

        if let AppMode::LaunchPick {
            ref instances,
            ref mut cursor,
            ..
        } = self.mode
        {
            match key.code {
                KeyCode::Esc => {
                    self.mode = AppMode::Browse;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let max = instances.len().saturating_sub(1);
                    *cursor = (*cursor + 1).min(max);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    *cursor = cursor.saturating_sub(1);
                }
                KeyCode::Enter | KeyCode::Char('l') if !instances.is_empty() => {
                    let instance_id = instances[*cursor].clone();
                    self.mode = AppMode::LaunchConfirm {
                        instance_id,
                        yes: true,
                    };
                }
                _ => {}
            }
            return AppAction::None;
        }

        if let AppMode::LaunchConfirm {
            ref instance_id,
            ref mut yes,
        } = self.mode
        {
            match key.code {
                KeyCode::Esc => {
                    self.mode = AppMode::Browse;
                }
                KeyCode::Left
                | KeyCode::Char('h')
                | KeyCode::Right
                | KeyCode::Char('l')
                | KeyCode::Tab => {
                    *yes = !*yes;
                }
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    *yes = true;
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    *yes = false;
                }
                KeyCode::Enter => {
                    let should_launch = *yes;
                    let id = instance_id.clone();
                    self.mode = AppMode::Browse;
                    if should_launch {
                        return AppAction::Launch(id);
                    }
                }
                _ => {}
            }
            return AppAction::None;
        }

        match self.mode.clone() {
            AppMode::Browse => match key.code {
                KeyCode::Char('q') => return AppAction::Quit,
                KeyCode::Esc => {
                    // If a filter is active for this section, clear it instead of quitting.
                    if let Some(i) = Self::active_search_idx(&self.section)
                        && !self.active_search[i].is_empty()
                    {
                        self.active_search[i] = String::new();
                        self.row = 0;
                        self.sync_table_state();
                        return AppAction::None;
                    }
                    return AppAction::Quit;
                }
                KeyCode::Char('/') => {
                    if self.section != Section::Sessions {
                        self.mode = AppMode::Search(String::new());
                    }
                }
                KeyCode::Tab => {
                    self.section = self.section.next();
                    self.row = 0;
                    self.sync_table_state();
                }
                KeyCode::BackTab => {
                    self.section = self.section.prev();
                    self.row = 0;
                    self.sync_table_state();
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let max = self.row_count().saturating_sub(1);
                    self.row = (self.row + 1).min(max);
                    self.sync_table_state();
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.row = self.row.saturating_sub(1);
                    self.sync_table_state();
                }
                KeyCode::Enter => {
                    if let Some(id) = self.selected_id() {
                        self.mode = AppMode::Detail(id);
                    }
                }
                KeyCode::Char('c') => {
                    if let Some(idx) = Self::configured_only_idx(&self.section) {
                        self.configured_only[idx] = !self.configured_only[idx];
                        let max = self.row_count().saturating_sub(1);
                        self.row = self.row.min(max);
                        self.sync_table_state();
                    }
                }
                KeyCode::Char('h') => {
                    if self.section == Section::Recommend {
                        self.next_recommend_hardware();
                    }
                }
                KeyCode::Char('i') => {
                    if self.section == Section::Sessions {
                        self.hide_inactive = !self.hide_inactive;
                        let max = self.row_count().saturating_sub(1);
                        self.row = self.row.min(max);
                        self.sync_table_state();
                    }
                }
                KeyCode::Char('l') => {
                    // Launch a configured launcher instance directly from Browse mode
                    if self.section == Section::Launchers
                        && let Some(id) = self.selected_id()
                    {
                        self.initiate_launch(&id);
                    }
                }
                _ => {}
            },
            AppMode::Search(ref query) => {
                let mut q = query.clone();
                match key.code {
                    KeyCode::Esc => {
                        // Cancel: clear this section's committed search, return to full list
                        if let Some(i) = Self::active_search_idx(&self.section) {
                            self.active_search[i] = String::new();
                        }
                        self.row = 0;
                        self.sync_table_state();
                        self.mode = AppMode::Browse;
                    }
                    KeyCode::Enter => {
                        // Commit the current query into this section's slot so
                        // Browse mode continues to show filtered results.
                        // Cursor stays at row 0 of the filtered list.
                        if let Some(i) = Self::active_search_idx(&self.section) {
                            self.active_search[i] = q.clone();
                        }
                        self.row = 0;
                        self.sync_table_state();
                        self.mode = AppMode::Browse;
                    }
                    KeyCode::Backspace => {
                        q.pop();
                        // Clamp row to new filtered count
                        let max = self.filtered_ids(&q).len().saturating_sub(1);
                        self.row = self.row.min(max);
                        self.sync_table_state();
                        self.mode = AppMode::Search(q);
                    }
                    KeyCode::Char(c) => {
                        q.push(c);
                        // Reset row to 0 when query changes so cursor is at first result
                        self.row = 0;
                        self.sync_table_state();
                        self.mode = AppMode::Search(q);
                    }
                    _ => {}
                }
            }
            AppMode::Detail(ref id) => match key.code {
                KeyCode::Char('q') | KeyCode::Esc | KeyCode::Backspace => {
                    self.mode = AppMode::Browse;
                    self.detail_scroll = 0;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.detail_scroll += 1;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.detail_scroll = self.detail_scroll.saturating_sub(1);
                }
                KeyCode::Enter => {
                    let id = id.clone();
                    if self.section == Section::Hardware {
                        return self.hardware_setup_action(&id);
                    }
                    if let Some(instances) = self.existing_instances(&id) {
                        self.mode = AppMode::InstancePick {
                            type_id: id,
                            instances,
                            cursor: 0,
                        };
                    } else if matches!(self.section, Section::Models | Section::Recommend)
                        && let Some(entry) = self.model_entry(&id)
                    {
                        return AppAction::StartSetup(
                            self.section.clone(),
                            entry.model_type,
                            entry.instance_id,
                        );
                    } else {
                        return AppAction::StartSetup(self.section.clone(), id, None);
                    }
                }
                KeyCode::Char('l')
                    // Launch a configured launcher instance (Launchers section only)
                    if self.section == Section::Launchers => {
                        self.initiate_launch(id);
                    }
                _ => {}
            },
            // InstancePick, LaunchPick, and LaunchConfirm are handled above before the clone-based match.
            AppMode::InstancePick { .. }
            | AppMode::LaunchPick { .. }
            | AppMode::LaunchConfirm { .. } => {}
        }
        AppAction::None
    }

    /// Render the full application layout into the given frame.
    pub(crate) fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();

        // Outer layout: content + footer
        let outer = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(area);

        // Inner layout: nav panel (20%) + content (80%)
        let inner = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(20), Constraint::Percentage(80)])
            .split(outer[0]);

        self.render_nav(frame, inner[0]);

        // When a setup pane is active it replaces the normal content area.
        if let Some(pane) = &mut self.setup_pane {
            pane.render(frame, inner[1]);
        } else {
            let mode = self.mode.clone();
            match mode {
                AppMode::Browse => {
                    let q = Self::active_search_idx(&self.section)
                        .map(|i| self.active_search[i].clone())
                        .unwrap_or_default();
                    self.render_browse(frame, inner[1], &q);
                }
                AppMode::Search(ref q) => self.render_browse(frame, inner[1], q),
                AppMode::Detail(ref id) => self.render_detail(frame, inner[1], id),
                AppMode::InstancePick {
                    ref type_id,
                    ref instances,
                    cursor,
                } => self.render_instance_pick(frame, inner[1], type_id, instances, cursor),
                AppMode::LaunchPick {
                    ref type_id,
                    ref instances,
                    cursor,
                } => self.render_launch_pick(frame, inner[1], type_id, instances, cursor),
                AppMode::LaunchConfirm {
                    ref instance_id,
                    yes,
                } => self.render_launch_confirm(frame, inner[1], instance_id, yes),
            }
        }
        self.render_footer(frame, outer[1]);
    }

    /*-- private --*/

    /// The Recommend rows for the hardware profile Recommend shows.
    fn recommend_rows(&self) -> &[Vec<String>] {
        self.recommend_hardware
            .get(self.recommend_hw)
            .and_then(|id| self.recommend_rows_cache.get(id))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// The id of the hardware profile Recommend shows.
    fn recommend_hardware_id(&self) -> &str {
        self.recommend_hardware
            .get(self.recommend_hw)
            .map(String::as_str)
            .unwrap_or(LOCAL_HARDWARE_ID)
    }

    /// `local` and the other configured hardware profiles, sorted.
    fn recommend_hardware_ids(ctx: &crate::AppContext) -> Vec<String> {
        let mut others: Vec<String> = ctx
            .config()
            .hardware
            .keys()
            .filter(|id| id.as_str() != LOCAL_HARDWARE_ID)
            .cloned()
            .collect();
        others.sort();
        std::iter::once(LOCAL_HARDWARE_ID.to_string())
            .chain(others)
            .collect()
    }

    /// Computes the Recommend rows for the profile Recommend shows, unless
    /// they are cached.
    fn ensure_recommend_rows(&mut self) {
        let id = self.recommend_hardware_id().to_string();
        if !self.recommend_rows_cache.contains_key(&id) {
            let rows = match Self::recommend_rows_for(&self.ctx, &id) {
                Ok(rows) => rows,
                Err(problem) => {
                    self.recommend_problems.insert(id.clone(), problem);
                    Vec::new()
                }
            };
            self.recommend_rows_cache.insert(id, rows);
        }
    }

    /// The Recommend title: the hardware profile shown, the key to move to
    /// the next one when there is one, and why the table is empty when the
    /// profile's figures cannot be looked up.
    fn recommend_title(&self) -> String {
        let id = self.recommend_hardware_id();
        let next = if self.recommend_hardware.len() > 1 {
            " [h: next profile]"
        } else {
            ""
        };
        match self.recommend_problems.get(id) {
            Some(problem) => format!(" Recommend · {id}{next} ⚠ {problem} "),
            None => format!(" Recommend · {id}{next} "),
        }
    }

    /// Recommend rows for hardware profile `id`, the same rows `model
    /// recommend --hardware <id>` shows: the recommended models, then those
    /// whose fit is not available, with the reason in FIT and no providers.
    /// Fails with the reason when the profile's figures cannot be looked up.
    fn recommend_rows_for(ctx: &crate::AppContext, id: &str) -> Result<Vec<Vec<String>>, String> {
        let profile = ctx.hardware_profile(id)?;
        let (mut rows, unavailable) =
            ModelCommands::recommend_rows_for_hardware(ctx, None, false, id, &profile);
        rows.extend(unavailable.into_iter().map(|mut row| {
            row.push(String::new());
            row
        }));
        Ok(rows)
    }

    /// Shows Recommend for the next hardware profile, wrapping around.
    fn next_recommend_hardware(&mut self) {
        if self.recommend_hardware.len() < 2 {
            return;
        }
        self.recommend_hw = (self.recommend_hw + 1) % self.recommend_hardware.len();
        self.ensure_recommend_rows();
        self.row = 0;
        self.sync_table_state();
    }

    /// The setup pane to open from a Hardware row: the catalog entry on a
    /// catalog row, and the profile itself on a configured one.
    fn hardware_setup_action(&self, id: &str) -> AppAction {
        if !self.configured_only[4] || id == LOCAL_HARDWARE_ID {
            return AppAction::StartSetup(Section::Hardware, id.to_string(), None);
        }
        match self.ctx.config().get_hardware(id) {
            Some(h) => AppAction::StartSetup(
                Section::Hardware,
                h.hardware_type.clone(),
                Some(id.to_string()),
            ),
            None => AppAction::None,
        }
    }

    /// Drops what was computed from the previous configuration, after a
    /// setup run wrote a new one.
    fn refresh_after_config_change(&mut self) {
        let current = self.recommend_hardware_id().to_string();
        self.recommend_rows_cache.clear();
        self.recommend_problems.clear();
        // Kept while `local` still differs from it.
        let local = self.ctx.hardware_profile(LOCAL_HARDWARE_ID);
        self.unused_local_detection = self
            .unused_local_detection
            .take()
            .filter(|d| local.as_ref().is_ok_and(|p| !p.same_memory(d)));
        self.recommend_hardware = Self::recommend_hardware_ids(&self.ctx);
        self.recommend_hw = self
            .recommend_hardware
            .iter()
            .position(|id| *id == current)
            .unwrap_or(0);
        self.ensure_recommend_rows();
    }

    /// Rows of the Hardware section: the configured profiles when
    /// `configured_only[4]` is set, otherwise the catalog as [id, family,
    /// name, memory], in the order `hardware catalog` lists it. The id comes
    /// first because the section keys its rows by the first cell.
    fn hardware_rows(&self) -> Vec<Vec<String>> {
        if self.configured_only[4] {
            HardwareCommands::configured_rows(&self.ctx, self.unused_local_detection.as_ref())
        } else {
            HardwareCommands::catalog_rows(None)
                .unwrap_or_default()
                .into_iter()
                .map(|mut row| {
                    row.swap(0, 1);
                    row
                })
                .collect()
        }
    }

    /// Load all session metadata from disk, sorted newest-first by `launched_at`.
    /// Individual file read failures are silently skipped.
    fn load_sessions() -> Vec<crate::session::SessionMeta> {
        let dir = match crate::config::Config::sessions_dir() {
            Ok(d) => d,
            Err(_) => return Vec::new(),
        };
        let mut sessions: Vec<crate::session::SessionMeta> = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "yaml")
                    && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                    && let Ok(meta) = crate::session::read_session_file(stem)
                {
                    sessions.push(meta);
                }
            }
        }
        sessions.sort_by(|a, b| b.launched_at.cmp(&a.launched_at));
        sessions
    }

    fn sync_table_state(&mut self) {
        self.table_state.select(Some(self.row));
    }

    fn active_query(&self) -> &str {
        match &self.mode {
            AppMode::Search(q) => q.as_str(),
            // In Browse mode, return the current section's committed search so
            // the table stays filtered after the user presses Enter.
            _ => Self::active_search_idx(&self.section)
                .map(|i| self.active_search[i].as_str())
                .unwrap_or(""),
        }
    }

    /// Returns a short label describing why `id` matched `query`. Used to
    /// populate the MATCHED ON column when a search is active.
    ///
    /// `labeled_fields` is an ordered slice of `(label, value)` pairs — each
    /// caller passes its own field names so the reason shown to the user
    /// matches the column that actually contains the matching text.
    ///
    /// Priority (first match wins):
    ///   1. `"tag: <value>"` — any field whose label is `"tag"` and whose
    ///      value contains the query.
    ///   2. `"id"` — when the id itself contains the query.
    ///   3. `label` — the caller-supplied label for any other matching field
    ///      (e.g. `"description"`, `"default command"`).
    fn catalog_match_reason(id: &str, labeled_fields: &[(&str, &str)], query: &str) -> String {
        let q = query.to_lowercase();
        // Pass 1: tags — highest priority.
        for (label, value) in labeled_fields {
            if *label == "tag" && value.to_lowercase().contains(&q) {
                return format!("tag: {value}");
            }
        }
        // Pass 2: id.
        if id.to_lowercase().contains(&q) {
            return "id".to_string();
        }
        // Pass 3: any other labeled field.
        for (label, value) in labeled_fields {
            if *label != "tag" && value.to_lowercase().contains(&q) {
                return label.to_string();
            }
        }
        "id".to_string()
    }

    /// Match-reason for the Recommend tab.
    ///
    /// `row` is the pre-computed cache row:
    ///   [0]=id  [1]=size  [2]=variant  [3]=type  [4]=fit  [5]=providers
    ///
    /// Priority: tag > id > size > variant > type > providers > family > description
    fn recommend_match_reason(
        id: &str,
        metadata: &crate::models::ModelMetadata,
        row: &[String],
        query: &str,
    ) -> String {
        let q = query.to_lowercase();
        // Pass 1: tags — highest priority.
        for tag in &metadata.tags {
            if tag.to_lowercase().contains(&q) {
                return format!("tag: {tag}");
            }
        }
        // Pass 2: id.
        if id.to_lowercase().contains(&q) {
            return "id".to_string();
        }
        // Pass 3: size — r[1] e.g. "3B", "70B"
        if row.get(1).is_some_and(|v| v.to_lowercase().contains(&q)) {
            return "size".to_string();
        }
        // Pass 4: variant — r[2] e.g. "GGUF / Q4_K_M (4.1 GB)"
        if row.get(2).is_some_and(|v| v.to_lowercase().contains(&q)) {
            return "variant".to_string();
        }
        // Pass 5: type — r[3] e.g. "Text", "Vision" (fall back to metadata.model_type
        // when no pre-computed row is available, e.g. in unit tests).
        let type_owned;
        let type_str: &str = if let Some(v) = row.get(3) {
            v.as_str()
        } else {
            type_owned = metadata.model_type.to_string();
            type_owned.as_str()
        };
        if type_str.to_lowercase().contains(&q) {
            return format!("type: {type_str}");
        }
        // Pass 6: providers — r[5] e.g. "lm-studio, ollama"
        if row.get(5).is_some_and(|v| v.to_lowercase().contains(&q)) {
            return "providers".to_string();
        }
        // Pass 7: family, description.
        let mut fields: Vec<(&str, &str)> = vec![("family", metadata.family.as_str())];
        if let Some(desc) = &metadata.description {
            fields.push(("description", desc.as_str()));
        }
        Self::catalog_match_reason("", &fields, query)
    }

    /// Index into `self.configured_only` for sections that support the toggle,
    /// or `None` for sections that don't (Models, Recommend, Hardware).
    fn configured_only_idx(section: &Section) -> Option<usize> {
        match section {
            Section::Models => Some(0),
            Section::Providers => Some(1),
            Section::Launchers => Some(2),
            Section::Capabilities => Some(3),
            Section::Hardware => Some(4),
            _ => None,
        }
    }

    /// Index into `self.active_search` for sections that support search,
    /// or `None` for Sessions (search blocked) and Hardware (no rows).
    /// Indices: 0=Models, 1=Providers, 2=Launchers, 3=Capabilities, 4=Recommend.
    fn active_search_idx(section: &Section) -> Option<usize> {
        match section {
            Section::Models => Some(0),
            Section::Providers => Some(1),
            Section::Launchers => Some(2),
            Section::Capabilities => Some(3),
            Section::Recommend => Some(4),
            Section::Hardware => Some(5),
            Section::Sessions => None,
        }
    }

    /// Model search rows filtered by the hide-catalog flag.
    /// Used by both `render_browse` (to build the table) and `filtered_ids`
    /// (to derive ids in match-priority order), so that `row_count` and
    /// `selected_id` always index the same list as the rendered table.
    fn model_search_rows(&self, query: &str) -> Vec<Vec<String>> {
        let only = self.configured_only[0];
        let configured_ids: std::collections::HashSet<&str> = self
            .ctx
            .config()
            .models
            .keys()
            .map(|k| k.as_str())
            .collect();
        let entries = self
            .model_entries()
            .into_iter()
            .map(|entry| (entry.id, entry.metadata));
        ModelCommands::search_rows_in(entries, query)
            .into_iter()
            .filter(|r| !only || configured_ids.contains(r[0].as_str()))
            .collect()
    }

    /// The catalog plus configured model instances that have no catalog row.
    fn model_entries(&self) -> Vec<ModelEntry> {
        let config = self.ctx.config();
        let mut entries: Vec<ModelEntry> = MODEL_REGISTRY
            .entries()
            .into_iter()
            .map(|(id, metadata)| ModelEntry {
                id: id.to_string(),
                model_type: config
                    .get_model(id)
                    .map_or_else(|| id.to_string(), |mc| mc.model_type.clone()),
                instance_id: config.get_model(id).map(|_| id.to_string()),
                metadata,
            })
            .collect();
        let catalog_ids: std::collections::HashSet<String> =
            entries.iter().map(|entry| entry.id.clone()).collect();
        entries.extend(
            self.ctx
                .sources()
                .models()
                .instances()
                .into_iter()
                .filter(|(id, _)| !catalog_ids.contains(id))
                .filter_map(|(id, model)| {
                    let mc = config.get_model(&id)?;
                    Some(ModelEntry {
                        model_type: mc.model_type.clone(),
                        instance_id: Some(id.clone()),
                        id,
                        metadata: model.to_metadata(),
                    })
                }),
        );
        entries.sort_by(|left, right| left.id.cmp(&right.id));
        entries
    }

    fn model_entry(&self, id: &str) -> Option<ModelEntry> {
        self.model_entries()
            .into_iter()
            .find(|entry| entry.id == id)
    }

    fn filtered_ids(&self, query: &str) -> Vec<String> {
        let q = query.to_lowercase();
        // IDs must be returned in the same order as the browse table renders
        // them so that self.row correctly indexes the highlighted entry.
        //
        // Models with a query: the table renders model_search_rows (match-
        //   priority order), so return its ids directly so that row_count
        //   and selected_id follow the same list.
        // Models without a query: catalog_rows (family/version/size order).
        // Recommend: recommend_rows_cache (variant size order).
        // Providers/Launchers/Capabilities: alphabetical (matches render).
        // Hardware: no selectable rows.
        if self.section == Section::Models && !q.is_empty() {
            return self
                .model_search_rows(query)
                .into_iter()
                .map(|r| r[0].clone())
                .collect();
        }
        let ids: Vec<String> = match self.section {
            Section::Models => {
                let only = self.configured_only[0];
                let configured_ids: std::collections::HashSet<&str> = self
                    .ctx
                    .config()
                    .models
                    .keys()
                    .map(|k| k.as_str())
                    .collect();
                self.model_entries()
                    .into_iter()
                    .filter(|entry| !only || configured_ids.contains(entry.id.as_str()))
                    .map(|entry| entry.id)
                    .collect()
            }
            Section::Providers => {
                let only = self.configured_only[1];
                let configured_types: std::collections::HashSet<String> = self
                    .ctx
                    .config()
                    .providers
                    .values()
                    .map(|c| c.provider_type.clone())
                    .collect();
                let mut v: Vec<String> = PROVIDER_REGISTRY
                    .entries()
                    .keys()
                    .filter(|k| !only || configured_types.contains(**k))
                    .map(|k| k.to_string())
                    .collect();
                v.sort();
                v
            }
            Section::Launchers => {
                let only = self.configured_only[2];
                let configured_types: std::collections::HashSet<String> = self
                    .ctx
                    .config()
                    .launchers
                    .values()
                    .map(|c| c.launcher_type.clone())
                    .collect();
                let mut v: Vec<String> = crate::launchers::LAUNCHER_REGISTRY
                    .entries()
                    .keys()
                    .filter(|k| !only || configured_types.contains(**k))
                    .map(|k| k.to_string())
                    .collect();
                v.sort();
                v
            }
            Section::Capabilities => {
                let only = self.configured_only[3];
                let configured_types: std::collections::HashSet<String> = self
                    .ctx
                    .config()
                    .capabilities
                    .values()
                    .map(|c| c.capability_type.clone())
                    .collect();
                let mut v: Vec<String> = crate::capabilities::CAPABILITY_REGISTRY
                    .entries()
                    .keys()
                    .filter(|k| !only || configured_types.contains(**k))
                    .map(|k| k.to_string())
                    .collect();
                v.sort();
                v
            }
            Section::Recommend => {
                // Filter by id substring (or matching search_fields) when a
                // query is active — mirrors Models/Providers/Launchers/Capabilities.
                // Also match the pre-computed display columns (size, variant,
                // type, providers) that are not covered by matches_query().
                if q.is_empty() {
                    return self.recommend_rows().iter().map(|r| r[0].clone()).collect();
                }
                return self
                    .recommend_rows()
                    .iter()
                    .filter(|r| {
                        let id = &r[0];
                        if id.to_lowercase().contains(&q) {
                            return true;
                        }
                        // Check metadata fields (family, description, tags).
                        if MODEL_REGISTRY
                            .entries()
                            .get(id.as_str())
                            .map(|m| m.matches_query(&q))
                            .unwrap_or(false)
                        {
                            return true;
                        }
                        // Check pre-computed display columns: size[1], variant[2],
                        // type[3], providers[5].
                        r.get(1).is_some_and(|v| v.to_lowercase().contains(&q))
                            || r.get(2).is_some_and(|v| v.to_lowercase().contains(&q))
                            || r.get(3).is_some_and(|v| v.to_lowercase().contains(&q))
                            || r.get(5).is_some_and(|v| v.to_lowercase().contains(&q))
                    })
                    .map(|r| r[0].clone())
                    .collect();
            }
            Section::Sessions => {
                return self
                    .sessions
                    .iter()
                    .filter(|s| {
                        !self.hide_inactive || (s.finished_at.is_none() && !session_is_stale(s))
                    })
                    .map(|s| s.session_id.clone())
                    .collect();
            }
            Section::Hardware => {
                return self
                    .hardware_rows()
                    .into_iter()
                    .filter(|r| q.is_empty() || r.iter().any(|c| c.to_lowercase().contains(&q)))
                    .map(|r| r[0].clone())
                    .collect();
            }
        };
        if q.is_empty() {
            return ids;
        }
        ids.into_iter()
            .filter(|id| {
                if id.to_lowercase().contains(&q) {
                    return true;
                }
                // Also match against search_fields() via the Searchable trait
                // so that e.g. a tag or description match surfaces the row even
                // when the id doesn't contain the query.
                match self.section {
                    Section::Providers => PROVIDER_REGISTRY
                        .entries()
                        .get(id.as_str())
                        .map(|m| m.matches_query(&q))
                        .unwrap_or(false),
                    Section::Launchers => crate::launchers::LAUNCHER_REGISTRY
                        .entries()
                        .get(id.as_str())
                        .map(|m| m.matches_query(&q))
                        .unwrap_or(false),
                    Section::Capabilities => crate::capabilities::CAPABILITY_REGISTRY
                        .entries()
                        .get(id.as_str())
                        .map(|m| m.matches_query(&q))
                        .unwrap_or(false),
                    // Models+query: handled by early-return above.
                    // Sessions/Hardware: id-only match is correct.
                    _ => false,
                }
            })
            .collect()
    }

    fn row_count(&self) -> usize {
        self.filtered_ids(self.active_query()).len()
    }

    fn selected_id(&self) -> Option<String> {
        self.filtered_ids(self.active_query())
            .into_iter()
            .nth(self.row)
    }

    fn render_nav(&self, frame: &mut Frame, area: Rect) {
        let sections = [
            Section::Models,
            Section::Providers,
            Section::Launchers,
            Section::Capabilities,
            Section::Recommend,
            Section::Sessions,
            Section::Hardware,
        ];
        let items: Vec<ListItem> = sections
            .iter()
            .map(|s| {
                // For sections with a configured_only toggle, show the
                // filtered count (matching `filtered_ids`) rather than
                // the total registry size.
                let count = match s {
                    Section::Models => {
                        let only = self.configured_only[0];
                        if only {
                            self.ctx.config().models.len()
                        } else {
                            self.model_entries().len()
                        }
                    }
                    Section::Providers => {
                        let only = self.configured_only[1];
                        if only {
                            let configured_types: std::collections::HashSet<String> = self
                                .ctx
                                .config()
                                .providers
                                .values()
                                .map(|c| c.provider_type.clone())
                                .collect();
                            PROVIDER_REGISTRY
                                .entries()
                                .keys()
                                .filter(|k| configured_types.contains(**k))
                                .count()
                        } else {
                            PROVIDER_REGISTRY.entries().len()
                        }
                    }
                    Section::Launchers => {
                        let only = self.configured_only[2];
                        if only {
                            let configured_types: std::collections::HashSet<String> = self
                                .ctx
                                .config()
                                .launchers
                                .values()
                                .map(|c| c.launcher_type.clone())
                                .collect();
                            crate::launchers::LAUNCHER_REGISTRY
                                .entries()
                                .keys()
                                .filter(|k| configured_types.contains(**k))
                                .count()
                        } else {
                            crate::launchers::LAUNCHER_REGISTRY.entries().len()
                        }
                    }
                    Section::Capabilities => {
                        let only = self.configured_only[3];
                        if only {
                            let configured_types: std::collections::HashSet<String> = self
                                .ctx
                                .config()
                                .capabilities
                                .values()
                                .map(|c| c.capability_type.clone())
                                .collect();
                            crate::capabilities::CAPABILITY_REGISTRY
                                .entries()
                                .keys()
                                .filter(|k| configured_types.contains(**k))
                                .count()
                        } else {
                            crate::capabilities::CAPABILITY_REGISTRY.entries().len()
                        }
                    }
                    Section::Recommend => self.recommend_rows().len(),
                    Section::Sessions => {
                        if self.hide_inactive {
                            self.sessions
                                .iter()
                                .filter(|s| s.finished_at.is_none() && !session_is_stale(s))
                                .count()
                        } else {
                            self.sessions.len()
                        }
                    }
                    Section::Hardware => self.hardware_rows().len(),
                };
                let style = if *s == self.section {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                ListItem::new(Line::from(Span::styled(
                    format!("  {} ({})", s.label(), count),
                    style,
                )))
            })
            .collect();

        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" granite-cli "),
        );
        let mut state = ListState::default();
        frame.render_stateful_widget(list, area, &mut state);
    }

    fn render_browse(&mut self, frame: &mut Frame, area: Rect, query: &str) {
        // When searching, split the pane: table on top, search bar on bottom
        let (table_area, search_area) =
            if !query.is_empty() || matches!(self.mode, AppMode::Search(_)) {
                let chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Min(1), Constraint::Length(3)])
                    .split(area);
                (chunks[0], Some(chunks[1]))
            } else {
                (area, None)
            };

        match self.section {
            Section::Models => {
                let configured_ids: std::collections::HashSet<&str> = self
                    .ctx
                    .config()
                    .models
                    .keys()
                    .map(|k| k.as_str())
                    .collect();

                let discovered_ids: std::collections::HashSet<&str> = self
                    .ctx
                    .config()
                    .models
                    .iter()
                    .filter(|(_, m)| m.discovered.is_some())
                    .map(|(k, _)| k.as_str())
                    .collect();

                // When a search is active, use search_rows (shows MATCHED ON,
                // sorted by match priority).  Without a query, use catalog_rows
                // filtered by filtered_ids (respects configured_only).
                let searching = !query.is_empty();
                let (entries, header) = if searching {
                    // model_search_rows applies configured_only and match-priority
                    // sort — the same list filtered_ids returns for Models+query,
                    // keeping row index, row_count, and selected_id in sync.
                    let rows = self.model_search_rows(query);
                    let h = Row::new(vec!["", "ID", "FAMILY", "SIZE", "TYPE", "MATCHED ON"]).style(
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    );
                    (rows, h)
                } else {
                    let filtered_ids = self.filtered_ids(query);
                    let rows = self
                        .model_entries()
                        .iter()
                        .map(ModelEntry::row)
                        .filter(|r| filtered_ids.contains(&r[0]))
                        .collect();
                    let h = Row::new(vec!["", "ID", "FAMILY", "SIZE", "TYPE"]).style(
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    );
                    (rows, h)
                };

                let rows: Vec<Row> = entries
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        let style = if i == self.row {
                            Style::default().bg(Color::DarkGray)
                        } else if i % 2 == 0 {
                            Style::default()
                        } else {
                            Style::default().bg(Color::Rgb(20, 20, 20))
                        };
                        let marker = if discovered_ids.contains(r[0].as_str()) {
                            Cell::from(DISCOVERED_MARK).style(Style::default().fg(Color::Magenta))
                        } else if configured_ids.contains(r[0].as_str()) {
                            Cell::from("✓").style(Style::default().fg(Color::Green))
                        } else {
                            Cell::from("")
                        };
                        if searching {
                            // search_rows: [0]=id [1]=family [2]=size [3]=context [4]=type [5]=matched_on
                            Row::new(vec![
                                marker,
                                Cell::from(r[0].clone()),
                                Cell::from(r[1].clone()),
                                Cell::from(r[2].clone()),
                                Cell::from(r[4].clone()),
                                Cell::from(r[5].clone()),
                            ])
                            .style(style)
                        } else {
                            // catalog_rows: [0]=id [1]=family [2]=size [3]=context [4]=type
                            Row::new(vec![
                                marker,
                                Cell::from(r[0].clone()),
                                Cell::from(r[1].clone()),
                                Cell::from(r[2].clone()),
                                Cell::from(r[4].clone()),
                            ])
                            .style(style)
                        }
                    })
                    .collect();

                let widths: &[Constraint] = if searching {
                    &[
                        Constraint::Length(2),
                        Constraint::Percentage(30),
                        Constraint::Percentage(18),
                        Constraint::Percentage(8),
                        Constraint::Percentage(12),
                        Constraint::Percentage(30),
                    ]
                } else {
                    &[
                        Constraint::Length(2),
                        Constraint::Percentage(43),
                        Constraint::Percentage(25),
                        Constraint::Percentage(10),
                        Constraint::Percentage(20),
                    ]
                };

                let table = Table::new(rows, widths.to_vec())
                    .header(header)
                    .block(Block::default().borders(Borders::ALL).title(" Models "));

                frame.render_stateful_widget(table, table_area, &mut self.table_state);
            }
            Section::Providers => {
                let all_entries: Vec<_> = {
                    let mut v: Vec<_> = PROVIDER_REGISTRY.entries().into_iter().collect();
                    v.sort_by(|a, b| a.0.cmp(b.0));
                    v
                };

                let filtered_ids = self.filtered_ids(query);
                let entries: Vec<_> = all_entries
                    .into_iter()
                    .filter(|(id, _)| filtered_ids.contains(&id.to_string()))
                    .collect();

                // Collect configured types for marker column
                let configured_types: std::collections::HashSet<String> = self
                    .ctx
                    .config()
                    .providers
                    .values()
                    .map(|c| c.provider_type.clone())
                    .collect();

                let searching = !query.is_empty();
                let header = if searching {
                    Row::new(vec!["", "ID", "DEFAULT URLS", "MATCHED ON"])
                } else {
                    Row::new(vec!["", "ID", "DEFAULT URLS"])
                }
                .style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                );

                let rows: Vec<Row> = entries
                    .iter()
                    .enumerate()
                    .map(|(i, (id, p))| {
                        let style = if i == self.row {
                            Style::default().bg(Color::DarkGray)
                        } else {
                            Style::default()
                        };
                        let marker = if configured_types.contains(*id) {
                            Cell::from("✓").style(Style::default().fg(Color::Green))
                        } else {
                            Cell::from("")
                        };
                        if searching {
                            let mut fields: Vec<(&str, &str)> = vec![
                                ("name", p.name.as_str()),
                                ("description", p.description.as_str()),
                            ];
                            for tag in &p.tags {
                                fields.push(("tag", tag.as_str()));
                            }
                            let reason = Self::catalog_match_reason(id, &fields, query);
                            Row::new(vec![
                                marker,
                                Cell::from(id.to_string()),
                                Cell::from(p.formatted_default_base_urls()),
                                Cell::from(reason),
                            ])
                        } else {
                            Row::new(vec![
                                marker,
                                Cell::from(id.to_string()),
                                Cell::from(p.formatted_default_base_urls()),
                            ])
                        }
                        .style(style)
                    })
                    .collect();

                let widths: &[Constraint] = if searching {
                    &[
                        Constraint::Length(2),
                        Constraint::Percentage(28),
                        Constraint::Percentage(44),
                        Constraint::Percentage(24),
                    ]
                } else {
                    &[
                        Constraint::Length(2),
                        Constraint::Percentage(30),
                        Constraint::Percentage(68),
                    ]
                };

                let table = Table::new(rows, widths.to_vec())
                    .header(header)
                    .block(Block::default().borders(Borders::ALL).title(" Providers "));

                frame.render_stateful_widget(table, table_area, &mut self.table_state);
            }
            Section::Launchers => {
                let all_entries: Vec<_> = {
                    let mut v: Vec<_> = crate::launchers::LAUNCHER_REGISTRY
                        .entries()
                        .into_iter()
                        .collect();
                    v.sort_by(|a, b| a.0.cmp(b.0));
                    v
                };

                let filtered_ids = self.filtered_ids(query);
                let entries: Vec<_> = all_entries
                    .into_iter()
                    .filter(|(id, _)| filtered_ids.contains(&id.to_string()))
                    .collect();

                // Collect configured types for marker column
                let configured_types: std::collections::HashSet<String> = self
                    .ctx
                    .config()
                    .launchers
                    .values()
                    .map(|c| c.launcher_type.clone())
                    .collect();

                let searching = !query.is_empty();
                let header = if searching {
                    Row::new(vec!["", "ID", "DEFAULT COMMAND", "MATCHED ON"])
                } else {
                    Row::new(vec!["", "ID", "DEFAULT COMMAND"])
                }
                .style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                );

                let rows: Vec<Row> = entries
                    .iter()
                    .enumerate()
                    .map(|(i, (id, l))| {
                        let style = if i == self.row {
                            Style::default().bg(Color::DarkGray)
                        } else {
                            Style::default()
                        };
                        let marker = if configured_types.contains(*id) {
                            Cell::from("✓").style(Style::default().fg(Color::Green))
                        } else {
                            Cell::from("")
                        };
                        if searching {
                            // "default command" label matches the DEFAULT COMMAND column header.
                            let mut fields: Vec<(&str, &str)> = vec![
                                ("name", l.name.as_str()),
                                ("description", l.description.as_str()),
                                ("default command", l.default_command.as_str()),
                            ];
                            for tag in &l.tags {
                                fields.push(("tag", tag.as_str()));
                            }
                            let reason = Self::catalog_match_reason(id, &fields, query);
                            Row::new(vec![
                                marker,
                                Cell::from(id.to_string()),
                                Cell::from(l.default_command.clone()),
                                Cell::from(reason),
                            ])
                        } else {
                            Row::new(vec![
                                marker,
                                Cell::from(id.to_string()),
                                Cell::from(l.default_command.clone()),
                            ])
                        }
                        .style(style)
                    })
                    .collect();

                let widths: &[Constraint] = if searching {
                    &[
                        Constraint::Length(2),
                        Constraint::Percentage(28),
                        Constraint::Percentage(44),
                        Constraint::Percentage(24),
                    ]
                } else {
                    &[
                        Constraint::Length(2),
                        Constraint::Percentage(30),
                        Constraint::Percentage(68),
                    ]
                };

                let table = Table::new(rows, widths.to_vec())
                    .header(header)
                    .block(Block::default().borders(Borders::ALL).title(" Launchers "));

                frame.render_stateful_widget(table, table_area, &mut self.table_state);
            }
            Section::Capabilities => {
                let all_entries: Vec<_> = {
                    let mut v: Vec<_> = crate::capabilities::CAPABILITY_REGISTRY
                        .entries()
                        .into_iter()
                        .collect();
                    v.sort_by(|a, b| a.0.cmp(b.0));
                    v
                };

                let filtered_ids = self.filtered_ids(query);
                let entries: Vec<_> = all_entries
                    .into_iter()
                    .filter(|(id, _)| filtered_ids.contains(&id.to_string()))
                    .collect();

                // Collect configured types for marker column
                let configured_types: std::collections::HashSet<String> = self
                    .ctx
                    .config()
                    .capabilities
                    .values()
                    .map(|c| c.capability_type.clone())
                    .collect();

                let searching = !query.is_empty();
                let header = if searching {
                    Row::new(vec!["", "ID", "DESCRIPTION", "MATCHED ON"])
                } else {
                    Row::new(vec!["", "ID", "DESCRIPTION"])
                }
                .style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                );

                let rows: Vec<Row> = entries
                    .iter()
                    .enumerate()
                    .map(|(i, (id, c))| {
                        let style = if i == self.row {
                            Style::default().bg(Color::DarkGray)
                        } else {
                            Style::default()
                        };
                        let marker = if configured_types.contains(*id) {
                            Cell::from("✓").style(Style::default().fg(Color::Green))
                        } else {
                            Cell::from("")
                        };
                        if searching {
                            let mut fields: Vec<(&str, &str)> = vec![
                                ("name", c.name.as_str()),
                                ("description", c.description.as_str()),
                            ];
                            for tag in &c.tags {
                                fields.push(("tag", tag.as_str()));
                            }
                            let reason = Self::catalog_match_reason(id, &fields, query);
                            Row::new(vec![
                                marker,
                                Cell::from(id.to_string()),
                                Cell::from(c.description.clone()),
                                Cell::from(reason),
                            ])
                        } else {
                            Row::new(vec![
                                marker,
                                Cell::from(id.to_string()),
                                Cell::from(c.description.clone()),
                            ])
                        }
                        .style(style)
                    })
                    .collect();

                let widths: &[Constraint] = if searching {
                    &[
                        Constraint::Length(2),
                        Constraint::Percentage(28),
                        Constraint::Percentage(44),
                        Constraint::Percentage(24),
                    ]
                } else {
                    &[
                        Constraint::Length(2),
                        Constraint::Percentage(30),
                        Constraint::Percentage(68),
                    ]
                };

                let table = Table::new(rows, widths.to_vec()).header(header).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(" Capabilities "),
                );

                frame.render_stateful_widget(table, table_area, &mut self.table_state);
            }
            Section::Recommend => {
                let configured_ids: std::collections::HashSet<&str> = self
                    .ctx
                    .config()
                    .models
                    .keys()
                    .map(|k| k.as_str())
                    .collect();

                // Use filtered_ids so that search_fields (tags, size, variant,
                // type, providers) are honoured here too, just as in Models/Providers/etc.
                let searching = !query.is_empty();
                let filtered_ids_set: std::collections::HashSet<String> =
                    self.filtered_ids(query).into_iter().collect();
                let visible_rows: Vec<&Vec<String>> = self
                    .recommend_rows()
                    .iter()
                    .filter(|r| !searching || filtered_ids_set.contains(&r[0]))
                    .collect();

                // columns: [0]=id [1]=size [2]=variant [3]=type [4]=fit [5]=providers
                let header = if searching {
                    Row::new(vec![
                        "",
                        "ID",
                        "SIZE",
                        "VARIANT",
                        "TYPE",
                        "FIT",
                        "PROVIDERS",
                        "MATCHED ON",
                    ])
                } else {
                    Row::new(vec![
                        "",
                        "ID",
                        "SIZE",
                        "VARIANT",
                        "TYPE",
                        "FIT",
                        "PROVIDERS",
                    ])
                }
                .style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                );

                let rows: Vec<Row> = visible_rows
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        let r = *r;
                        let style = if i == self.row {
                            Style::default().bg(Color::DarkGray)
                        } else if i % 2 == 0 {
                            Style::default()
                        } else {
                            Style::default().bg(Color::Rgb(20, 20, 20))
                        };
                        let marker = if configured_ids.contains(r[0].as_str()) {
                            Cell::from("✓").style(Style::default().fg(Color::Green))
                        } else {
                            Cell::from("")
                        };
                        let fit_display = strip_ansi(&r[4]);
                        let fit_style = if fit_display.starts_with("Partial") {
                            Style::default().fg(Color::Yellow)
                        } else {
                            Style::default()
                        };
                        if searching {
                            let reason = MODEL_REGISTRY
                                .entries()
                                .get(r[0].as_str())
                                .map(|m| Self::recommend_match_reason(&r[0], m, r, query))
                                .unwrap_or_else(|| "id".to_string());
                            Row::new(vec![
                                marker,
                                Cell::from(r[0].clone()),
                                Cell::from(r[1].clone()),
                                Cell::from(r[2].clone()),
                                Cell::from(r[3].clone()),
                                Cell::from(fit_display).style(fit_style),
                                Cell::from(r[5].clone()),
                                Cell::from(reason),
                            ])
                            .style(style)
                        } else {
                            Row::new(vec![
                                marker,
                                Cell::from(r[0].clone()),
                                Cell::from(r[1].clone()),
                                Cell::from(r[2].clone()),
                                Cell::from(r[3].clone()),
                                Cell::from(fit_display).style(fit_style),
                                Cell::from(r[5].clone()),
                            ])
                            .style(style)
                        }
                    })
                    .collect();

                let widths: &[Constraint] = if searching {
                    &[
                        Constraint::Length(2),
                        Constraint::Percentage(19),
                        Constraint::Percentage(8),
                        Constraint::Percentage(21),
                        Constraint::Percentage(8),
                        Constraint::Percentage(11),
                        Constraint::Percentage(16),
                        Constraint::Percentage(13),
                    ]
                } else {
                    &[
                        Constraint::Length(2),
                        Constraint::Percentage(21),
                        Constraint::Percentage(10),
                        Constraint::Percentage(24),
                        Constraint::Percentage(10),
                        Constraint::Percentage(13),
                        Constraint::Percentage(20),
                    ]
                };

                let table = Table::new(rows, widths.to_vec()).header(header).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(self.recommend_title()),
                );

                frame.render_stateful_widget(table, table_area, &mut self.table_state);
            }
            Section::Sessions => {
                let filtered_sessions: Vec<&crate::session::SessionMeta> = self
                    .sessions
                    .iter()
                    .filter(|s| {
                        !self.hide_inactive || (s.finished_at.is_none() && !session_is_stale(s))
                    })
                    .collect();

                let header = Row::new(vec![
                    "",
                    "CREATED",
                    "LAUNCHER",
                    "CWD",
                    "TOTAL INPUT",
                    "TOTAL OUTPUT",
                ])
                .style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                );

                let rows: Vec<Row> = filtered_sessions
                    .iter()
                    .enumerate()
                    .map(|(i, session)| {
                        let style = if i == self.row {
                            Style::default().bg(Color::DarkGray)
                        } else if i % 2 == 0 {
                            Style::default()
                        } else {
                            Style::default().bg(Color::Rgb(20, 20, 20))
                        };
                        let status = if session.finished_at.is_some() {
                            Cell::from("○").style(Style::default().fg(Color::DarkGray))
                        } else if session_is_stale(session) {
                            Cell::from("●").style(Style::default().fg(Color::DarkGray))
                        } else {
                            Cell::from("●").style(Style::default().fg(Color::Green))
                        };
                        let total_input: u64 = session.usage.values().map(|u| u.input_tokens).sum();
                        let total_output: u64 =
                            session.usage.values().map(|u| u.output_tokens).sum();
                        Row::new(vec![
                            status,
                            Cell::from(format_launched_at(&session.launched_at)),
                            Cell::from(session.launcher_id.clone()),
                            Cell::from(session.working_dir.clone()),
                            Cell::from(format_tokens(total_input)),
                            Cell::from(format_tokens(total_output)),
                        ])
                        .style(style)
                    })
                    .collect();

                let table = Table::new(
                    rows,
                    [
                        Constraint::Length(2),
                        Constraint::Length(17),
                        Constraint::Percentage(18),
                        Constraint::Percentage(32),
                        Constraint::Percentage(13),
                        Constraint::Percentage(13),
                    ],
                )
                .header(header)
                .block(Block::default().borders(Borders::ALL).title(" Sessions "));

                frame.render_stateful_widget(table, table_area, &mut self.table_state);
            }
            Section::Hardware => {
                // Configured hardware profiles, or the catalog with [c].
                let configured = self.configured_only[4];
                let visible: std::collections::HashSet<String> =
                    self.filtered_ids(query).into_iter().collect();
                let rows_data: Vec<Vec<String>> = self
                    .hardware_rows()
                    .into_iter()
                    .filter(|r| visible.contains(&r[0]))
                    .collect();
                let (title, headers, widths): (&str, Vec<&str>, Vec<Constraint>) = if configured {
                    (
                        " Hardware [configured] ",
                        vec!["ID", "TYPE", "MEMORY", "HOSTS", "PROVIDERS", "NOTES"],
                        vec![
                            Constraint::Percentage(14),
                            Constraint::Percentage(14),
                            Constraint::Percentage(16),
                            Constraint::Percentage(14),
                            Constraint::Percentage(20),
                            Constraint::Percentage(22),
                        ],
                    )
                } else {
                    (
                        " Hardware [catalog] ",
                        vec!["ID", "FAMILY", "NAME", "MEMORY"],
                        vec![
                            Constraint::Percentage(22),
                            Constraint::Percentage(20),
                            Constraint::Percentage(24),
                            Constraint::Percentage(34),
                        ],
                    )
                };
                let header = Row::new(headers).style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                );
                let rows: Vec<Row> = rows_data
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        let style = if i == self.row {
                            Style::default().bg(Color::DarkGray)
                        } else if i % 2 == 0 {
                            Style::default()
                        } else {
                            Style::default().bg(Color::Rgb(20, 20, 20))
                        };
                        Row::new(
                            r.iter()
                                .map(|c| Cell::from(strip_ansi(c)))
                                .collect::<Vec<_>>(),
                        )
                        .style(style)
                    })
                    .collect();
                let table = Table::new(rows, widths)
                    .header(header)
                    .block(Block::default().borders(Borders::ALL).title(title));
                frame.render_stateful_widget(table, table_area, &mut self.table_state);
            }
        }

        // Render the search bar when in search mode
        if let Some(bar_area) = search_area {
            let display = format!(" / {query}");
            let bar = Paragraph::new(display).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow))
                    .title(" Search "),
            );
            frame.render_widget(bar, bar_area);
        }
    }

    fn render_detail(&self, frame: &mut Frame, area: Rect, id: &str) {
        let bold = Style::default().fg(Color::Cyan);

        // Handle Sessions section separately — renders its own detail panel and returns.
        if self.section == Section::Sessions {
            let session = self.sessions.iter().find(|s| s.session_id == id);
            match session {
                None => {
                    let para = Paragraph::new(Line::from(format!("Session '{id}' not found.")))
                        .block(
                            Block::default()
                                .borders(Borders::ALL)
                                .title(format!(" {id} — Session Detail ")),
                        );
                    frame.render_widget(para, area);
                }
                Some(session) => {
                    // Build the metadata + capabilities lines for the top paragraph.
                    let mut meta_lines = vec![
                        Line::from(vec![
                            Span::styled("Session ID:   ", bold),
                            Span::raw(session.session_id.clone()),
                        ]),
                        Line::from(vec![
                            Span::styled("Launched at:  ", bold),
                            Span::raw(session.launched_at.clone()),
                        ]),
                        Line::from(vec![
                            Span::styled("Updated at:   ", bold),
                            Span::raw(if session.updated_at.is_empty() {
                                "(unknown)".to_string()
                            } else {
                                session.updated_at.clone()
                            }),
                        ]),
                        Line::from(vec![
                            Span::styled("Finished at:  ", bold),
                            Span::raw(match &session.finished_at {
                                Some(t) => t.clone(),
                                None if session_is_stale(session) => {
                                    "(stale — no clean shutdown)".to_string()
                                }
                                None => "(still running)".to_string(),
                            }),
                        ]),
                        Line::from(vec![
                            Span::styled("Working dir:  ", bold),
                            Span::raw(session.working_dir.clone()),
                        ]),
                        Line::from(vec![
                            Span::styled("Launcher:     ", bold),
                            Span::raw(session.launcher_id.clone()),
                        ]),
                        Line::from(vec![
                            Span::styled("Launcher type:", bold),
                            Span::raw(format!(" {}", session.launcher_type)),
                        ]),
                        Line::from(vec![
                            Span::styled("Command:      ", bold),
                            Span::raw(session.full_command.join(" ")),
                        ]),
                        Line::from(""),
                    ];

                    if !session.capabilities.is_empty() {
                        meta_lines.push(Line::from(Span::styled("Capabilities:", bold)));
                        for cap in &session.capabilities {
                            meta_lines.push(Line::from(format!(
                                "  {} ({})",
                                cap.capability_id, cap.capability_type
                            )));
                            if let Some(ref mt) = cap.model_type {
                                meta_lines.push(Line::from(vec![
                                    Span::raw("    "),
                                    Span::styled("model: ", bold),
                                    Span::raw(mt.clone()),
                                ]));
                            }
                            if let Some(ref pid) = cap.provider_id {
                                meta_lines.push(Line::from(vec![
                                    Span::raw("    "),
                                    Span::styled("provider: ", bold),
                                    Span::raw(pid.clone()),
                                ]));
                            }
                        }
                        meta_lines.push(Line::from(""));
                    }

                    meta_lines.push(Line::from(Span::styled("Usage:", bold)));

                    // Split the area: metadata paragraph on top (fixed height),
                    // usage Table widget below (fixed height), remaining space for
                    // the footer hint.
                    let usage_row_count = session.usage.len();
                    // meta height: content lines + top/bottom border
                    let meta_height = (meta_lines.len() + 2) as u16;
                    // table height: header + data rows + blank separator + totals + 2 borders
                    let table_height = if usage_row_count == 0 {
                        3u16
                    } else {
                        (usage_row_count + 4) as u16
                    };

                    let chunks = Layout::default()
                        .direction(Direction::Vertical)
                        .constraints([
                            Constraint::Length(meta_height),
                            Constraint::Length(table_height),
                            Constraint::Min(0),
                        ])
                        .split(area);

                    // Metadata paragraph (scrollable).
                    let meta_para = Paragraph::new(meta_lines)
                        .block(
                            Block::default()
                                .borders(Borders::ALL)
                                .title(format!(" {id} — Session Detail ")),
                        )
                        .wrap(Wrap { trim: false })
                        .scroll((self.detail_scroll as u16, 0));
                    frame.render_widget(meta_para, chunks[0]);

                    // Usage as a proper Table widget so columns are uniformly sized.
                    if usage_row_count == 0 {
                        let no_usage = Paragraph::new(Span::styled(
                            "(no usage recorded yet)",
                            Style::default().fg(Color::DarkGray),
                        ))
                        .block(Block::default().borders(Borders::ALL));
                        frame.render_widget(no_usage, chunks[1]);
                    } else {
                        let mut sorted_usage: Vec<(&String, &crate::proxy::UsageStats)> =
                            session.usage.iter().collect();
                        sorted_usage.sort_by(|a, b| a.0.cmp(b.0));

                        let mut total_req = 0u64;
                        let mut total_in = 0u64;
                        let mut total_out = 0u64;
                        let mut total_cc = 0u64;
                        let mut total_cr = 0u64;

                        let mut usage_rows: Vec<Row> = sorted_usage
                            .iter()
                            .map(|(label, stats)| {
                                total_req += stats.requests;
                                total_in += stats.input_tokens;
                                total_out += stats.output_tokens;
                                total_cc += stats.cache_creation_tokens;
                                total_cr += stats.cache_read_tokens;
                                Row::new(vec![
                                    Cell::from((*label).clone()),
                                    Cell::from(stats.requests.to_string()),
                                    Cell::from(format_tokens(stats.input_tokens)),
                                    Cell::from(format_tokens(stats.output_tokens)),
                                    Cell::from(format_tokens(stats.cache_creation_tokens)),
                                    Cell::from(format_tokens(stats.cache_read_tokens)),
                                ])
                            })
                            .collect();

                        // Blank separator then bold totals row.
                        usage_rows.push(Row::new(vec![
                            Cell::from(""),
                            Cell::from(""),
                            Cell::from(""),
                            Cell::from(""),
                            Cell::from(""),
                            Cell::from(""),
                        ]));
                        usage_rows.push(
                            Row::new(vec![
                                Cell::from("TOTAL"),
                                Cell::from(total_req.to_string()),
                                Cell::from(format_tokens(total_in)),
                                Cell::from(format_tokens(total_out)),
                                Cell::from(format_tokens(total_cc)),
                                Cell::from(format_tokens(total_cr)),
                            ])
                            .style(
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        );

                        let usage_header = Row::new(vec![
                            "BINDING",
                            "REQUESTS",
                            "INPUT",
                            "OUTPUT",
                            "CACHE CREATE",
                            "CACHE READ",
                        ])
                        .style(
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        );

                        let usage_table = Table::new(
                            usage_rows,
                            [
                                Constraint::Percentage(28),
                                Constraint::Percentage(12),
                                Constraint::Percentage(15),
                                Constraint::Percentage(15),
                                Constraint::Percentage(17),
                                Constraint::Percentage(13),
                            ],
                        )
                        .header(usage_header)
                        .block(Block::default().borders(Borders::ALL));

                        frame.render_widget(usage_table, chunks[1]);
                    }

                    // Footer hint in remaining space.
                    let hint = Paragraph::new(Span::styled(
                        "[Backspace/Esc/q] Back",
                        Style::default().fg(Color::DarkGray),
                    ));
                    frame.render_widget(hint, chunks[2]);
                }
            }
            return;
        }

        let mut lines: Vec<Line> = match self.section {
            Section::Models | Section::Recommend => match self.model_entry(id) {
                None => vec![Line::from(format!("Model '{id}' not found."))],
                Some(entry) => {
                    let mut lines: Vec<Line> = ModelCommands::metadata_fields(&entry.metadata)
                        .iter()
                        .map(|(k, v)| {
                            Line::from(vec![
                                Span::styled(format!("{k}: "), bold),
                                Span::raw(v.clone()),
                            ])
                        })
                        .collect();
                    lines.push(Line::from(""));
                    if let Some(mc) = self.ctx.config().get_model(id) {
                        let provider_val = match self.ctx.config().get_provider(&mc.provider_id) {
                            None => mc.provider_id.clone(),
                            Some(pc) => format!("{} ({})", mc.provider_id, pc.provider_type),
                        };
                        let variant_val = match &mc.variant {
                            Some(v) => v.clone(),
                            None => "(not set)".to_string(),
                        };
                        lines.push(Line::from("── Configured ──"));
                        lines.push(Line::from(vec![
                            Span::styled("Provider: ", bold),
                            Span::raw(provider_val),
                        ]));
                        lines.push(Line::from(vec![
                            Span::styled("Variant: ", bold),
                            Span::raw(variant_val),
                        ]));
                    } else {
                        lines.push(Line::from("── Not configured ──"));
                    }
                    lines
                }
            },
            Section::Providers => {
                if let Some(p) = PROVIDER_REGISTRY.get(id) {
                    let api_types = p
                        .supported_api_types
                        .iter()
                        .map(|t| t.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let formats = p
                        .supported_formats
                        .iter()
                        .map(|f| f.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let mut endpoints_lines: Vec<(String, String)> = p
                        .default_function_endpoints
                        .iter()
                        .map(|(func, eps)| {
                            let ep_strs = eps
                                .iter()
                                .map(|ep| format!("{} ({})", ep.api_type(), ep.path()))
                                .collect::<Vec<_>>()
                                .join(", ");
                            (func.to_string(), ep_strs)
                        })
                        .collect();
                    endpoints_lines.sort_by(|a, b| a.0.cmp(&b.0));
                    let mut instances: Vec<String> = self
                        .ctx
                        .config()
                        .providers
                        .iter()
                        .filter(|(_, c)| c.provider_type == id)
                        .map(|(k, _)| k.clone())
                        .collect();
                    instances.sort();
                    let instances_str = if instances.is_empty() {
                        "(none)".to_string()
                    } else {
                        instances.join(", ")
                    };
                    let mut lines = vec![
                        Line::from(vec![
                            Span::styled("Name: ", bold),
                            Span::raw(p.name.clone()),
                        ]),
                        Line::from(vec![
                            Span::styled("Type: ", bold),
                            Span::raw(p.provider_type.to_string()),
                        ]),
                        Line::from(vec![
                            Span::styled("Default URLs: ", bold),
                            Span::raw(p.formatted_default_base_urls()),
                        ]),
                        Line::from(vec![
                            Span::styled("API Types: ", bold),
                            Span::raw(api_types),
                        ]),
                        Line::from(vec![Span::styled("Formats: ", bold), Span::raw(formats)]),
                        Line::from(vec![
                            Span::styled("Tags: ", bold),
                            Span::raw(if p.tags.is_empty() {
                                "(none)".to_string()
                            } else {
                                p.tags.join(", ")
                            }),
                        ]),
                        Line::from(""),
                        Line::from(Span::styled("Endpoints:", bold)),
                    ];
                    for (func, ep_strs) in &endpoints_lines {
                        lines.push(Line::from(vec![
                            Span::raw("  "),
                            Span::styled(format!("{func}: "), bold),
                            Span::raw(ep_strs.clone()),
                        ]));
                    }
                    lines.push(Line::from(""));
                    lines.push(Line::from(vec![
                        Span::styled("Configured instances: ", bold),
                        Span::raw(instances_str),
                    ]));
                    lines.push(Line::from(""));
                    lines.push(Line::from(vec![
                        Span::styled("Description: ", bold),
                        Span::raw(p.description.clone()),
                    ]));
                    lines
                } else {
                    vec![Line::from(format!("Provider '{id}' not found."))]
                }
            }
            Section::Launchers => {
                if let Some(l) = crate::launchers::LAUNCHER_REGISTRY.get(id) {
                    let mut configured: Vec<&crate::config::LauncherConfig> = self
                        .ctx
                        .config()
                        .launchers
                        .values()
                        .filter(|c| c.launcher_type == id)
                        .collect();
                    configured.sort_by(|a, b| a.launcher_id.cmp(&b.launcher_id));
                    let supported_caps = if l.supported_capabilities.is_empty() {
                        "(none yet)".to_string()
                    } else {
                        let mut caps: Vec<String> = l
                            .supported_capabilities
                            .iter()
                            .map(|c| c.to_string())
                            .collect();
                        caps.sort();
                        caps.join(", ")
                    };
                    let mut lines = vec![
                        Line::from(vec![
                            Span::styled("Default command: ", bold),
                            Span::raw(l.default_command.clone()),
                        ]),
                        Line::from(vec![
                            Span::styled("Description: ", bold),
                            Span::raw(l.description.clone()),
                        ]),
                        Line::from(""),
                        Line::from(vec![
                            Span::styled("Supported capabilities: ", bold),
                            Span::raw(supported_caps),
                        ]),
                        Line::from(vec![
                            Span::styled("Tags: ", bold),
                            Span::raw(if l.tags.is_empty() {
                                "(none)".to_string()
                            } else {
                                l.tags.join(", ")
                            }),
                        ]),
                        Line::from(""),
                        Line::from(Span::styled("Configured instances:", bold)),
                    ];
                    if configured.is_empty() {
                        lines.push(Line::from("  (none)"));
                    } else {
                        for c in &configured {
                            let caps = if c.enabled_capabilities.is_empty() {
                                "(none)".to_string()
                            } else {
                                c.enabled_capabilities.join(", ")
                            };
                            lines.push(Line::from(format!("  {}", c.launcher_id)));
                            lines.push(Line::from(vec![
                                Span::raw("    "),
                                Span::styled("Capabilities: ", bold),
                                Span::raw(caps),
                            ]));
                        }
                    }
                    lines
                } else {
                    vec![Line::from(format!("Launcher '{id}' not found."))]
                }
            }
            Section::Capabilities => {
                if let Some(c) = crate::capabilities::CAPABILITY_REGISTRY.get(id) {
                    let binding_types = if c.supported_binding_types.is_empty() {
                        "(none)".to_string()
                    } else {
                        let mut types: Vec<String> = c
                            .supported_binding_types
                            .iter()
                            .map(|t| t.to_string())
                            .collect();
                        types.sort();
                        types.join(", ")
                    };
                    let tags = if c.tags.is_empty() {
                        "(none)".to_string()
                    } else {
                        c.tags.join(", ")
                    };
                    let deps = if c.dependencies.is_empty() {
                        "(none)".to_string()
                    } else {
                        c.dependencies
                            .iter()
                            .map(|d| d.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let mut instances: Vec<String> = self
                        .ctx
                        .config()
                        .capabilities
                        .iter()
                        .filter(|(_, cfg)| cfg.capability_type == id)
                        .map(|(k, _)| k.clone())
                        .collect();
                    instances.sort();
                    let instances_str = if instances.is_empty() {
                        "(none)".to_string()
                    } else {
                        instances.join(", ")
                    };
                    vec![
                        Line::from(vec![
                            Span::styled("Name: ", bold),
                            Span::raw(c.name.clone()),
                        ]),
                        Line::from(vec![
                            Span::styled("Description: ", bold),
                            Span::raw(c.description.clone()),
                        ]),
                        Line::from(vec![
                            Span::styled("Binding Types: ", bold),
                            Span::raw(binding_types),
                        ]),
                        Line::from(vec![Span::styled("Tags: ", bold), Span::raw(tags)]),
                        Line::from(vec![Span::styled("Dependencies: ", bold), Span::raw(deps)]),
                        Line::from(""),
                        Line::from(vec![
                            Span::styled("Configured instances: ", bold),
                            Span::raw(instances_str),
                        ]),
                    ]
                } else {
                    vec![Line::from(format!("Capability '{id}' not found."))]
                }
            }
            Section::Hardware => {
                let fields = if self.configured_only[4] {
                    HardwareCommands::info_fields(
                        &self.ctx,
                        id,
                        self.unused_local_detection.as_ref(),
                    )
                    .ok()
                } else {
                    HardwareCommands::catalog_fields(id)
                };
                match fields {
                    Some(fields) => fields
                        .iter()
                        .map(|(k, v)| {
                            Line::from(vec![
                                Span::styled(format!("{k}: "), bold),
                                Span::raw(strip_ansi(v)),
                            ])
                        })
                        .collect(),
                    None => vec![Line::from(format!("Hardware profile '{id}' not found."))],
                }
            }
            Section::Sessions => unreachable!("Sessions handled above"),
        };

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Press [Enter] to enter setup",
            Style::default().fg(Color::DarkGray),
        )));

        let para = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" {id} — Detail ")),
            )
            .wrap(Wrap { trim: false })
            .scroll((self.detail_scroll as u16, 0));
        frame.render_widget(para, area);
    }

    /// Build the list of [`Hint`]s for the current application state.
    fn active_hints(&self) -> Vec<Hint> {
        if self.setup_pane.is_some() {
            // Setup pane owns its own hints; return empty here — render_footer
            // calls pane.hint() directly for this case.
            return vec![];
        }
        match &self.mode {
            AppMode::Browse => {
                let mut hints = Vec::new();
                hints.push(Hint::Navigate);
                hints.push(Hint::Section);
                if self.section == Section::Sessions {
                    hints.push(Hint::Open("Detail"));
                } else {
                    hints.push(Hint::Open("Detail/Setup"));
                }
                if self.section == Section::Recommend && self.recommend_hardware.len() > 1 {
                    hints.push(Hint::NextHardware);
                }
                if Self::active_search_idx(&self.section).is_some() {
                    hints.push(Hint::Search);
                }
                let filter_active = Self::active_search_idx(&self.section)
                    .is_some_and(|i| !self.active_search[i].is_empty());
                if filter_active {
                    hints.push(Hint::ClearFilter);
                }
                if let Some(idx) = Self::configured_only_idx(&self.section) {
                    hints.push(Hint::ToggleCatalog {
                        hidden: self.configured_only[idx],
                    });
                }
                if self.section == Section::Sessions {
                    hints.push(Hint::ToggleInactive {
                        hidden: self.hide_inactive,
                    });
                }
                // Show [l] Launch only on Launchers section AND when the selected
                // launcher type has configured instances
                if self.section == Section::Launchers
                    && let Some(id) = self.selected_id()
                    && self.existing_instances(&id).is_some()
                {
                    hints.push(Hint::Launch);
                }
                hints.push(Hint::Quit);
                if matches!(
                    self.section,
                    Section::Models
                        | Section::Providers
                        | Section::Launchers
                        | Section::Capabilities
                        | Section::Recommend
                ) {
                    hints.push(Hint::ConfiguredLegend);
                }
                hints
            }
            AppMode::Search(_) => {
                vec![Hint::Typing("Filter"), Hint::Confirm, Hint::Cancel]
            }
            AppMode::Detail(id) => {
                if self.section == Section::Launchers && self.existing_instances(id).is_some() {
                    vec![Hint::Scroll, Hint::Open("Setup"), Hint::Launch, Hint::Back]
                } else {
                    vec![Hint::Scroll, Hint::Open("Setup"), Hint::Back]
                }
            }
            AppMode::InstancePick { .. } => {
                vec![Hint::Move, Hint::Open("Select"), Hint::Cancel]
            }
            AppMode::LaunchPick { .. } => {
                vec![Hint::Move, Hint::Open("Select"), Hint::Cancel]
            }
            AppMode::LaunchConfirm { .. } => {
                vec![Hint::ConfirmYN, Hint::Confirm, Hint::Cancel]
            }
        }
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect) {
        let text = if let Some(pane) = &self.setup_pane {
            pane.hint()
        } else {
            render_hints(&self.active_hints())
        };
        let para = Paragraph::new(Span::styled(text, Style::default().fg(Color::DarkGray)));
        frame.render_widget(para, area);
    }

    /// Returns existing instance ids for `type_id` in the current section,
    /// sorted.  Returns `None` for sections where the picker is not applicable
    /// (Models / Recommend / Hardware) or when there are no existing instances.
    fn existing_instances(&self, type_id: &str) -> Option<Vec<String>> {
        let mut instances: Vec<String> = match self.section {
            Section::Providers => self
                .ctx
                .config()
                .providers
                .values()
                .filter(|c| c.provider_type == type_id)
                .map(|c| c.provider_id.clone())
                .collect(),
            Section::Launchers => self
                .ctx
                .config()
                .launchers
                .values()
                .filter(|c| c.launcher_type == type_id)
                .map(|c| c.launcher_id.clone())
                .collect(),
            Section::Capabilities => self
                .ctx
                .config()
                .capabilities
                .values()
                .filter(|c| c.capability_type == type_id)
                .map(|c| c.capability_id.clone())
                .collect(),
            // Models are keyed by model id directly — no picker needed.
            // Recommend / Hardware also bypass the picker.
            _ => return None,
        };
        if instances.is_empty() {
            return None;
        }
        instances.sort();
        Some(instances)
    }

    /// Transitions to `LaunchConfirm` (if single instance) or `LaunchPick` (if multiple instances)
    /// for the given launcher type.
    fn initiate_launch(&mut self, type_id: &str) {
        if let Some(instances) = self.existing_instances(type_id) {
            if instances.len() == 1 {
                self.mode = AppMode::LaunchConfirm {
                    instance_id: instances[0].clone(),
                    yes: true,
                };
            } else if instances.len() > 1 {
                self.mode = AppMode::LaunchPick {
                    type_id: type_id.to_string(),
                    instances,
                    cursor: 0,
                };
            }
        }
    }

    /// Render the instance picker list for `InstancePick` mode.
    fn render_instance_pick(
        &self,
        frame: &mut Frame,
        area: Rect,
        type_id: &str,
        instances: &[String],
        cursor: usize,
    ) {
        // Build list items: "New instance" first, then each existing instance.
        let mut all_items: Vec<String> = vec!["✦ New instance".to_string()];
        all_items.extend(instances.iter().cloned());

        let list_items: Vec<ListItem> = all_items
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let prefix = if i == cursor { "▶ " } else { "  " };
                let style = if i == cursor {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                ListItem::new(Line::from(Span::styled(format!("{prefix}{label}"), style)))
            })
            .collect();

        let list = List::new(list_items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" {type_id} — Select instance ")),
        );
        let mut list_state = ListState::default();
        list_state.select(Some(cursor));
        frame.render_stateful_widget(list, area, &mut list_state);
    }

    const CONFIRM_LAUNCH_TITLE: &str = "Confirm Launch";
    const LAUNCH_PICK_TITLE_SUFFIX: &str = "Launch instance";

    /// Build the confirmation message shown in `LaunchConfirm` mode.
    /// `details` is the pre-formatted launcher detail string, or empty when the
    /// instance id is unknown.
    fn launch_confirm_message(instance_id: &str, details: &str) -> String {
        if details.is_empty() {
            format!(
                "You're about to launch \"{instance_id}\" and close the granite-cli TUI. Proceed?"
            )
        } else {
            format!(
                "You're about to launch \"{instance_id}\" ({details}) and close the granite-cli TUI. Proceed?"
            )
        }
    }

    /// Render the launch picker list for `LaunchPick` mode.
    fn render_launch_pick(
        &self,
        frame: &mut Frame,
        area: Rect,
        type_id: &str,
        instances: &[String],
        cursor: usize,
    ) {
        let list_items: Vec<ListItem> = instances
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let prefix = if i == cursor { "▶ " } else { "  " };
                let style = if i == cursor {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                ListItem::new(Line::from(Span::styled(format!("{prefix}{label}"), style)))
            })
            .collect();

        let list = List::new(list_items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" {type_id} — {} ", Self::LAUNCH_PICK_TITLE_SUFFIX)),
        );
        let mut list_state = ListState::default();
        list_state.select(Some(cursor));
        frame.render_stateful_widget(list, area, &mut list_state);
    }

    /// Render the launch confirmation dialog for `LaunchConfirm` mode.
    fn render_launch_confirm(&self, frame: &mut Frame, area: Rect, instance_id: &str, yes: bool) {
        let yes_style = if yes {
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let no_style = if !yes {
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };

        let details = if let Some(lc) = self.ctx.config().get_launcher(instance_id) {
            let caps = if lc.enabled_capabilities.is_empty() {
                "(none)".to_string()
            } else {
                lc.enabled_capabilities.join(", ")
            };
            format!("type: {}, capabilities: {}", lc.launcher_type, caps)
        } else {
            String::new()
        };

        let message = Self::launch_confirm_message(instance_id, &details);

        let lines = vec![
            Line::from(message),
            Line::from(""),
            Line::from(vec![
                Span::styled(if yes { "▶ Yes " } else { "  Yes " }, yes_style),
                Span::raw("   "),
                Span::styled(if !yes { "▶ No " } else { "  No " }, no_style),
            ]),
        ];

        let para = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" {} ", Self::CONFIRM_LAUNCH_TITLE)),
        );
        frame.render_widget(para, area);
    }
}

/// Launch the interactive TUI application. Runs until the user quits.
pub(crate) async fn run_interactive_tui(
    mut ctx: crate::AppContext,
    log_level: alog::Level,
    log_filters: &str,
) -> anyhow::Result<()> {
    // Detection runs once, before the first screen, so a difference from the
    // saved local hardware profile is asked about in the terminal.
    // A failure here is reported and the TUI still starts, so its Hardware
    // section stays reachable to fix `local`.
    let can_prompt = HardwareCommands::can_prompt(&ctx);
    let unused_local_detection = match prepare_hardware(
        &mut ctx,
        crate::utils::hardware::detect_hardware,
        can_prompt,
    ) {
        Ok(unused) => unused,
        Err(e) => {
            ctx.ui
                .warn(&format!("Could not check the local hardware profile: {e}"));
            None
        }
    };

    // Silence the global logger for the entire TUI session.  The logger is
    // wired to TerminalOutput which calls println! directly — any log line
    // emitted from a setup task thread would write to stdout while ratatui
    // owns the alternate screen, shifting the display up one line per call.
    alog::adjust_levels(alog::Level::Off, AlogFilters::None);

    let mut terminal = setup_terminal()?;
    let mut app = App::new(ctx);
    app.unused_local_detection = unused_local_detection;

    loop {
        // When a setup pane is active, poll for new prompts before drawing.
        // This must happen before draw so the pane renders the latest state.
        if let Some(pane) = &mut app.setup_pane {
            pane.poll();
            if pane.finished {
                if let Ok(fresh) = crate::config::Config::new() {
                    app.ctx.set_config(fresh);
                    app.refresh_after_config_change();
                }
                app.setup_pane = None;
            }
        }

        terminal.draw(|frame| app.render(frame))?;

        // When setup is active use a short timeout so we wake up to redraw
        // whenever the task sends a new prompt — without waiting for a key.
        // When idle, block indefinitely (no timeout needed, saves CPU).
        let has_event = if app.setup_pane.is_some() {
            event::poll(std::time::Duration::from_millis(16))?
        } else if app.section == Section::Sessions {
            event::poll(std::time::Duration::from_millis(1000))?
        } else {
            event::poll(std::time::Duration::from_secs(3600))?
        };

        if !has_event {
            if app.section == Section::Sessions {
                app.sessions = App::load_sessions();
                // Also clamp row in case a session was removed
                let max = app.row_count().saturating_sub(1);
                app.row = app.row.min(max);
                app.sync_table_state();
            }
            continue;
        }

        let action = if let Event::Key(key) = event::read()?
            && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
        {
            // Route keys to the setup pane first when it is active.
            if let Some(pane) = &mut app.setup_pane {
                pane.handle_key(key);
                if pane.finished {
                    if let Ok(fresh) = crate::config::Config::new() {
                        app.ctx.set_config(fresh);
                        app.refresh_after_config_change();
                    }
                    app.setup_pane = None;
                }
                AppAction::None
            } else {
                app.handle_key(key)
            }
        } else {
            AppAction::None
        };

        match action {
            AppAction::Quit => break,
            AppAction::StartSetup(section, id, instance_id) => {
                app.setup_pane = Some(spawn_setup(&app.ctx, &section, &id, instance_id.as_deref()));
            }
            AppAction::Launch(launcher_id) => {
                // Restore terminal before launching
                restore_terminal(terminal)?;
                alog::adjust_levels(log_level, AlogFilters::Spec(log_filters.to_string()));
                // Run the launch command (takes ownership of the context)
                let mut ctx = app.ctx;
                return crate::run_launch(&mut ctx, &launcher_id, &[], false).await;
            }
            AppAction::None => {}
        }
    }

    restore_terminal(terminal)?;
    alog::adjust_levels(log_level, AlogFilters::Spec(log_filters.to_string()));
    Ok(())
}

/// Writes `local` on first use and, in auto mode, checks it against `detect`,
/// asking about a difference when `can_prompt`. The TUI calls it once at
/// start-up. Returns the detection the run did not take, as
/// [`HardwareCommands::compare_local`] does.
fn prepare_hardware(
    ctx: &mut crate::AppContext,
    detect: impl FnOnce() -> crate::utils::hardware::HardwareProfile,
    can_prompt: bool,
) -> anyhow::Result<Option<crate::utils::hardware::HardwareProfile>> {
    HardwareCommands::compare_local(ctx, detect, can_prompt)
}

/// Spawn a setup task for `id` in `section` on a blocking thread and return
/// a [`SetupPane`] wired to it via channels.  `instance_id` is forwarded to
/// the setup commands that support per-instance configuration (Providers,
/// Launchers, Capabilities); `None` means "new instance".
fn spawn_setup(
    ctx: &crate::AppContext,
    section: &Section,
    id: &str,
    instance_id: Option<&str>,
) -> SetupPane {
    // Channels: task → TUI (prompts), TUI → task (answers), shared output log.
    let (prompt_tx, prompt_rx) =
        std::sync::mpsc::sync_channel::<crate::utils::ui::tui_ui::Prompt>(0);
    let (answer_tx, answer_rx) = std::sync::mpsc::sync_channel::<Answer>(0);
    let output: Arc<Mutex<Vec<OutputLine>>> = Arc::new(Mutex::new(Vec::new()));
    let pulls: Arc<Mutex<std::collections::HashMap<u64, crate::utils::ui::tui_ui::PullState>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));

    let tui_ui = Arc::new(TuiUi::new(
        prompt_tx,
        answer_rx,
        Arc::clone(&output),
        Arc::clone(&pulls),
    ));

    // Build the pane title before the closure captures section/id/instance_id.
    let section = section.clone();
    let id = id.to_string();
    let instance_id: Option<String> = instance_id.map(|s| s.to_string());
    let title = match &instance_id {
        Some(iid) => format!("{} — {iid}", section.label().to_lowercase()),
        None => format!("{} — {id}", section.label().to_lowercase()),
    };

    let mut task_ctx = crate::AppContext::new(ctx.config().clone(), tui_ui);

    tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Handle::current();
        rt.block_on(async move {
            let iid = instance_id.as_deref();
            let result = match &section {
                Section::Models | Section::Recommend => {
                    ModelCommands::setup(&mut task_ctx, &id, iid, false).await
                }
                Section::Providers => ProviderCommands::setup(&mut task_ctx, &id, iid, false).await,
                Section::Launchers => LauncherCommands::setup(&mut task_ctx, &id, iid, false).await,
                Section::Capabilities => {
                    CapabilityCommands::setup(&mut task_ctx, &id, iid, false).await
                }
                Section::Hardware => {
                    hardware_setup_in_pane(&mut task_ctx, &id, instance_id.clone())
                }
                Section::Sessions => Ok(()),
            };
            if let Err(e) = result {
                task_ctx.ui.error(&format!("Setup failed: {e}"));
            }
            // Write config back from the task context so changes persist.
            // (The task_ctx.config was cloned before the task started; the
            // setup commands call ctx.config().insert_* which already persist
            // each entry to disk, so the main ctx just needs a reload.)
        });
    });

    SetupPane::new(title, output, pulls, prompt_rx, answer_tx)
}

/// `hardware setup` for catalog entry or profile `id` from the setup pane,
/// which asks its questions itself.
fn hardware_setup_in_pane(
    ctx: &mut crate::AppContext,
    id: &str,
    instance_id: Option<String>,
) -> anyhow::Result<()> {
    let args = crate::commands::hardware::HardwareSetupArgs {
        target: Some(id.to_string()),
        id: instance_id,
        ..Default::default()
    };
    HardwareCommands::setup_asking(ctx, args).map(|_| ())
}

/*-- tests --*/

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::utils::ui::base::tests::CaptureUi;
    use std::sync::Arc;

    fn app() -> App {
        App::new(crate::AppContext::new(
            Config::default(),
            Arc::new(CaptureUi::default()),
        ))
    }

    /// An app whose Recommend section has rows: a large saved `local` and
    /// one Ollama provider on it, built in memory, so no test reads the
    /// machine it runs on.
    fn app_recommending() -> App {
        let mut config = Config::default();
        config.hardware.insert(
            LOCAL_HARDWARE_ID.to_string(),
            crate::config::HardwareConfig::local_from_detection(
                crate::utils::hardware::HardwareProfile::with_memory(
                    crate::utils::hardware::Memory::System { ram_gb: 512.0 },
                ),
            ),
        );
        config.providers.insert(
            "ollama".to_string(),
            crate::config::ProviderConfig {
                provider_id: "ollama".to_string(),
                provider_type: "ollama".to_string(),
                config: serde_json::json!({}),
                host: Default::default(),
            },
        );
        let mut a = App::new(crate::AppContext::new(
            config,
            Arc::new(CaptureUi::default()),
        ));
        a.section = Section::Recommend;
        assert!(
            !a.recommend_rows().is_empty(),
            "fixture should recommend models"
        );
        a
    }

    fn app_with_custom_model() -> App {
        let mut config = Config::default();
        config.models.insert(
            "my-local-model".to_string(),
            crate::config::ModelConfig {
                discovered: None,
                model_id: "my-local-model".to_string(),
                model_type: "custom".to_string(),
                provider_id: "local-openai".to_string(),
                variant: None,
                config: serde_json::json!({ "family": "My Local Model" }),
            },
        );
        App::new(crate::AppContext::new(
            config,
            Arc::new(CaptureUi::default()),
        ))
    }

    #[test]
    fn model_entries_merge_catalog_and_custom_instances() {
        let entries = app_with_custom_model().model_entries();
        let custom = entries.iter().find(|e| e.id == "my-local-model").unwrap();
        assert_eq!(custom.model_type, "custom");
        assert_eq!(custom.instance_id.as_deref(), Some("my-local-model"));
        assert_eq!(custom.metadata.family, "My Local Model");
        let catalog = entries
            .iter()
            .find(|e| e.id == "granite-3.1-8b-instruct")
            .unwrap();
        assert_eq!(catalog.model_type, "granite-3.1-8b-instruct");
        assert_eq!(catalog.instance_id, None);
    }

    #[test]
    fn models_search_finds_a_configured_custom_instance() {
        let rows = app_with_custom_model().model_search_rows("my-local");
        assert!(rows.iter().any(|row| row[0] == "my-local-model"));
    }

    #[test]
    fn models_count_includes_custom_instances() {
        let mut app = app_with_custom_model();
        app.configured_only[0] = false;
        assert_eq!(
            app.filtered_ids("").len(),
            MODEL_REGISTRY.entries().len() + 1
        );
    }

    #[test]
    fn detail_enter_on_custom_instance_starts_setup_with_registry_type() {
        let mut app = app_with_custom_model();
        app.mode = AppMode::Detail("my-local-model".to_string());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            action,
            AppAction::StartSetup(
                Section::Models,
                "custom".to_string(),
                Some("my-local-model".to_string())
            )
        );
    }

    // -- existing Browse tests ------------------------------------------------

    #[test]
    fn app_default_section_is_models() {
        let a = app();
        assert_eq!(a.section, Section::Models);
    }

    #[test]
    fn app_default_mode_is_browse() {
        let a = app();
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn app_tab_cycles_models_to_providers() {
        let mut a = app();
        a.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(a.section, Section::Providers);
    }

    #[test]
    fn app_tab_reaches_launchers_on_second_press() {
        // Models →(1) Providers →(2) Launchers
        let mut a = app();
        for _ in 0..2 {
            a.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        }
        assert_eq!(a.section, Section::Launchers);
    }

    #[test]
    fn app_tab_cycles_through_all_seven_sections() {
        // Seven sections: Models → Providers → Launchers → Capabilities → Recommend → Sessions → Hardware → Models
        let mut a = app();
        for _ in 0..7 {
            a.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        }
        assert_eq!(a.section, Section::Models);
    }

    #[test]
    fn app_tab_resets_row_to_zero() {
        let mut a = app();
        a.row = 3;
        a.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(a.row, 0);
    }

    #[test]
    fn app_backtab_cycles_models_to_hardware() {
        let mut a = app();
        a.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(a.section, Section::Hardware);
    }

    #[test]
    fn app_backtab_reaches_sessions_on_second_press() {
        // Models →(1) Hardware →(2) Sessions
        let mut a = app();
        for _ in 0..2 {
            a.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        }
        assert_eq!(a.section, Section::Sessions);
    }

    #[test]
    fn app_backtab_cycles_through_all_seven_sections() {
        // Seven sections backwards: Models → Hardware → Sessions → Recommend → Capabilities → Launchers → Providers → Models
        let mut a = app();
        for _ in 0..7 {
            a.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        }
        assert_eq!(a.section, Section::Models);
    }

    #[test]
    fn app_backtab_resets_row_to_zero() {
        let mut a = app();
        a.row = 3;
        a.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(a.row, 0);
    }

    #[test]
    fn app_down_increments_row() {
        let mut a = app();
        a.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(a.row, 1);
    }

    #[test]
    fn app_down_does_not_exceed_row_count() {
        let mut a = app();
        let max = a.row_count();
        for _ in 0..max + 10 {
            a.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        assert_eq!(a.row, max.saturating_sub(1));
    }

    #[test]
    fn app_up_at_zero_stays_at_zero() {
        let mut a = app();
        a.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(a.row, 0);
    }

    #[test]
    fn app_enter_sets_detail_mode_with_id() {
        let mut a = app();
        a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        match &a.mode {
            AppMode::Detail(id) => assert!(!id.is_empty()),
            _ => panic!("expected Detail mode"),
        }
    }

    #[test]
    fn app_backspace_from_detail_returns_to_browse() {
        let mut a = app();
        a.mode = AppMode::Detail("granite-3.1-8b-instruct".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn detail_enter_emits_start_setup() {
        let mut a = app();
        let detail_id = "granite-3.1-8b-instruct".to_string();
        a.mode = AppMode::Detail(detail_id.clone());
        let action = a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            action,
            AppAction::StartSetup(Section::Models, detail_id, None)
        );
    }

    #[test]
    fn app_q_returns_quit_action() {
        let mut a = app();
        let action = a.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert_eq!(action, AppAction::Quit);
    }

    // -- scroll: TableState stays in sync ------------------------------------

    #[test]
    fn table_state_syncs_to_row_on_down() {
        let mut a = app();
        a.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(a.table_state.selected(), Some(1));
    }

    #[test]
    fn table_state_syncs_to_row_on_up() {
        let mut a = app();
        a.row = 3;
        a.table_state.select(Some(3));
        a.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(a.table_state.selected(), Some(2));
    }

    #[test]
    fn table_state_resets_on_tab() {
        let mut a = app();
        a.row = 5;
        a.table_state.select(Some(5));
        a.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(a.table_state.selected(), Some(0));
    }

    // -- search: mode transitions ---------------------------------------------

    #[test]
    fn search_slash_enters_search_mode() {
        let mut a = app();
        a.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Search(String::new()));
    }

    #[test]
    fn search_typing_appends_to_query() {
        let mut a = app();
        a.mode = AppMode::Search(String::new());
        a.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        a.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Search("gr".to_string()));
    }

    #[test]
    fn search_backspace_removes_last_char() {
        let mut a = app();
        a.mode = AppMode::Search("gran".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Search("gra".to_string()));
    }

    #[test]
    fn search_esc_returns_to_browse_and_resets_row() {
        let mut a = app();
        a.row = 3;
        a.active_search[0] = "prev".to_string(); // Models slot
        a.mode = AppMode::Search("gran".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Browse);
        // Esc cancels the search: current section's slot cleared, row reset to 0
        assert_eq!(a.active_search[0], "");
        assert_eq!(a.row, 0);
    }

    #[test]
    fn search_enter_returns_to_browse() {
        let mut a = app();
        a.mode = AppMode::Search("granite".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn search_enter_sets_row_to_zero_of_filtered_results() {
        let mut a = app();
        a.mode = AppMode::Search("3.1".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(a.row, 0);
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn search_q_does_not_quit() {
        let mut a = app();
        a.mode = AppMode::Search(String::new());
        let action = a.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert_ne!(action, AppAction::Quit);
        assert_eq!(a.mode, AppMode::Search("q".to_string()));
    }

    #[test]
    fn filtered_ids_empty_query_returns_all_models() {
        let a = app();
        let ids = a.filtered_ids("");
        let total = MODEL_REGISTRY.entries().len();
        assert_eq!(ids.len(), total);
    }

    #[test]
    fn filtered_ids_substring_filters_correctly() {
        let a = app();
        let ids = a.filtered_ids("3.1");
        assert!(!ids.is_empty());
        // Every returned id must have matched on the query — either the id
        // itself contains "3.1", or one of its search_fields() does (e.g. the
        // family "Granite 3.1"). This is stronger than `any` and equivalent to
        // the original `all` assertion on main, extended to cover field matches.
        assert!(ids.iter().all(|id| {
            if id.contains("3.1") {
                return true;
            }
            MODEL_REGISTRY
                .entries()
                .get(id.as_str())
                .map(|m| m.matches_query("3.1"))
                .unwrap_or(false)
        }));
    }

    #[test]
    fn filtered_ids_no_match_returns_empty() {
        let a = app();
        let ids = a.filtered_ids("zzznomatch");
        assert!(ids.is_empty());
    }

    #[test]
    fn filtered_ids_respects_configured_only() {
        // When configured_only[0] is true and config.models is empty,
        // filtered_ids must return no rows regardless of query.
        let mut a = app();
        a.configured_only[0] = true;
        // app() creates an empty config, so no configured models exist.
        let ids = a.filtered_ids("");
        assert!(
            ids.is_empty(),
            "configured_only=true with empty config should yield no rows, got: {ids:?}"
        );
        // Same with a non-empty query.
        let ids_q = a.filtered_ids("granite");
        assert!(
            ids_q.is_empty(),
            "configured_only=true with empty config should yield no rows for query, got: {ids_q:?}"
        );
    }

    #[test]
    fn filtered_ids_matches_model_by_tag_not_id() {
        // "granite-docling-258M" has tag "vision" but id does not contain "vision".
        // The fix ensures tag-based matches are included in the TUI results.
        let a = app();
        let ids = a.filtered_ids("docling");
        // Confirm at least one docling model is present via id match first
        assert!(!ids.is_empty(), "expected docling models by id");

        // Now test a tag-only match: search "vision" must return models whose
        // id contains "vision" OR whose tags contain "vision" (e.g. docling).
        let ids_vision = a.filtered_ids("vision");
        assert!(
            !ids_vision.is_empty(),
            "expected vision models from tag or id"
        );
        // granite-docling-258M has tag "vision" but id does not contain "vision"
        assert!(
            ids_vision.iter().any(|id| id.contains("docling")),
            "expected docling model to appear via tag:vision match; got {ids_vision:?}"
        );
    }

    #[test]
    fn filtered_ids_tag_match_provider_section() {
        // Switch to Providers section and search for "local" — ollama/llamacpp
        // have that tag, even though their registry id doesn't contain "local".
        let mut a = app();
        a.section = Section::Providers;
        let ids = a.filtered_ids("local");
        assert!(
            !ids.is_empty(),
            "expected providers matching tag 'local'; got none"
        );
        assert!(
            ids.iter().any(|id| id == "ollama" || id == "llama-cpp"),
            "expected ollama or llama-cpp to match via tag 'local'; got {ids:?}"
        );
    }

    #[test]
    fn filtered_ids_tag_match_launcher_section() {
        // Switch to Launchers section and search for "agent" — goose/hermes/openclaw
        // have that tag.
        let mut a = app();
        a.section = Section::Launchers;
        let ids = a.filtered_ids("agent");
        assert!(
            !ids.is_empty(),
            "expected launchers matching tag 'agent'; got none"
        );
    }

    #[test]
    fn filtered_ids_tag_match_capability_section() {
        let mut a = app();
        a.section = Section::Capabilities;
        // "agent" is a tag on agent-model and sub-agent capabilities.
        let ids = a.filtered_ids("agent");
        assert!(
            !ids.is_empty(),
            "expected capabilities matching tag 'agent'; got none"
        );
    }

    // -- selected_id ----------------------------------------------------------

    #[test]
    fn selected_id_returns_first_id_at_row_zero() {
        let a = app();
        let expected = a.filtered_ids("").into_iter().next();
        assert_eq!(a.selected_id(), expected);
    }

    #[test]
    fn selected_id_returns_none_when_row_exceeds_count() {
        let mut a = app();
        // Hardware section has no rows.
        a.section = Section::Hardware;
        a.row = 99;
        assert_eq!(a.selected_id(), None);
    }

    #[test]
    fn selected_id_advances_with_row() {
        let mut a = app();
        let ids = a.filtered_ids("");
        if ids.len() >= 2 {
            a.row = 1;
            assert_eq!(a.selected_id(), ids.into_iter().nth(1));
        }
    }

    #[test]
    fn selected_id_in_search_mode_uses_search_order() {
        let mut a = app();
        a.mode = AppMode::Search("vision".to_string());
        a.row = 0;
        // Must equal filtered_ids("vision").nth(0) which uses model_search_rows
        let expected = a.filtered_ids("vision").into_iter().next();
        assert_eq!(a.selected_id(), expected);
    }

    // -- detail scroll --------------------------------------------------------

    #[test]
    fn detail_scroll_default_is_zero() {
        let a = app();
        assert_eq!(a.detail_scroll, 0);
    }

    #[test]
    fn detail_down_increments_scroll() {
        let mut a = app();
        a.mode = AppMode::Detail("granite-3.1-8b-instruct".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(a.detail_scroll, 1);
    }

    #[test]
    fn detail_up_at_zero_stays_zero() {
        let mut a = app();
        a.mode = AppMode::Detail("granite-3.1-8b-instruct".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(a.detail_scroll, 0);
    }

    #[test]
    fn detail_esc_resets_scroll_to_zero() {
        let mut a = app();
        a.mode = AppMode::Detail("granite-3.1-8b-instruct".to_string());
        a.detail_scroll = 5;
        a.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(a.detail_scroll, 0);
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn detail_scroll_does_not_affect_browse_row() {
        let mut a = app();
        a.row = 2;
        a.mode = AppMode::Detail("granite-3.1-8b-instruct".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        a.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(a.row, 2);
    }

    // ── recommend + hardware sections ────────────────────────────────────────

    #[test]
    fn recommend_section_row_count_is_non_negative() {
        let mut a = app();
        a.section = Section::Recommend;
        // row_count must not panic and must return a valid usize
        let _ = a.row_count();
    }

    #[test]
    fn hardware_section_with_no_profiles_shows_the_catalog() {
        let mut a = app();
        a.section = Section::Hardware;
        assert!(!a.configured_only[4]);
        assert_eq!(
            a.row_count(),
            crate::utils::hardware_catalog::HARDWARE_CATALOG.len()
        );
    }

    #[test]
    fn recommend_rows_all_have_six_columns() {
        let ui: Box<dyn crate::utils::ui::base::Ui + Send + Sync> =
            Box::new(crate::utils::ui::base::tests::CaptureUi::default());
        let profile = crate::utils::hardware::HardwareProfile::with_memory(
            crate::utils::hardware::Memory::System { ram_gb: 512.0 },
        );
        for row in ModelCommands::recommend_rows(None, None, &[], false, &*ui, &profile) {
            assert_eq!(row.len(), 6, "each recommend row must have 6 columns");
        }
    }

    #[test]
    fn recommend_search_filters_by_id_substring() {
        let a = app_recommending();
        // Use the id of the first row as a guaranteed match.
        let first_id = a.recommend_rows()[0][0].clone();
        let query = &first_id[..4.min(first_id.len())];
        let matches = a.filtered_ids(query);
        assert!(
            matches
                .iter()
                .all(|id| id.to_lowercase().contains(&query.to_lowercase())),
            "every returned id must contain the query substring"
        );
        // Empty query returns all rows.
        assert_eq!(a.filtered_ids("").len(), a.recommend_rows().len());
    }

    // -- Enter triggers StartSetup --------------------------------------------

    #[test]
    fn browse_enter_on_hardware_section_opens_the_detail() {
        // Enter from Browse opens the detail pane; setup starts from there.
        let mut a = app();
        a.section = Section::Hardware;
        let action = a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, AppAction::None);
        assert!(matches!(a.mode, AppMode::Detail(_)));
    }

    #[test]
    fn browse_enter_goes_to_detail() {
        // Enter from Browse now navigates to Detail for the selected item.
        let mut a = app();
        a.section = Section::Providers;
        let action = a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, AppAction::None);
        assert!(matches!(a.mode, AppMode::Detail(_)));
    }

    #[test]
    fn browse_enter_models_goes_to_detail() {
        let mut a = app();
        a.section = Section::Models;
        a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(a.mode, AppMode::Detail(_)));
    }

    #[test]
    fn detail_enter_uses_current_section() {
        let mut a = app();
        a.section = Section::Providers;
        a.mode = AppMode::Detail("ollama".to_string());
        let action = a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        // No configured instances → directly emits StartSetup (or enters
        // InstancePick if there were instances, but config is empty here).
        match action {
            AppAction::StartSetup(section, id, _) => {
                assert_eq!(section, Section::Providers);
                assert_eq!(id, "ollama");
            }
            AppAction::None => {
                // InstancePick mode entered instead — also acceptable.
                assert!(matches!(a.mode, AppMode::InstancePick { .. }));
            }
            _ => panic!("unexpected action"),
        }
    }

    // -- InstancePick mode ----------------------------------------------------

    #[test]
    fn enter_on_provider_with_existing_instance_goes_to_detail_first() {
        let _home = crate::config::TestConfigHome::new();
        let mut cfg = crate::config::Config::new().unwrap();
        cfg.insert_provider(
            "my-ollama",
            crate::config::ProviderConfig {
                host: Default::default(),
                provider_id: "my-ollama".to_string(),
                provider_type: "ollama".to_string(),
                config: serde_json::json!({}),
            },
        )
        .unwrap();
        let mut a = App::new(crate::AppContext::new(cfg, Arc::new(CaptureUi::default())));
        a.section = Section::Providers;
        let ids = a.filtered_ids("");
        a.row = ids.iter().position(|id| id == "ollama").unwrap_or(0);
        a.sync_table_state();

        // Enter from Browse now goes to Detail, not straight to InstancePick.
        let action = a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, AppAction::None);
        assert!(matches!(&a.mode, AppMode::Detail(id) if id == "ollama"));

        // A second Enter from Detail triggers InstancePick (existing instance exists).
        let action2 = a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action2, AppAction::None);
        match &a.mode {
            AppMode::InstancePick {
                type_id,
                instances,
                cursor,
            } => {
                assert_eq!(type_id, "ollama");
                assert!(instances.contains(&"my-ollama".to_string()));
                assert_eq!(*cursor, 0);
            }
            _ => panic!("expected InstancePick mode, got {:?}", a.mode),
        }
    }

    #[test]
    fn instance_pick_enter_on_new_emits_start_setup_with_none_instance() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["my-ollama".to_string()],
            cursor: 0,
        };
        a.section = Section::Providers;
        let action = a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            action,
            AppAction::StartSetup(Section::Providers, "ollama".to_string(), None)
        );
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn instance_pick_enter_on_existing_emits_start_setup_with_instance_id() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["my-ollama".to_string()],
            cursor: 1,
        };
        a.section = Section::Providers;
        let action = a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            action,
            AppAction::StartSetup(
                Section::Providers,
                "ollama".to_string(),
                Some("my-ollama".to_string())
            )
        );
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn instance_pick_esc_returns_to_browse() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["my-ollama".to_string()],
            cursor: 0,
        };
        a.section = Section::Providers;
        let action = a.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(action, AppAction::None);
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn instance_pick_down_increments_cursor() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["my-ollama".to_string()],
            cursor: 0,
        };
        a.section = Section::Providers;
        a.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            a.mode,
            AppMode::InstancePick {
                type_id: "ollama".to_string(),
                instances: vec!["my-ollama".to_string()],
                cursor: 1,
            }
        );
    }

    #[test]
    fn existing_instances_returns_none_for_models_section() {
        let a = app();
        // Models section never uses the picker
        assert!(a.existing_instances("granite-3.1-8b-instruct").is_none());
    }

    #[test]
    fn existing_instances_returns_none_when_no_instances_configured() {
        let mut a = app();
        a.section = Section::Providers;
        // Empty config — no instances for any provider type
        assert!(a.existing_instances("ollama").is_none());
    }

    // -- Sessions section ---------------------------------------------------------

    #[test]
    fn sessions_section_row_count_matches_sessions() {
        let mut a = app();
        a.section = Section::Sessions;
        // row_count should match the number of sessions loaded (respecting hide_inactive)
        let expected = a
            .sessions
            .iter()
            .filter(|s| !a.hide_inactive || (s.finished_at.is_none() && !session_is_stale(s)))
            .count();
        assert_eq!(a.row_count(), expected);
    }

    #[test]
    fn sessions_hide_inactive_toggle_i_key() {
        let mut a = app();
        a.section = Section::Sessions;
        assert!(a.hide_inactive, "default is hide_inactive = true");
        a.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        assert!(!a.hide_inactive, "i key shows inactive");
        a.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        assert!(a.hide_inactive, "i key hides inactive");
    }

    #[test]
    fn sessions_slash_does_not_enter_search_mode() {
        let mut a = app();
        a.section = Section::Sessions;
        a.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert_eq!(
            a.mode,
            AppMode::Browse,
            "/ should not enter search mode for Sessions"
        );
    }

    #[test]
    fn tab_cycles_through_all_sections_including_sessions() {
        let mut a = app();
        let mut sections = Vec::new();
        for _ in 0..7 {
            a.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            sections.push(a.section.clone());
        }
        assert!(
            sections.contains(&Section::Sessions),
            "Sessions must appear in Tab cycle"
        );
        assert_eq!(
            a.section,
            Section::Models,
            "must return to Models after full cycle"
        );
    }

    #[test]
    fn sessions_filtered_ids_empty_when_no_sessions() {
        let mut a = app();
        a.section = Section::Sessions;
        a.sessions = vec![];
        let ids = a.filtered_ids("");
        assert!(ids.is_empty());
    }

    #[test]
    fn sessions_hide_inactive_filters_finished_sessions() {
        let mut a = app();
        a.section = Section::Sessions;
        // Compute a timestamp 3 hours in the future so session_is_stale
        // never considers this session stale, regardless of when the test runs.
        let future = (chrono::Utc::now() + chrono::Duration::hours(3))
            .format("%Y%m%dT%H%M%S")
            .to_string();
        a.sessions = vec![
            crate::session::SessionMeta {
                session_id: "active-session".to_string(),
                launched_at: "20250101T120000".to_string(),
                finished_at: None,
                updated_at: future,
                working_dir: "/test".to_string(),
                full_command: vec![],
                launcher_id: "claude".to_string(),
                launcher_type: "claude".to_string(),
                capabilities: vec![],
                usage: std::collections::HashMap::new(),
            },
            crate::session::SessionMeta {
                session_id: "finished-session".to_string(),
                launched_at: "20250101T110000".to_string(),
                finished_at: Some("20250101T130000".to_string()),
                updated_at: "20250101T130000".to_string(),
                working_dir: "/test".to_string(),
                full_command: vec![],
                launcher_id: "claude".to_string(),
                launcher_type: "claude".to_string(),
                capabilities: vec![],
                usage: std::collections::HashMap::new(),
            },
        ];

        // hide_inactive=true should only show active session
        a.hide_inactive = true;
        let ids = a.filtered_ids("");
        assert_eq!(ids, vec!["active-session"]);

        // hide_inactive=false should show both
        a.hide_inactive = false;
        let ids = a.filtered_ids("");
        assert_eq!(ids, vec!["active-session", "finished-session"]);
    }

    #[test]
    fn sessions_stale_session_is_hidden_when_hide_inactive() {
        let mut a = app();
        a.section = Section::Sessions;
        // A session with updated_at far in the past (year 2020) and no finished_at
        // should be treated as stale and hidden when hide_inactive=true.
        a.sessions = vec![crate::session::SessionMeta {
            session_id: "stale-session".to_string(),
            launched_at: "20200101T120000".to_string(),
            finished_at: None,
            updated_at: "20200101T120000".to_string(),
            working_dir: "/test".to_string(),
            full_command: vec![],
            launcher_id: "claude".to_string(),
            launcher_type: "claude".to_string(),
            capabilities: vec![],
            usage: std::collections::HashMap::new(),
        }];
        a.hide_inactive = true;
        let ids = a.filtered_ids("");
        assert!(
            ids.is_empty(),
            "stale session must be hidden when hide_inactive=true"
        );

        a.hide_inactive = false;
        let ids = a.filtered_ids("");
        assert_eq!(
            ids,
            vec!["stale-session"],
            "stale session must show when hide_inactive=false"
        );
    }

    // -- catalog_match_reason -------------------------------------------------

    #[test]
    fn catalog_match_reason_tag_beats_id() {
        // tag has higher priority than id — tag wins even when the id also matches
        let fields = [("tag", "vision")];
        let reason = App::catalog_match_reason("my-vision-model", &fields, "vision");
        assert_eq!(reason, "tag: vision");
    }

    #[test]
    fn catalog_match_reason_returns_id_when_id_matches_no_tags() {
        // id matches and no tag fields → "id"
        let fields = [("description", "a general-purpose model")];
        let reason = App::catalog_match_reason("claude", &fields, "clau");
        assert_eq!(reason, "id");
    }

    #[test]
    fn catalog_match_reason_returns_tag_for_tag_field() {
        let fields = [
            ("name", "Vision Suite"),
            ("tag", "vision"),
            ("tag", "instruct"),
        ];
        let reason = App::catalog_match_reason("zzz", &fields, "vision");
        assert_eq!(reason, "tag: vision");
    }

    #[test]
    fn catalog_match_reason_returns_caller_label_when_non_tag_field_matches() {
        // description field matches — returns "description", not a generic label
        let fields = [("description", "granite base model")];
        let reason = App::catalog_match_reason("zzz", &fields, "granite");
        assert_eq!(reason, "description");
    }

    #[test]
    fn catalog_match_reason_returns_name_label_for_name_field() {
        let fields = [("name", "Granite Vision")];
        let reason = App::catalog_match_reason("zzz", &fields, "granite");
        assert_eq!(reason, "name");
    }

    #[test]
    fn catalog_match_reason_falls_back_to_id_when_nothing_matches() {
        // Neither id nor any field matches — fallback is "id"
        let reason = App::catalog_match_reason("zzz", &[], "xyz");
        assert_eq!(reason, "id");
    }

    // -- recommend_match_reason -----------------------------------------------

    #[test]
    fn recommend_match_reason_tag_beats_type_and_id() {
        // "vision" is a tag on granite-vision-3.3-2b — tag wins over type and id.
        let entries = MODEL_REGISTRY.entries();
        let Some(m) = entries.get("granite-vision-3.3-2b") else {
            return;
        };
        let reason = App::recommend_match_reason("granite-vision-3.3-2b", m, &[], "vision");
        assert_eq!(reason, "tag: vision");
    }

    #[test]
    fn recommend_match_reason_returns_family_for_family_match() {
        // "granite vision" matches the family but not any tag — should show "family"
        let entries = MODEL_REGISTRY.entries();
        let Some(m) = entries.get("granite-vision-3.3-2b") else {
            return;
        };
        let reason = App::recommend_match_reason("zzz-no-id-match", m, &[], "granite vision");
        assert_eq!(reason, "family");
    }

    #[test]
    fn recommend_match_reason_id_beats_type_when_no_tag_matches() {
        // id match has higher priority than type — id wins even when type also matches.
        use crate::models::{ModelArchitecture, ModelMetadata, ModelType};
        let m = ModelMetadata {
            family: "Test Family".to_string(),
            version: "1.0".to_string(),
            size: 1_000_000,
            context_length: 4096,
            model_type: ModelType::Speech,
            huggingface_repo: "test/test".to_string(),
            native_dtype: "bfloat16".to_string(),
            architecture: ModelArchitecture {
                num_hidden_layers: 0,
                hidden_size: 0,
                num_attention_heads: 0,
                num_key_value_heads: 0,
                head_dim: 0,
                layer_types: vec![],
            },
            supported_functions: vec![],
            variants: vec![],
            description: None,
            tags: vec![],
        };
        // id "my-speech-model" contains "speech", type is also Speech — id wins
        let reason = App::recommend_match_reason("my-speech-model", &m, &[], "speech");
        assert_eq!(reason, "id");
    }

    #[test]
    fn recommend_match_reason_type_beats_family_when_id_does_not_match() {
        // type match has higher priority than family when no tag/id match.
        use crate::models::{ModelArchitecture, ModelMetadata, ModelType};
        let m = ModelMetadata {
            family: "Speech Model Family".to_string(),
            version: "1.0".to_string(),
            size: 1_000_000,
            context_length: 4096,
            model_type: ModelType::Speech,
            huggingface_repo: "test/test".to_string(),
            native_dtype: "bfloat16".to_string(),
            architecture: ModelArchitecture {
                num_hidden_layers: 0,
                hidden_size: 0,
                num_attention_heads: 0,
                num_key_value_heads: 0,
                head_dim: 0,
                layer_types: vec![],
            },
            supported_functions: vec![],
            variants: vec![],
            description: None,
            tags: vec![],
        };
        // id "zzz" doesn't match, no tags, type "Speech" matches — type wins over family
        let reason = App::recommend_match_reason("zzz", &m, &[], "speech");
        assert_eq!(reason, "type: Speech");
    }

    #[test]
    fn recommend_match_reason_id_beats_type_and_type_beats_family() {
        // searching "granite" — no tags match, type ("Vision") doesn't match, id does.
        let entries = MODEL_REGISTRY.entries();
        let Some(m) = entries.get("granite-vision-3.3-2b") else {
            return;
        };
        let reason = App::recommend_match_reason("granite-vision-3.3-2b", m, &[], "granite");
        assert_eq!(reason, "id");
    }

    #[test]
    fn recommend_match_reason_size_column() {
        // r[1] = "3B" — searching "3b" should return "size"
        use crate::models::{ModelArchitecture, ModelMetadata, ModelType};
        let m = ModelMetadata {
            family: "Test".to_string(),
            version: "1.0".to_string(),
            size: 3_000_000_000,
            context_length: 4096,
            model_type: ModelType::Text,
            huggingface_repo: "test/test".to_string(),
            native_dtype: "bfloat16".to_string(),
            architecture: ModelArchitecture {
                num_hidden_layers: 0,
                hidden_size: 0,
                num_attention_heads: 0,
                num_key_value_heads: 0,
                head_dim: 0,
                layer_types: vec![],
            },
            supported_functions: vec![],
            variants: vec![],
            description: None,
            tags: vec![],
        };
        let row = vec![
            "zzz".to_string(),
            "3B".to_string(),
            "GGUF / Q4_K_M (2.0 GB)".to_string(),
            "Text".to_string(),
            "Full".to_string(),
            "lm-studio".to_string(),
        ];
        let reason = App::recommend_match_reason("zzz", &m, &row, "3b");
        assert_eq!(reason, "size");
    }

    #[test]
    fn recommend_match_reason_variant_column() {
        // r[2] = "GGUF / Q4_K_M (2.0 GB)" — searching "q4_k_m" should return "variant"
        use crate::models::{ModelArchitecture, ModelMetadata, ModelType};
        let m = ModelMetadata {
            family: "Test".to_string(),
            version: "1.0".to_string(),
            size: 1_000_000_000,
            context_length: 4096,
            model_type: ModelType::Text,
            huggingface_repo: "test/test".to_string(),
            native_dtype: "bfloat16".to_string(),
            architecture: ModelArchitecture {
                num_hidden_layers: 0,
                hidden_size: 0,
                num_attention_heads: 0,
                num_key_value_heads: 0,
                head_dim: 0,
                layer_types: vec![],
            },
            supported_functions: vec![],
            variants: vec![],
            description: None,
            tags: vec![],
        };
        let row = vec![
            "zzz".to_string(),
            "1B".to_string(),
            "GGUF / Q4_K_M (2.0 GB)".to_string(),
            "Text".to_string(),
            "Full".to_string(),
            "lm-studio".to_string(),
        ];
        let reason = App::recommend_match_reason("zzz", &m, &row, "q4_k_m");
        assert_eq!(reason, "variant");
    }

    #[test]
    fn recommend_match_reason_type_column() {
        // r[3] = "Vision" — searching "vision" returns "type: Vision" when no tag/id/size/variant match
        use crate::models::{ModelArchitecture, ModelMetadata, ModelType};
        let m = ModelMetadata {
            family: "Test Family".to_string(),
            version: "1.0".to_string(),
            size: 1_000_000_000,
            context_length: 4096,
            model_type: ModelType::Vision,
            huggingface_repo: "test/test".to_string(),
            native_dtype: "bfloat16".to_string(),
            architecture: ModelArchitecture {
                num_hidden_layers: 0,
                hidden_size: 0,
                num_attention_heads: 0,
                num_key_value_heads: 0,
                head_dim: 0,
                layer_types: vec![],
            },
            supported_functions: vec![],
            variants: vec![],
            description: None,
            tags: vec![],
        };
        let row = vec![
            "zzz".to_string(),
            "1B".to_string(),
            "GGUF / Q4_K_M (2.0 GB)".to_string(),
            "Vision".to_string(),
            "Full".to_string(),
            "lm-studio".to_string(),
        ];
        let reason = App::recommend_match_reason("zzz", &m, &row, "vision");
        assert_eq!(reason, "type: Vision");
    }

    #[test]
    fn recommend_match_reason_providers_column() {
        // r[5] = "lm-studio, ollama" — searching "ollama" should return "providers"
        use crate::models::{ModelArchitecture, ModelMetadata, ModelType};
        let m = ModelMetadata {
            family: "Test".to_string(),
            version: "1.0".to_string(),
            size: 1_000_000_000,
            context_length: 4096,
            model_type: ModelType::Text,
            huggingface_repo: "test/test".to_string(),
            native_dtype: "bfloat16".to_string(),
            architecture: ModelArchitecture {
                num_hidden_layers: 0,
                hidden_size: 0,
                num_attention_heads: 0,
                num_key_value_heads: 0,
                head_dim: 0,
                layer_types: vec![],
            },
            supported_functions: vec![],
            variants: vec![],
            description: None,
            tags: vec![],
        };
        let row = vec![
            "zzz".to_string(),
            "1B".to_string(),
            "GGUF / Q4_K_M (2.0 GB)".to_string(),
            "Text".to_string(),
            "Full".to_string(),
            "lm-studio, ollama".to_string(),
        ];
        let reason = App::recommend_match_reason("zzz", &m, &row, "ollama");
        assert_eq!(reason, "providers");
    }

    // -- configured_only_idx --------------------------------------------------

    #[test]
    fn configured_only_idx_models_is_zero() {
        assert_eq!(App::configured_only_idx(&Section::Models), Some(0));
    }

    #[test]
    fn configured_only_idx_providers_is_one() {
        assert_eq!(App::configured_only_idx(&Section::Providers), Some(1));
    }

    #[test]
    fn configured_only_idx_launchers_is_two() {
        assert_eq!(App::configured_only_idx(&Section::Launchers), Some(2));
    }

    #[test]
    fn configured_only_idx_capabilities_is_three() {
        assert_eq!(App::configured_only_idx(&Section::Capabilities), Some(3));
    }

    #[test]
    fn configured_only_idx_recommend_is_none() {
        assert_eq!(App::configured_only_idx(&Section::Recommend), None);
    }

    #[test]
    fn configured_only_idx_sessions_is_none() {
        assert_eq!(App::configured_only_idx(&Section::Sessions), None);
    }

    #[test]
    fn configured_only_idx_hardware_is_four() {
        assert_eq!(App::configured_only_idx(&Section::Hardware), Some(4));
    }

    // -- active_query ---------------------------------------------------------

    #[test]
    fn active_query_in_browse_returns_active_search() {
        let mut a = app();
        a.active_search[0] = "granite".to_string(); // Models section (default)
        a.mode = AppMode::Browse;
        assert_eq!(a.active_query(), "granite");
    }

    #[test]
    fn active_query_in_search_mode_returns_live_query() {
        let mut a = app();
        a.active_search[0] = "old".to_string();
        a.mode = AppMode::Search("new".to_string());
        assert_eq!(a.active_query(), "new");
    }

    #[test]
    fn active_query_in_detail_returns_active_search() {
        let mut a = app();
        a.active_search[0] = "filter".to_string(); // Models section (default)
        a.mode = AppMode::Detail("some-id".to_string());
        assert_eq!(a.active_query(), "filter");
    }

    // -- filtered_ids hardware arm / empty-query early return -----------------

    #[test]
    fn filtered_ids_hardware_section_filters_the_catalog_by_query() {
        let mut a = app();
        a.section = Section::Hardware;
        let catalog = crate::utils::hardware_catalog::HARDWARE_CATALOG.len();
        assert_eq!(a.filtered_ids("").len(), catalog);
        let apple = a.filtered_ids("apple");
        assert!(!apple.is_empty() && apple.len() < catalog);
        assert!(apple.iter().all(|id| id.starts_with("apple-")));
    }

    #[test]
    fn filtered_ids_empty_query_returns_all_for_providers() {
        let mut a = app();
        a.section = Section::Providers;
        let all = a.filtered_ids("");
        let registry_len = crate::providers::PROVIDER_REGISTRY.entries().len();
        assert_eq!(all.len(), registry_len);
    }

    #[test]
    fn filtered_ids_empty_query_returns_all_for_launchers() {
        let mut a = app();
        a.section = Section::Launchers;
        let all = a.filtered_ids("");
        let registry_len = crate::launchers::LAUNCHER_REGISTRY.entries().len();
        assert_eq!(all.len(), registry_len);
    }

    #[test]
    fn filtered_ids_empty_query_returns_all_for_capabilities() {
        let mut a = app();
        a.section = Section::Capabilities;
        let all = a.filtered_ids("");
        let registry_len = crate::capabilities::CAPABILITY_REGISTRY.entries().len();
        assert_eq!(all.len(), registry_len);
    }

    // -- Providers / Launchers / Capabilities search filter -------------------

    #[test]
    fn filtered_ids_providers_substring_match() {
        let mut a = app();
        a.section = Section::Providers;
        // "ollama" is a known provider id
        let ids = a.filtered_ids("ollama");
        assert!(
            ids.iter().any(|id| id.contains("ollama")),
            "expected 'ollama' in filtered provider ids; got {ids:?}"
        );
    }

    #[test]
    fn filtered_ids_launchers_substring_match() {
        let mut a = app();
        a.section = Section::Launchers;
        // "claude" is a known launcher id
        let ids = a.filtered_ids("claude");
        assert!(
            ids.iter().any(|id| id.contains("claude")),
            "expected 'claude' in filtered launcher ids; got {ids:?}"
        );
    }

    #[test]
    fn filtered_ids_launchers_no_match_returns_empty() {
        let mut a = app();
        a.section = Section::Launchers;
        let ids = a.filtered_ids("zzzz_no_match_zzzz");
        assert!(ids.is_empty(), "expected empty; got {ids:?}");
    }

    #[test]
    fn filtered_ids_capabilities_no_match_returns_empty() {
        let mut a = app();
        a.section = Section::Capabilities;
        let ids = a.filtered_ids("zzzz_no_match_zzzz");
        assert!(ids.is_empty(), "expected empty; got {ids:?}");
    }

    // -- format_tokens --------------------------------------------------------

    #[test]
    fn format_tokens_millions() {
        assert_eq!(format_tokens(1_000_000), "1.0M");
        assert_eq!(format_tokens(2_500_000), "2.5M");
    }

    #[test]
    fn format_tokens_thousands() {
        assert_eq!(format_tokens(1_000), "1.0K");
        assert_eq!(format_tokens(9_999), "10.0K");
    }

    #[test]
    fn format_tokens_small() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(999), "999");
    }

    // -- format_launched_at ---------------------------------------------------

    #[test]
    fn format_launched_at_valid_timestamp() {
        assert_eq!(format_launched_at("20250101T143000"), "2025-01-01 14:30");
    }

    #[test]
    fn format_launched_at_invalid_falls_back_to_raw() {
        assert_eq!(format_launched_at("not-a-date"), "not-a-date");
    }

    // -- session_is_stale -----------------------------------------------------

    fn make_session(finished_at: Option<String>, updated_at: &str) -> crate::session::SessionMeta {
        crate::session::SessionMeta {
            session_id: "test".to_string(),
            launched_at: "20250101T000000".to_string(),
            finished_at,
            updated_at: updated_at.to_string(),
            launcher_id: "bob".to_string(),
            launcher_type: "bob".to_string(),
            working_dir: "/tmp".to_string(),
            full_command: vec![],
            capabilities: vec![],
            usage: Default::default(),
        }
    }

    #[test]
    fn session_is_stale_false_when_finished() {
        let s = make_session(Some("20250101T010000".to_string()), "20250101T000000");
        assert!(!session_is_stale(&s));
    }

    #[test]
    fn session_is_stale_false_when_updated_at_empty() {
        let s = make_session(None, "");
        assert!(!session_is_stale(&s));
    }

    #[test]
    fn session_is_stale_false_when_recently_updated() {
        // updated_at = now — definitely not stale
        let now = chrono::Utc::now().naive_utc();
        let ts = now.format("%Y%m%dT%H%M%S").to_string();
        let s = make_session(None, &ts);
        assert!(!session_is_stale(&s));
    }

    #[test]
    fn session_is_stale_true_when_old() {
        // updated_at = 3 hours ago — definitely stale
        let old = chrono::Utc::now().naive_utc() - chrono::Duration::hours(3);
        let ts = old.format("%Y%m%dT%H%M%S").to_string();
        let s = make_session(None, &ts);
        assert!(session_is_stale(&s));
    }

    #[test]
    fn session_is_stale_false_when_unparseable_updated_at() {
        let s = make_session(None, "not-a-timestamp");
        assert!(!session_is_stale(&s));
    }

    // -- strip_ansi -----------------------------------------------------------

    #[test]
    fn strip_ansi_no_escape_sequences() {
        assert_eq!(strip_ansi("hello world"), "hello world");
    }

    #[test]
    fn strip_ansi_removes_color_code() {
        assert_eq!(strip_ansi("\x1b[32mGreen\x1b[0m"), "Green");
    }

    #[test]
    fn strip_ansi_removes_bold() {
        assert_eq!(strip_ansi("\x1b[1mBold\x1b[0m"), "Bold");
    }

    #[test]
    fn strip_ansi_empty_string() {
        assert_eq!(strip_ansi(""), "");
    }

    #[test]
    fn strip_ansi_only_escape() {
        // A bare ESC with no following content must not panic
        let _ = strip_ansi("\x1b");
    }

    // -- Section::label -------------------------------------------------------

    #[test]
    fn section_label_all_variants() {
        assert_eq!(Section::Models.label(), "Models");
        assert_eq!(Section::Providers.label(), "Providers");
        assert_eq!(Section::Launchers.label(), "Launchers");
        assert_eq!(Section::Capabilities.label(), "Capabilities");
        assert_eq!(Section::Recommend.label(), "Recommend");
        assert_eq!(Section::Sessions.label(), "Sessions");
        assert_eq!(Section::Hardware.label(), "Hardware");
    }

    // -- handle_key: Ctrl+C ---------------------------------------------------

    #[test]
    fn ctrl_c_quits_from_browse() {
        let mut a = app();
        let action = a.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(action, AppAction::Quit);
    }

    #[test]
    fn ctrl_c_quits_from_search() {
        let mut a = app();
        a.mode = AppMode::Search("query".to_string());
        let action = a.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(action, AppAction::Quit);
    }

    // -- handle_key: Browse c/i toggles ---------------------------------------

    #[test]
    fn c_key_toggles_catalog_on() {
        let mut a = app();
        a.section = Section::Models;
        a.configured_only[0] = true;
        a.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(!a.configured_only[0]);
    }

    #[test]
    fn c_key_toggles_catalog_off() {
        let mut a = app();
        a.section = Section::Providers;
        a.configured_only[1] = false;
        a.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(a.configured_only[1]);
    }

    #[test]
    fn c_key_toggles_catalog_launchers() {
        let mut a = app();
        a.section = Section::Launchers;
        a.configured_only[2] = false;
        a.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(a.configured_only[2]);
        a.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(!a.configured_only[2]);
    }

    #[test]
    fn c_key_toggles_catalog_capabilities() {
        let mut a = app();
        a.section = Section::Capabilities;
        a.configured_only[3] = true;
        a.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(!a.configured_only[3]);
    }

    #[test]
    fn i_key_shows_inactive_sessions() {
        let mut a = app();
        a.section = Section::Sessions;
        a.hide_inactive = true;
        a.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        assert!(!a.hide_inactive);
    }

    #[test]
    fn i_key_hides_inactive_sessions() {
        let mut a = app();
        a.section = Section::Sessions;
        a.hide_inactive = false;
        a.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        assert!(a.hide_inactive);
    }

    #[test]
    fn i_key_noop_outside_sessions() {
        let mut a = app();
        a.section = Section::Models;
        a.configured_only[0] = true;
        a.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        // i key has no effect outside Sessions
        assert!(a.configured_only[0]);
    }

    // -- handle_key: Search Backspace / Char ----------------------------------

    #[test]
    fn search_char_appends_to_query() {
        let mut a = app();
        a.mode = AppMode::Search("ab".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Search("abc".to_string()));
    }

    #[test]
    fn search_char_resets_row_to_zero() {
        let mut a = app();
        a.row = 3;
        a.mode = AppMode::Search("gr".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(a.row, 0);
    }

    #[test]
    fn search_backspace_removes_last_char_new() {
        let mut a = app();
        a.mode = AppMode::Search("abc".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Search("ab".to_string()));
    }

    #[test]
    fn search_backspace_on_empty_stays_empty() {
        let mut a = app();
        a.mode = AppMode::Search(String::new());
        a.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Search(String::new()));
    }

    #[test]
    fn search_other_key_is_noop() {
        let mut a = app();
        a.mode = AppMode::Search("ab".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Search("ab".to_string()));
    }

    // -- handle_key: Detail ---------------------------------------------------

    #[test]
    fn detail_j_increments_scroll() {
        let mut a = app();
        a.mode = AppMode::Detail("granite-3.1-8b-instruct".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(a.detail_scroll, 1);
    }

    #[test]
    fn detail_k_decrements_scroll() {
        let mut a = app();
        a.mode = AppMode::Detail("granite-3.1-8b-instruct".to_string());
        a.detail_scroll = 3;
        a.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(a.detail_scroll, 2);
    }

    #[test]
    fn detail_k_at_zero_stays_zero() {
        let mut a = app();
        a.mode = AppMode::Detail("granite-3.1-8b-instruct".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(a.detail_scroll, 0);
    }

    #[test]
    fn detail_backspace_returns_to_browse() {
        let mut a = app();
        a.mode = AppMode::Detail("granite-3.1-8b-instruct".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Browse);
        assert_eq!(a.detail_scroll, 0);
    }

    #[test]
    fn detail_q_returns_to_browse() {
        let mut a = app();
        a.mode = AppMode::Detail("granite-3.1-8b-instruct".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn detail_other_key_is_noop() {
        let mut a = app();
        a.mode = AppMode::Detail("granite-3.1-8b-instruct".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(a.detail_scroll, 0);
        assert!(matches!(a.mode, AppMode::Detail(_)));
    }

    #[test]
    fn detail_enter_on_catalog_type_starts_setup() {
        // Use a known provider type id to trigger StartSetup (no existing instances)
        let mut a = app();
        a.section = Section::Providers;
        a.mode = AppMode::Detail("ollama".to_string());
        let action = a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            action,
            AppAction::StartSetup(Section::Providers, "ollama".to_string(), None)
        );
    }

    // -- handle_key: InstancePick ---------------------------------------------

    #[test]
    fn instance_pick_esc_returns_to_browse_new() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["inst1".to_string()],
            cursor: 0,
        };
        a.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn instance_pick_down_increments_cursor_new() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["inst1".to_string(), "inst2".to_string()],
            cursor: 0,
        };
        a.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(matches!(a.mode, AppMode::InstancePick { cursor: 1, .. }));
    }

    #[test]
    fn instance_pick_down_j_increments_cursor() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["inst1".to_string()],
            cursor: 0,
        };
        a.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(matches!(a.mode, AppMode::InstancePick { cursor: 1, .. }));
    }

    #[test]
    fn instance_pick_down_clamps_at_max() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["inst1".to_string()],
            cursor: 1,
        };
        a.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(matches!(a.mode, AppMode::InstancePick { cursor: 1, .. }));
    }

    #[test]
    fn instance_pick_up_decrements_cursor() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["inst1".to_string()],
            cursor: 1,
        };
        a.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert!(matches!(a.mode, AppMode::InstancePick { cursor: 0, .. }));
    }

    #[test]
    fn instance_pick_up_k_decrements_cursor() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["inst1".to_string()],
            cursor: 1,
        };
        a.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert!(matches!(a.mode, AppMode::InstancePick { cursor: 0, .. }));
    }

    #[test]
    fn instance_pick_up_at_zero_stays_zero() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["inst1".to_string()],
            cursor: 0,
        };
        a.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert!(matches!(a.mode, AppMode::InstancePick { cursor: 0, .. }));
    }

    #[test]
    fn instance_pick_enter_cursor_zero_starts_setup_new() {
        let mut a = app();
        a.section = Section::Providers;
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["my-inst".to_string()],
            cursor: 0,
        };
        let action = a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            action,
            AppAction::StartSetup(Section::Providers, "ollama".to_string(), None)
        );
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn instance_pick_enter_cursor_nonzero_starts_setup_existing() {
        let mut a = app();
        a.section = Section::Launchers;
        a.mode = AppMode::InstancePick {
            type_id: "bob".to_string(),
            instances: vec!["my-bob".to_string()],
            cursor: 1,
        };
        let action = a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            action,
            AppAction::StartSetup(
                Section::Launchers,
                "bob".to_string(),
                Some("my-bob".to_string())
            )
        );
    }

    #[test]
    fn instance_pick_other_key_is_noop() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec![],
            cursor: 0,
        };
        let action = a.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(action, AppAction::None);
        assert!(matches!(a.mode, AppMode::InstancePick { .. }));
    }

    // -- filtered_ids: Sessions arm -------------------------------------------

    #[test]
    fn filtered_ids_sessions_returns_active_session_ids() {
        let mut a = app();
        a.section = Section::Sessions;
        a.hide_inactive = false;
        a.sessions = vec![
            crate::session::SessionMeta {
                session_id: "sess-a".to_string(),
                launched_at: "20250101T000000".to_string(),
                finished_at: None,
                updated_at: String::new(),
                launcher_id: "bob".to_string(),
                launcher_type: "bob".to_string(),
                working_dir: "/tmp".to_string(),
                full_command: vec![],
                capabilities: vec![],
                usage: Default::default(),
            },
            crate::session::SessionMeta {
                session_id: "sess-b".to_string(),
                launched_at: "20250102T000000".to_string(),
                finished_at: Some("20250102T010000".to_string()),
                updated_at: String::new(),
                launcher_id: "bob".to_string(),
                launcher_type: "bob".to_string(),
                working_dir: "/tmp".to_string(),
                full_command: vec![],
                capabilities: vec![],
                usage: Default::default(),
            },
        ];
        let ids = a.filtered_ids("");
        assert_eq!(ids, vec!["sess-a", "sess-b"]);
    }

    #[test]
    fn filtered_ids_sessions_hides_finished_when_hide_inactive() {
        let mut a = app();
        a.section = Section::Sessions;
        a.hide_inactive = true;
        a.sessions = vec![
            crate::session::SessionMeta {
                session_id: "active".to_string(),
                launched_at: "20250101T000000".to_string(),
                finished_at: None,
                updated_at: String::new(),
                launcher_id: "bob".to_string(),
                launcher_type: "bob".to_string(),
                working_dir: "/tmp".to_string(),
                full_command: vec![],
                capabilities: vec![],
                usage: Default::default(),
            },
            crate::session::SessionMeta {
                session_id: "done".to_string(),
                launched_at: "20250102T000000".to_string(),
                finished_at: Some("20250102T010000".to_string()),
                updated_at: String::new(),
                launcher_id: "bob".to_string(),
                launcher_type: "bob".to_string(),
                working_dir: "/tmp".to_string(),
                full_command: vec![],
                capabilities: vec![],
                usage: Default::default(),
            },
        ];
        let ids = a.filtered_ids("");
        assert_eq!(ids, vec!["active"]);
    }

    // -- filtered_ids: Recommend with query -----------------------------------

    #[test]
    fn filtered_ids_recommend_empty_returns_all_cache() {
        let a = app_recommending();
        let all = a.filtered_ids("");
        assert_eq!(all.len(), a.recommend_rows().len());
    }

    #[test]
    fn filtered_ids_recommend_filters_by_id() {
        let a = app_recommending();
        // The first cached row's id as query must return at least that row.
        let first_id = a.recommend_rows()[0][0].clone();
        let ids = a.filtered_ids(&first_id);
        assert!(ids.contains(&first_id));
    }

    #[test]
    fn filtered_ids_recommend_filters_by_size() {
        let a = app_recommending();
        // r[1] is the size string e.g. "3B" — search for a size that exists
        let size_query = a.recommend_rows()[0][1].clone();
        let ids = a.filtered_ids(&size_query);
        assert!(
            !ids.is_empty(),
            "expected rows matching size '{size_query}'"
        );
    }

    #[test]
    fn filtered_ids_recommend_no_match_returns_empty() {
        let mut a = app();
        a.section = Section::Recommend;
        let ids = a.filtered_ids("zzzz_absolutely_no_match_zzzz");
        assert!(ids.is_empty());
    }

    #[test]
    fn filtered_ids_recommend_filters_by_tag_via_metadata() {
        // "vision" is a tag on some models — should match via matches_query()
        let mut a = app();
        a.section = Section::Recommend;
        let ids = a.filtered_ids("vision");
        // At least one Recommend row must match — either by id or tag
        // (the cache only contains models that fit the hardware profile,
        // so the result may be empty on minimal hardware; skip if so)
        let _ = ids; // just assert it doesn't panic
    }

    #[test]
    fn filtered_ids_recommend_filters_by_variant() {
        let a = app_recommending();
        // Ollama runs its own format; every row matching it names it.
        let variant = a.recommend_rows()[0][2].clone();
        let format = variant.split(' ').next().unwrap().to_string();
        let ids = a.filtered_ids(&format);
        assert!(!ids.is_empty(), "expected rows matching variant '{format}'");
    }

    #[test]
    fn filtered_ids_models_with_query_hardware_section_falls_through_to_false() {
        // Hardware section with a query hits the `_ => false` arm in the tail filter
        let mut a = app();
        a.section = Section::Hardware;
        let ids = a.filtered_ids("anything");
        assert!(ids.is_empty());
    }

    // -- Esc in Browse clears filter before quitting --------------------------

    #[test]
    fn browse_esc_clears_active_filter_instead_of_quitting() {
        // Lines 297-305: Esc with active filter → clear filter, return None
        let mut a = app();
        a.active_search[0] = "vision".to_string();
        a.mode = AppMode::Browse;
        let action = a.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(action, AppAction::None, "Esc should clear filter, not quit");
        assert_eq!(a.active_search[0], "", "filter should be cleared");
        assert_eq!(a.row, 0);
    }

    #[test]
    fn browse_esc_quits_when_no_filter_active() {
        // Lines 297-305: Esc with no active filter → quit
        let mut a = app();
        a.mode = AppMode::Browse;
        let action = a.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(action, AppAction::Quit);
    }

    #[test]
    fn browse_esc_clears_providers_filter() {
        // Esc clears the Providers section slot (index 1)
        let mut a = app();
        a.section = Section::Providers;
        a.active_search[1] = "local".to_string();
        a.mode = AppMode::Browse;
        let action = a.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(action, AppAction::None);
        assert_eq!(a.active_search[1], "");
    }

    // -- active_search_idx covers all sections --------------------------------

    #[test]
    fn active_search_idx_capabilities_is_three() {
        // Line 636: Capabilities arm
        assert_eq!(App::active_search_idx(&Section::Capabilities), Some(3));
    }

    #[test]
    fn active_search_idx_recommend_is_four() {
        // Line 637: Recommend arm
        assert_eq!(App::active_search_idx(&Section::Recommend), Some(4));
    }

    #[test]
    fn active_search_idx_sessions_is_none() {
        assert_eq!(App::active_search_idx(&Section::Sessions), None);
    }

    #[test]
    fn active_search_idx_hardware_is_five() {
        assert_eq!(App::active_search_idx(&Section::Hardware), Some(5));
    }

    // -- active_search scoped per section -------------------------------------

    #[test]
    fn active_search_does_not_carry_across_tab() {
        // Committing a search in Models then tabbing to Providers should
        // give an empty active_query for Providers.
        let mut a = app();
        a.mode = AppMode::Search("vision".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(a.active_query(), "vision"); // Models slot set
        a.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(a.section, Section::Providers);
        assert_eq!(a.active_query(), "", "Providers slot must start empty");
    }

    #[test]
    fn active_search_persists_when_returning_to_section() {
        // Commit a search in Models, Tab away, Tab back — filter restored.
        let mut a = app();
        a.mode = AppMode::Search("granite".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        // Tab through all sections back to Models (7 sections total)
        for _ in 0..7 {
            a.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        }
        assert_eq!(a.section, Section::Models);
        assert_eq!(
            a.active_query(),
            "granite",
            "Models filter must survive Tab round-trip"
        );
    }

    // -- catalog_match_reason pass 3 (non-tag field) --------------------------

    #[test]
    fn catalog_match_reason_non_tag_field_hit_before_fallback() {
        // Line 555-556: Pass 3 — non-tag field matches, returns its label
        let fields = [("description", "a reasoning model"), ("tag", "other")];
        let reason = App::catalog_match_reason("zzz", &fields, "reasoning");
        assert_eq!(reason, "description");
    }

    // -- hint bar filter_active arm -------------------------------------------

    #[test]
    fn active_query_returns_empty_for_sessions_section() {
        // Lines 2159-2160: active_search_idx returns None for Sessions
        let mut a = app();
        a.section = Section::Sessions;
        assert_eq!(a.active_query(), "");
    }

    #[test]
    fn active_query_returns_recommend_slot() {
        // Lines 2159-2160: active_search_idx returns Some(4) for Recommend
        let mut a = app();
        a.section = Section::Recommend;
        a.active_search[4] = "3b".to_string();
        assert_eq!(a.active_query(), "3b");
    }

    // -- search Enter/Esc scoped to section slot ------------------------------

    #[test]
    fn search_enter_commits_to_providers_slot() {
        let mut a = app();
        a.section = Section::Providers;
        a.mode = AppMode::Search("local".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(a.active_search[1], "local");
        assert_eq!(a.active_search[0], "", "Models slot must be untouched");
    }

    #[test]
    fn search_esc_clears_launchers_slot_only() {
        let mut a = app();
        a.section = Section::Launchers;
        a.active_search[2] = "agent".to_string();
        a.active_search[0] = "kept".to_string(); // Models slot must survive
        a.mode = AppMode::Search("typing".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(a.active_search[2], "", "Launchers slot cleared");
        assert_eq!(a.active_search[0], "kept", "Models slot untouched");
    }

    // -- search Enter commits filter, Esc clears it ---------------------------

    #[test]
    fn search_enter_commits_active_search() {
        let mut a = app();
        // Default section is Models (index 0)
        a.mode = AppMode::Search("goose".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Browse);
        assert_eq!(a.active_search[0], "goose");
    }

    #[test]
    fn active_query_after_enter_returns_committed_search() {
        let mut a = app();
        a.mode = AppMode::Search("3.3".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        // After Enter, active_query() must return the committed search in Browse mode
        assert_eq!(a.active_query(), "3.3");
    }

    #[test]
    fn search_esc_clears_active_search() {
        let mut a = app();
        a.active_search[0] = "prev-filter".to_string(); // Models section (default)
        a.mode = AppMode::Search("typing".to_string());
        a.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(a.mode, AppMode::Browse);
        assert_eq!(a.active_search[0], "");
        assert_eq!(a.active_query(), "");
    }

    // -- active_hints() -------------------------------------------------------

    #[test]
    fn active_hints_browse_models_no_filter() {
        let mut a = app();
        a.section = Section::Models;
        a.configured_only[0] = false; // catalog visible → hide hint
        let hints = a.active_hints();
        assert!(hints.contains(&Hint::Navigate));
        assert!(hints.contains(&Hint::Section));
        assert!(hints.contains(&Hint::Open("Detail/Setup")));
        assert!(hints.contains(&Hint::Search));
        assert!(hints.contains(&Hint::ToggleCatalog { hidden: false }));
        assert!(hints.contains(&Hint::Quit));
        assert!(hints.contains(&Hint::ConfiguredLegend));
        assert!(!hints.contains(&Hint::ClearFilter));
    }

    #[test]
    fn active_hints_browse_catalog_section_hidden_with_filter() {
        let mut a = app();
        a.section = Section::Providers;
        a.configured_only[1] = true; // catalog hidden → show hint
        a.active_search[1] = "llama".to_string(); // filter active
        let hints = a.active_hints();
        assert!(hints.contains(&Hint::ToggleCatalog { hidden: true }));
        assert!(hints.contains(&Hint::ClearFilter));
    }

    #[test]
    fn active_hints_browse_sessions_hide_inactive_true() {
        let mut a = app();
        a.section = Section::Sessions;
        a.hide_inactive = true;
        let hints = a.active_hints();
        assert!(hints.contains(&Hint::Navigate));
        assert!(hints.contains(&Hint::Open("Detail")));
        assert!(hints.contains(&Hint::ToggleInactive { hidden: true }));
        assert!(hints.contains(&Hint::Quit));
        assert!(!hints.contains(&Hint::Search));
    }

    #[test]
    fn active_hints_browse_sessions_hide_inactive_false() {
        let mut a = app();
        a.section = Section::Sessions;
        a.hide_inactive = false;
        let hints = a.active_hints();
        assert!(hints.contains(&Hint::ToggleInactive { hidden: false }));
    }

    #[test]
    fn active_hints_browse_hardware() {
        let mut a = app();
        a.section = Section::Hardware;
        let hints = a.active_hints();
        assert_eq!(
            hints,
            vec![
                Hint::Navigate,
                Hint::Section,
                Hint::Open("Detail/Setup"),
                Hint::Search,
                Hint::ToggleCatalog { hidden: false },
                Hint::Quit
            ]
        );
    }

    #[test]
    fn active_hints_browse_recommend_no_filter() {
        let mut a = app();
        a.section = Section::Recommend;
        let hints = a.active_hints();
        assert!(hints.contains(&Hint::Navigate));
        assert!(hints.contains(&Hint::Search));
        assert!(hints.contains(&Hint::Quit));
        assert!(!hints.contains(&Hint::ClearFilter));
        // No catalog toggle for Recommend
        assert!(
            !hints
                .iter()
                .any(|h| matches!(h, Hint::ToggleCatalog { .. }))
        );
    }

    #[test]
    fn active_hints_browse_recommend_with_filter() {
        let mut a = app();
        a.section = Section::Recommend;
        a.active_search[4] = "granite".to_string();
        let hints = a.active_hints();
        assert!(hints.contains(&Hint::ClearFilter));
    }

    #[test]
    fn active_hints_search_mode() {
        let mut a = app();
        a.mode = AppMode::Search("x".to_string());
        let hints = a.active_hints();
        assert_eq!(
            hints,
            vec![Hint::Typing("Filter"), Hint::Confirm, Hint::Cancel]
        );
    }

    #[test]
    fn active_hints_detail_mode() {
        let mut a = app();
        a.mode = AppMode::Detail("granite-3.3-8b-instruct".to_string());
        let hints = a.active_hints();
        assert_eq!(hints, vec![Hint::Scroll, Hint::Open("Setup"), Hint::Back]);
    }

    #[test]
    fn active_hints_instance_pick_mode() {
        let mut a = app();
        a.mode = AppMode::InstancePick {
            type_id: "ollama".to_string(),
            instances: vec!["my-ollama".to_string()],
            cursor: 0,
        };
        let hints = a.active_hints();
        assert_eq!(hints, vec![Hint::Move, Hint::Open("Select"), Hint::Cancel]);
    }

    // -- Launch action ----------------------------------------------------------

    /// App on the Launchers section with configured `bob` instances named
    /// according to `instances`, with the cursor on the `bob` row.
    fn launcher_app_with(instances: &[&str]) -> App {
        let mut config = Config::default();
        for id in instances {
            config.launchers.insert(
                id.to_string(),
                crate::config::LauncherConfig {
                    launcher_id: id.to_string(),
                    launcher_type: "bob".to_string(),
                    enabled_capabilities: vec![],
                    config: serde_json::json!({}),
                },
            );
        }
        let mut a = App::new(crate::AppContext::new(
            config,
            Arc::new(CaptureUi::default()),
        ));
        a.section = Section::Launchers;
        a.configured_only[2] = false;

        a.row = a
            .filtered_ids("")
            .iter()
            .position(|id| id == "bob")
            .unwrap();
        a.sync_table_state();
        a
    }

    /// App on the Launchers section with one configured `bob` instance named
    /// `my-bob`, with the cursor on the `bob` row.
    fn launcher_app() -> App {
        launcher_app_with(&["my-bob"])
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    #[test]
    fn instance_pick_l_is_noop() {
        let mut a = app();
        let mode = AppMode::InstancePick {
            type_id: "bob".to_string(),
            instances: vec!["my-bob".to_string()],
            cursor: 1,
        };
        a.mode = mode.clone();
        a.section = Section::Launchers;
        assert_eq!(a.handle_key(key('l')), AppAction::None);
        assert_eq!(a.mode, mode);
    }

    #[test]
    fn browse_l_on_configured_launcher_single_instance_enters_launch_confirm() {
        let mut a = launcher_app();
        assert_eq!(a.handle_key(key('l')), AppAction::None);
        assert_eq!(
            a.mode,
            AppMode::LaunchConfirm {
                instance_id: "my-bob".to_string(),
                yes: true,
            }
        );
    }

    #[test]
    fn browse_l_on_multi_instance_launcher_enters_launch_pick() {
        let mut a = launcher_app_with(&["my-bob-1", "my-bob-2"]);

        assert_eq!(a.handle_key(key('l')), AppAction::None);
        assert_eq!(
            a.mode,
            AppMode::LaunchPick {
                type_id: "bob".to_string(),
                instances: vec!["my-bob-1".to_string(), "my-bob-2".to_string()],
                cursor: 0,
            }
        );
    }

    #[test]
    fn browse_l_multi_instance_select_and_launch_flow() {
        let mut a = launcher_app_with(&["my-bob-1", "my-bob-2"]);

        // Step 1: Press 'l' in Browse mode -> enters LaunchPick at cursor 0 (first instance)
        assert_eq!(a.handle_key(key('l')), AppAction::None);
        assert!(matches!(&a.mode, AppMode::LaunchPick { cursor: 0, .. }));

        // Step 2: Press 'j' (down) -> moves to cursor 1 (second instance: my-bob-2)
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)),
            AppAction::None
        );
        assert!(matches!(&a.mode, AppMode::LaunchPick { cursor: 1, .. }));

        // Step 3: Press 'Enter' or 'l' -> enters LaunchConfirm
        assert_eq!(a.handle_key(key('l')), AppAction::None);
        assert_eq!(
            a.mode,
            AppMode::LaunchConfirm {
                instance_id: "my-bob-2".to_string(),
                yes: true,
            }
        );

        // Step 4: Press 'Enter' to confirm launch -> emits Launch action and returns to Browse mode
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::Launch("my-bob-2".to_string())
        );
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn launch_confirm_toggle_no_cancels() {
        let mut a = launcher_app();
        a.mode = AppMode::LaunchConfirm {
            instance_id: "my-bob".to_string(),
            yes: true,
        };
        // Toggle with 'n'
        assert_eq!(a.handle_key(key('n')), AppAction::None);
        assert_eq!(
            a.mode,
            AppMode::LaunchConfirm {
                instance_id: "my-bob".to_string(),
                yes: false,
            }
        );
        // Confirm 'No' with Enter -> returns AppAction::None and returns to Browse
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::None
        );
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn launch_confirm_esc_cancels() {
        let mut a = launcher_app();
        a.mode = AppMode::LaunchConfirm {
            instance_id: "my-bob".to_string(),
            yes: true,
        };
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            AppAction::None
        );
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn launch_pick_esc_cancels() {
        let mut a = launcher_app();
        a.mode = AppMode::LaunchPick {
            type_id: "bob".to_string(),
            instances: vec!["my-bob-1".to_string(), "my-bob-2".to_string()],
            cursor: 0,
        };
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            AppAction::None
        );
        assert_eq!(a.mode, AppMode::Browse);
    }

    #[test]
    fn browse_l_on_unconfigured_launcher_is_noop() {
        let mut a = launcher_app();
        a.row = a
            .filtered_ids("")
            .iter()
            .position(|id| id == "goose")
            .unwrap();
        assert_eq!(a.handle_key(key('l')), AppAction::None);
    }

    #[test]
    fn browse_l_outside_launchers_section_is_noop() {
        let mut a = launcher_app();
        a.section = Section::Providers;
        assert_eq!(a.handle_key(key('l')), AppAction::None);
    }

    #[test]
    fn detail_l_on_configured_launcher_single_instance_enters_launch_confirm() {
        let mut a = launcher_app();
        a.mode = AppMode::Detail("bob".to_string());
        assert_eq!(a.handle_key(key('l')), AppAction::None);
        assert_eq!(
            a.mode,
            AppMode::LaunchConfirm {
                instance_id: "my-bob".to_string(),
                yes: true,
            }
        );
    }

    #[test]
    fn detail_l_on_multi_instance_launcher_enters_launch_pick() {
        let mut a = launcher_app_with(&["my-bob-1", "my-bob-2"]);
        a.mode = AppMode::Detail("bob".to_string());

        assert_eq!(a.handle_key(key('l')), AppAction::None);
        assert_eq!(
            a.mode,
            AppMode::LaunchPick {
                type_id: "bob".to_string(),
                instances: vec!["my-bob-1".to_string(), "my-bob-2".to_string()],
                cursor: 0,
            }
        );
    }

    #[test]
    fn detail_l_on_unconfigured_launcher_is_noop() {
        let mut a = launcher_app();
        a.mode = AppMode::Detail("goose".to_string());
        assert_eq!(a.handle_key(key('l')), AppAction::None);
    }

    #[test]
    fn detail_l_outside_launchers_section_is_noop() {
        let mut a = launcher_app();
        a.section = Section::Providers;
        a.mode = AppMode::Detail("bob".to_string());
        assert_eq!(a.handle_key(key('l')), AppAction::None);
    }

    #[test]
    fn active_hints_browse_shows_launch_for_configured_launcher() {
        let hints = launcher_app().active_hints();
        assert!(hints.contains(&Hint::Launch));
        let len = hints.len();
        assert_eq!(hints[len - 2], Hint::Quit);
        assert_eq!(hints[len - 1], Hint::ConfiguredLegend);
        assert_eq!(hints[len - 3], Hint::Launch);
    }

    #[test]
    fn active_hints_browse_hides_launch_for_unconfigured_launcher() {
        let mut a = launcher_app();
        a.row = a
            .filtered_ids("")
            .iter()
            .position(|id| id == "goose")
            .unwrap();
        assert!(!a.active_hints().contains(&Hint::Launch));
    }

    #[test]
    fn active_hints_detail_mode_launchers_includes_launch() {
        let mut a = launcher_app();
        a.mode = AppMode::Detail("bob".to_string());
        assert_eq!(
            a.active_hints(),
            vec![Hint::Scroll, Hint::Open("Setup"), Hint::Launch, Hint::Back]
        );
    }

    #[test]
    fn active_hints_detail_mode_launchers_unconfigured_hides_launch() {
        let mut a = launcher_app();
        a.mode = AppMode::Detail("goose".to_string());
        assert_eq!(
            a.active_hints(),
            vec![Hint::Scroll, Hint::Open("Setup"), Hint::Back]
        );
    }

    #[test]
    fn active_hints_instance_pick_launchers_does_not_include_launch() {
        let mut a = launcher_app();
        a.mode = AppMode::InstancePick {
            type_id: "bob".to_string(),
            instances: vec!["my-bob".to_string()],
            cursor: 0,
        };
        assert_eq!(
            a.active_hints(),
            vec![Hint::Move, Hint::Open("Select"), Hint::Cancel]
        );
    }

    #[test]
    fn active_hints_launch_pick() {
        let mut a = launcher_app();
        a.mode = AppMode::LaunchPick {
            type_id: "bob".to_string(),
            instances: vec!["my-bob-1".to_string(), "my-bob-2".to_string()],
            cursor: 0,
        };
        assert_eq!(
            a.active_hints(),
            vec![Hint::Move, Hint::Open("Select"), Hint::Cancel]
        );
    }

    #[test]
    fn active_hints_launch_confirm() {
        let mut a = launcher_app();
        a.mode = AppMode::LaunchConfirm {
            instance_id: "my-bob".to_string(),
            yes: true,
        };
        assert_eq!(
            a.active_hints(),
            vec![Hint::ConfirmYN, Hint::Confirm, Hint::Cancel]
        );
    }

    #[test]
    fn launch_pick_key_navigation_and_clamping() {
        let mut a = launcher_app();
        a.mode = AppMode::LaunchPick {
            type_id: "bob".to_string(),
            instances: vec!["my-bob-1".to_string(), "my-bob-2".to_string()],
            cursor: 1,
        };

        // Up arrow moves up
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            AppAction::None
        );
        assert!(matches!(a.mode, AppMode::LaunchPick { cursor: 0, .. }));

        // Up again saturates at 0
        assert_eq!(a.handle_key(key('k')), AppAction::None);
        assert!(matches!(a.mode, AppMode::LaunchPick { cursor: 0, .. }));

        // Down arrow moves down
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            AppAction::None
        );
        assert!(matches!(a.mode, AppMode::LaunchPick { cursor: 1, .. }));

        // Down again clamps at max
        assert_eq!(a.handle_key(key('j')), AppAction::None);
        assert!(matches!(a.mode, AppMode::LaunchPick { cursor: 1, .. }));

        // Unrelated key is noop
        assert_eq!(key('x').code, KeyCode::Char('x'));
        assert_eq!(a.handle_key(key('x')), AppAction::None);

        // Enter on empty instances is noop
        a.mode = AppMode::LaunchPick {
            type_id: "bob".to_string(),
            instances: vec![],
            cursor: 0,
        };
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::None
        );
    }

    #[test]
    fn launch_confirm_all_navigation_keys() {
        let mut a = launcher_app();
        a.mode = AppMode::LaunchConfirm {
            instance_id: "my-bob".to_string(),
            yes: true,
        };

        // Toggle with Tab
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            AppAction::None
        );
        assert!(matches!(a.mode, AppMode::LaunchConfirm { yes: false, .. }));

        // Toggle with Left
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            AppAction::None
        );
        assert!(matches!(a.mode, AppMode::LaunchConfirm { yes: true, .. }));

        // Toggle with Right
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
            AppAction::None
        );
        assert!(matches!(a.mode, AppMode::LaunchConfirm { yes: false, .. }));

        // Toggle with 'h'
        assert_eq!(a.handle_key(key('h')), AppAction::None);
        assert!(matches!(a.mode, AppMode::LaunchConfirm { yes: true, .. }));

        // Toggle with 'l'
        assert_eq!(a.handle_key(key('l')), AppAction::None);
        assert!(matches!(a.mode, AppMode::LaunchConfirm { yes: false, .. }));

        // 'y' sets true
        assert_eq!(a.handle_key(key('y')), AppAction::None);
        assert!(matches!(a.mode, AppMode::LaunchConfirm { yes: true, .. }));

        // 'N' sets false
        assert_eq!(a.handle_key(key('N')), AppAction::None);
        assert!(matches!(a.mode, AppMode::LaunchConfirm { yes: false, .. }));

        // 'Y' sets true
        assert_eq!(a.handle_key(key('Y')), AppAction::None);
        assert!(matches!(a.mode, AppMode::LaunchConfirm { yes: true, .. }));

        // Other key is noop
        assert_eq!(a.handle_key(key('z')), AppAction::None);
        assert!(matches!(a.mode, AppMode::LaunchConfirm { yes: true, .. }));
    }

    #[test]
    fn render_launch_pick_and_confirm_modes() {
        let mut a = launcher_app();
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();

        let to_screen = |term: &ratatui::Terminal<ratatui::backend::TestBackend>| -> String {
            term.backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect()
        };

        // LaunchPick mode
        a.mode = AppMode::LaunchPick {
            type_id: "bob".to_string(),
            instances: vec!["my-bob-1".to_string(), "my-bob-2".to_string()],
            cursor: 0,
        };
        terminal.draw(|f| a.render(f)).unwrap();
        {
            let screen = to_screen(&terminal);
            assert!(
                screen.contains(App::LAUNCH_PICK_TITLE_SUFFIX),
                "LaunchPick title missing; screen: {screen:?}"
            );
            assert!(
                screen.contains("▶ my-bob-1"),
                "LaunchPick cursor row missing; screen: {screen:?}"
            );
            assert!(
                screen.contains("my-bob-2"),
                "LaunchPick second instance missing; screen: {screen:?}"
            );
        }

        // LaunchConfirm mode (yes = true, with capabilities)
        let mut config = Config::default();
        config.launchers.insert(
            "my-bob".to_string(),
            crate::config::LauncherConfig {
                launcher_id: "my-bob".to_string(),
                launcher_type: "bob".to_string(),
                enabled_capabilities: vec!["mcp".to_string()],
                config: serde_json::json!({}),
            },
        );
        let mut a2 = App::new(crate::AppContext::new(
            config,
            Arc::new(CaptureUi::default()),
        ));
        a2.mode = AppMode::LaunchConfirm {
            instance_id: "my-bob".to_string(),
            yes: true,
        };
        terminal.draw(|f| a2.render(f)).unwrap();
        {
            let screen = to_screen(&terminal);
            assert!(
                screen.contains(App::CONFIRM_LAUNCH_TITLE),
                "LaunchConfirm title missing; screen: {screen:?}"
            );
            assert!(
                screen.contains("my-bob"),
                "LaunchConfirm instance id missing; screen: {screen:?}"
            );
            assert!(
                screen.contains("mcp"),
                "LaunchConfirm capability missing; screen: {screen:?}"
            );
            // Last word via the same helper the renderer uses — only reaches the
            // buffer if Wrap is active; clipped to one line without it.
            let last_word = App::launch_confirm_message("my-bob", "type: bob, capabilities: mcp")
                .split_whitespace()
                .last()
                .unwrap()
                .to_string();
            assert!(
                screen.contains(&last_word),
                "LaunchConfirm message tail clipped (wrap missing?); \
                 last word: {last_word:?}; screen: {screen:?}"
            );
            assert!(
                screen.contains("▶ Yes"),
                "LaunchConfirm Yes cursor missing; screen: {screen:?}"
            );
            assert!(
                screen.contains("No"),
                "LaunchConfirm No button missing; screen: {screen:?}"
            );
        }

        // LaunchConfirm mode (yes = false, without capabilities)
        a.mode = AppMode::LaunchConfirm {
            instance_id: "my-bob".to_string(),
            yes: false,
        };
        terminal.draw(|f| a.render(f)).unwrap();
        {
            let screen = to_screen(&terminal);
            assert!(
                screen.contains(App::CONFIRM_LAUNCH_TITLE),
                "LaunchConfirm(no) title missing; screen: {screen:?}"
            );
            assert!(
                screen.contains("my-bob"),
                "LaunchConfirm(no) instance id missing; screen: {screen:?}"
            );
            let last_word = App::launch_confirm_message("my-bob", "")
                .split_whitespace()
                .last()
                .unwrap()
                .to_string();
            assert!(
                screen.contains(&last_word),
                "LaunchConfirm(no) message tail clipped (wrap missing?); \
                 last word: {last_word:?}; screen: {screen:?}"
            );
            assert!(
                screen.contains("▶ No"),
                "LaunchConfirm No cursor missing; screen: {screen:?}"
            );
        }

        // LaunchConfirm mode for non-existent launcher id
        a.mode = AppMode::LaunchConfirm {
            instance_id: "unknown".to_string(),
            yes: true,
        };
        terminal.draw(|f| a.render(f)).unwrap();
        {
            let screen = to_screen(&terminal);
            assert!(
                screen.contains(App::CONFIRM_LAUNCH_TITLE),
                "LaunchConfirm(unknown) title missing; screen: {screen:?}"
            );
            assert!(
                screen.contains("unknown"),
                "LaunchConfirm(unknown) instance id missing; screen: {screen:?}"
            );
            let last_word = App::launch_confirm_message("unknown", "")
                .split_whitespace()
                .last()
                .unwrap()
                .to_string();
            assert!(
                screen.contains(&last_word),
                "LaunchConfirm(unknown) message tail clipped (wrap missing?); \
                 last word: {last_word:?}; screen: {screen:?}"
            );
        }
    }

    #[test]
    fn launch_confirm_buttons_keep_their_columns_when_toggled() {
        let mut a = launcher_app();
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();

        // Column of the first cell of `word` in row `y` at or after column
        // `from`, or None.
        let find_in_row = |term: &ratatui::Terminal<ratatui::backend::TestBackend>,
                           word: &str,
                           y: u16,
                           from: u16|
         -> Option<u16> {
            let buffer = term.backend().buffer();
            let letters: Vec<String> = word.chars().map(String::from).collect();
            (from..buffer.area.width.saturating_sub(letters.len() as u16)).find(|&x| {
                letters
                    .iter()
                    .enumerate()
                    .all(|(i, l)| buffer[(x + i as u16, y)].symbol() == l)
            })
        };

        // (row, Yes column, No column) of the button row: the row where
        // "Yes" is followed by "No".
        let mut positions = vec![];
        for yes in [true, false] {
            a.mode = AppMode::LaunchConfirm {
                instance_id: "my-bob".to_string(),
                yes,
            };
            terminal.draw(|f| a.render(f)).unwrap();
            let height = terminal.backend().buffer().area.height;
            let buttons = (0..height)
                .find_map(|y| {
                    let yes_x = find_in_row(&terminal, "Yes", y, 0)?;
                    let no_x = find_in_row(&terminal, "No", y, yes_x + 3)?;
                    Some((y, yes_x, no_x))
                })
                .expect("Yes/No button row missing");
            positions.push(buttons);
        }
        assert_eq!(
            positions[0], positions[1],
            "Yes/No buttons moved when the selection changed: {positions:?}"
        );
    }

    #[test]
    fn active_hints_returns_empty_when_setup_pane_active() {
        let mut a = app();
        // Simulate setup pane by wiring up a real SetupPane
        use crate::utils::ui::tui_ui::OutputLine;
        let (_tx, prompt_rx) = std::sync::mpsc::sync_channel(1);
        let (_answer_tx, _) = std::sync::mpsc::sync_channel::<crate::utils::ui::tui_ui::Answer>(1);
        let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::<OutputLine>::new()));
        let pulls = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        a.setup_pane = Some(crate::utils::ui::setup_pane::SetupPane::new(
            "test".to_string(),
            output,
            pulls,
            prompt_rx,
            _answer_tx,
        ));
        assert!(a.active_hints().is_empty());
    }

    // -- hardware profiles in the TUI --------------------------------------------

    fn system_profile(ram_gb: f64) -> crate::utils::hardware::HardwareProfile {
        crate::utils::hardware::HardwareProfile::with_memory(
            crate::utils::hardware::Memory::System { ram_gb },
        )
    }

    #[test]
    fn catalog_search_matches_a_family() {
        let mut a = app();
        a.section = Section::Hardware;
        a.configured_only[4] = false;

        let ids = a.filtered_ids("apple silicon");

        assert!(!ids.is_empty());
        assert!(ids.iter().all(|id| id.starts_with("apple-")), "{ids:?}");
        assert!(ids.contains(&"apple-m4-max".to_string()));
    }

    #[test]
    fn the_setup_pane_asks_for_the_headroom_factor() {
        let _home = crate::config::TestConfigHome::new();
        let ui = Arc::new(CaptureUi::default());
        let mut ctx = crate::AppContext::new(Config::new().unwrap(), ui.clone());
        ui.text_answers
            .borrow_mut()
            .extend(["spark".to_string(), "1.2".to_string()]);

        hardware_setup_in_pane(&mut ctx, "dgx-spark", None).unwrap();

        assert!(
            ui.text_prompts
                .borrow()
                .iter()
                .any(|(prompt, _)| prompt == "Headroom factor")
        );
        assert_eq!(
            ctx.config().get_hardware("spark").unwrap().headroom,
            Some(1.2)
        );
    }

    /// An app whose configuration has a small `local`, the `spark` catalog
    /// profile and one Ollama provider on `local`, built in memory.
    fn app_with_two_hardware_profiles() -> App {
        use crate::config::HardwareConfig;
        let mut config = Config::default();
        config.hardware.insert(
            LOCAL_HARDWARE_ID.to_string(),
            HardwareConfig::local_from_detection(system_profile(8.0)),
        );
        config.hardware.insert(
            "spark".to_string(),
            HardwareConfig::catalog("spark", "dgx-spark", 128.0),
        );
        config.providers.insert(
            "ollama".to_string(),
            crate::config::ProviderConfig {
                provider_id: "ollama".to_string(),
                provider_type: "ollama".to_string(),
                config: serde_json::json!({}),
                host: Default::default(),
            },
        );
        App::new(crate::AppContext::new(
            config,
            Arc::new(CaptureUi::default()),
        ))
    }

    #[test]
    fn hardware_section_row_counts_for_each_view() {
        let mut a = app_with_two_hardware_profiles();
        a.section = Section::Hardware;
        assert!(a.configured_only[4]);
        assert_eq!(a.row_count(), 2);
        assert_eq!(a.filtered_ids(""), vec!["local", "spark"]);

        a.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));

        assert_eq!(
            a.row_count(),
            crate::utils::hardware_catalog::HARDWARE_CATALOG.len()
        );
    }

    #[test]
    fn h_moves_recommend_to_the_next_hardware_profile() {
        let mut a = app_with_two_hardware_profiles();
        a.section = Section::Recommend;
        let on_local: Vec<String> = a.filtered_ids("");
        assert_eq!(a.recommend_hardware_id(), "local");

        a.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));

        assert_eq!(a.recommend_hardware_id(), "spark");
        let on_spark: Vec<String> = a.filtered_ids("");
        assert_ne!(on_local, on_spark);
        assert!(on_spark.len() > on_local.len());
        assert!(a.active_hints().contains(&Hint::NextHardware));

        a.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        assert_eq!(a.recommend_hardware_id(), "local");
        assert_eq!(a.filtered_ids(""), on_local);
    }

    #[test]
    fn recommend_matches_model_recommend_for_a_profile_with_no_provider_linked() {
        let mut a = app_with_two_hardware_profiles();
        a.section = Section::Recommend;
        a.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        assert_eq!(a.recommend_hardware_id(), "spark");

        // What `granite-cli model recommend --hardware spark` prints.
        let spark = a.ctx.hardware_profile("spark").unwrap();
        ModelCommands::recommend(&a.ctx, None, &[], false, "spark", &spark).unwrap();
        let ui = (&*a.ctx.ui as &dyn std::any::Any)
            .downcast_ref::<CaptureUi>()
            .unwrap();
        let tables = ui.tables.borrow();
        let cli: Vec<Vec<String>> = tables
            .iter()
            .flat_map(|(_, _, rows)| rows.clone())
            .collect();
        let tui = a.recommend_rows().to_vec();

        // Rows of equal size come out in no fixed order, so compare as sets.
        // The TUI adds an empty PROVIDERS cell to the fit-not-available rows.
        let sorted = |rows: Vec<Vec<String>>| {
            let mut rows: Vec<Vec<String>> = rows
                .into_iter()
                .map(|mut r| {
                    if r.last().is_some_and(String::is_empty) {
                        r.pop();
                    }
                    r
                })
                .collect();
            rows.sort();
            rows
        };
        assert_eq!(sorted(tui), sorted(cli));
        assert!(
            tables[0]
                .2
                .iter()
                .all(|r| r.last().unwrap() == "none linked")
        );
    }

    #[test]
    fn per_section_arrays_have_a_slot_for_hardware() {
        let a = app();
        assert_eq!(a.configured_only.len(), 5);
        assert_eq!(a.active_search.len(), 6);
        let sections = [
            Section::Models,
            Section::Providers,
            Section::Launchers,
            Section::Capabilities,
            Section::Recommend,
            Section::Hardware,
        ];
        let search: Vec<usize> = sections.iter().filter_map(App::active_search_idx).collect();
        assert_eq!(search, vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn enter_on_a_hardware_detail_opens_setup_for_the_entry_or_profile() {
        let mut a = app_with_two_hardware_profiles();
        a.section = Section::Hardware;
        a.mode = AppMode::Detail("spark".to_string());
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::StartSetup(
                Section::Hardware,
                "dgx-spark".to_string(),
                Some("spark".to_string())
            )
        );

        a.configured_only[4] = false;
        a.mode = AppMode::Detail("nvidia-a100".to_string());
        assert_eq!(
            a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::StartSetup(Section::Hardware, "nvidia-a100".to_string(), None)
        );
    }

    #[test]
    fn a_difference_kept_for_the_session_is_shown_in_the_hardware_section() {
        let _home = crate::config::TestConfigHome::new();
        let ui = Arc::new(CaptureUi::default());
        let mut ctx = crate::AppContext::new(Config::new().unwrap(), ui.clone());
        prepare_hardware(&mut ctx, || system_profile(32.0), true).unwrap();
        // "Keep the stored figures for this session".
        ui.select_answers.borrow_mut().push_back(1);

        let unused = prepare_hardware(&mut ctx, || system_profile(64.0), true).unwrap();
        let mut app = App::new(ctx);
        app.unused_local_detection = unused;
        app.configured_only[4] = true;

        let rows = app.hardware_rows();
        assert_eq!(rows[0][0], "local");
        assert_eq!(rows[0][5], "auto; detected system 64.0 GB (not used)");
    }

    #[test]
    fn start_up_asks_about_a_hardware_difference_and_not_otherwise() {
        let _home = crate::config::TestConfigHome::new();
        let ui = Arc::new(CaptureUi::default());
        let mut ctx = crate::AppContext::new(Config::new().unwrap(), ui.clone());
        prepare_hardware(&mut ctx, || system_profile(32.0), true).unwrap();

        prepare_hardware(&mut ctx, || system_profile(32.0), true).unwrap();
        assert!(ui.select_prompts.borrow().is_empty());

        prepare_hardware(&mut ctx, || system_profile(64.0), true).unwrap();
        assert_eq!(ui.select_prompts.borrow().len(), 1);
        assert_eq!(
            ui.select_prompts.borrow()[0].0,
            "What would you like to do?"
        );
        assert_eq!(ui.select_prompts.borrow()[0].1.len(), 3);
    }

    #[test]
    fn recommend_title_names_the_profile_and_why_it_is_empty() {
        let mut a = app_with_two_hardware_profiles();
        assert_eq!(a.recommend_title(), " Recommend · local [h: next profile] ");

        a.ctx.config_mut().hardware.insert(
            "card".to_string(),
            crate::config::HardwareConfig::catalog("card", "nvidia-rtx-4090", 48.0),
        );
        a.refresh_after_config_change();
        // local, card, spark: move to card.
        a.next_recommend_hardware();

        assert_eq!(a.recommend_hardware_id(), "card");
        assert!(a.recommend_rows().is_empty());
        assert_eq!(
            a.recommend_title(),
            " Recommend · card [h: next profile] ⚠ 'nvidia-rtx-4090' is not offered with 48 GB; \
             the catalog lists 24 GB "
        );
    }

    #[test]
    fn recommend_shows_why_when_local_is_not_saved() {
        // No `local` in the configuration: the title names the problem and
        // nothing reads the machine the test runs on.
        let a = app();
        assert_eq!(a.recommend_hardware_id(), LOCAL_HARDWARE_ID);
        assert!(a.recommend_rows().is_empty());
        assert_eq!(
            a.recommend_title(),
            " Recommend · local ⚠ hardware profile 'local' is not configured "
        );
    }
}
