use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{Credential, DockEdgeSer, OutputHighlightRule, QuickCommand, Secret, Session};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WslProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub distribution: String,
    #[serde(default = "default_wsl_home")]
    pub directory: String,
}

fn default_wsl_home() -> String {
    "~".to_string()
}

/// Per-server group of saved SFTP panel path bookmarks. `server` is the
/// connection label (e.g. "user@host") the paths were collected under; the
/// panel only ever shows the group matching the tab it belongs to.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SftpBookmarkGroup {
    pub server: String,
    #[serde(default)]
    pub paths: Vec<String>,
}

/// A user-defined agent launcher (#427), for agent CLIs meatshell does not
/// detect by itself. `command` runs inside a local shell tab (PowerShell on
/// Windows, the login shell elsewhere), optionally starting in `directory`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustomAgent {
    pub id: String,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub directory: String,
}

/// A user-defined local shell (#538), e.g. nushell, MSYS2 zsh or fish. Unlike
/// a custom agent, `program` is started directly as the tab's shell (no
/// PowerShell around it), with `args` (one line, split like a command line)
/// and an optional start `directory`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustomShell {
    pub id: String,
    pub name: String,
    pub program: String,
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub directory: String,
}

fn default_true() -> bool {
    true
}

// MCP / remote-control defaults. Fail-closed: the automation surface (tools
// gated by these flags) must stay off until the user explicitly enables it,
// both for new installs and for legacy configs missing the field (serde fills
// the default). Previously these returned `true` as preview-stage conveniences;
// the upstream-style note said to flip them before a stable release — that
// release is this build.
fn default_mcp_preview_enabled() -> bool {
    false
}

/// Ships with the "幻想 3048" sci-fi wallpaper on by default (a dark theme). New
/// installs and users upgrading from before the wallpaper feature get it; once
/// the user picks anything (including "无"/none, stored as ""), their choice is
/// saved and sticks.
fn default_wallpaper() -> String {
    // Serde default for the `wallpaper` field: kept at the old "幻想 3048" so an
    // *existing* config that predates the field stays on tech — `migrate_defaults`
    // then advances default-following users through the migration chain. Brand-new
    // installs get the current default straight from `fresh_config`.
    "builtin:tech".to_string()
}

fn default_search_history_limit() -> u32 {
    5000
}

/// Bump when `migrate_defaults` gains a new one-time default-layout change.
pub const DEFAULTS_REV: u32 = 4;

pub(crate) const PREVIOUS_DEFAULT_WALLPAPER_TRANSPARENCY: f32 = 0.38;
pub(crate) const PREVIOUS_DEFAULT_WALLPAPER_OVERLAY: f32 =
    1.0 - PREVIOUS_DEFAULT_WALLPAPER_TRANSPARENCY;
pub(crate) const DEFAULT_WALLPAPER_TRANSPARENCY: f32 = 0.60;
pub(crate) const DEFAULT_WALLPAPER_OVERLAY: f32 = 1.0 - DEFAULT_WALLPAPER_TRANSPARENCY;
/// Wallpaper transparency each display mode starts from: choosing a mode in
/// Settings moves the transparency slider here, and it stays adjustable. A
/// sharp wallpaper needs more panel behind text; a blurred one can show more.
pub(crate) const TRANSPARENT_MODE_WALLPAPER_TRANSPARENCY: f32 = 0.20;
pub(crate) const FROSTED_MODE_WALLPAPER_TRANSPARENCY: f32 = 0.60;

pub(crate) fn default_sidebar_width() -> f32 {
    220.0
}
pub(crate) fn default_sidebar_height() -> f32 {
    240.0
}
pub(crate) fn default_sftp_width() -> f32 {
    380.0
}
pub(crate) fn default_sftp_height() -> f32 {
    220.0
}
pub(crate) fn default_sftp_tree_width() -> f32 {
    160.0
}

pub(crate) fn default_sftp_visible_columns() -> Vec<String> {
    ["name", "type", "size", "modified", "permissions", "owner", "group"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

pub(crate) fn default_quick_panel_width() -> f32 {
    260.0
}

pub(crate) fn default_quick_panel_height() -> f32 {
    220.0
}

pub(crate) fn default_ai_panel_width() -> f32 {
    320.0
}

/// AI agent mode asks before every state-changing tool call by default
/// (fail-safe: the user confirms what the AI does to their servers).
pub(crate) fn default_ai_require_tool_approval() -> bool {
    true
}

/// Smart mode only auto-executes read-only calls by default; anything above
/// `low` asks.
pub(crate) fn default_ai_auto_execute_max_risk() -> String {
    "low".to_string()
}

pub(crate) fn default_ai_max_agent_steps() -> u16 {
    8
}

pub(crate) fn default_ai_context_line_limit() -> u32 {
    50
}

pub(crate) fn default_ai_panel_height() -> f32 {
    420.0
}

/// On-disk layout. Keep additive to ease forward-compat.
/// Do not construct new-user configs via `Default`; use `fresh_config()` or
/// serde deserialization.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ConfigFile {
    #[serde(default)]
    pub sessions: Vec<Session>,
    /// Saved SSH logins shared by sessions (#526). Secrets are encrypted at
    /// rest like session passwords.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credentials: Vec<Credential>,
    /// User-managed WSL launch entries. An empty list keeps the implicit default
    /// WSL entry for backwards compatibility.
    #[serde(default)]
    pub wsl_profiles: Vec<WslProfile>,
    /// User-defined agent launchers shown next to the detected ones (#427).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_agents: Vec<CustomAgent>,
    /// Folder every agent launcher starts in (#629). Empty = the user's home,
    /// which is what a shell opens in by itself.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent_directory: String,
    /// Working folders picked for each agent launcher (`agent:<key>` as the
    /// key), newest first. The folder picker preselects the first entry, so
    /// reopening an agent returns to where it last ran.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_directories: BTreeMap<String, Vec<String>>,
    /// User-defined local shells listed with the built-in ones (#538).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_shells: Vec<CustomShell>,
    /// Edits to and removals of the built-in / detected shells and agents
    /// (#612), keyed by launcher id (`system:pwsh`, `agent:claude`, …).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub launcher_overrides: std::collections::BTreeMap<String, super::LauncherOverride>,
    /// Preset SFTP download directory. Empty = ask each time.
    #[serde(default)]
    pub download_dir: String,
    /// UI language code: "zh" (default) or "en".
    #[serde(default)]
    pub language: String,
    /// Theme preference: "system" (default) | "dark" | "light".
    #[serde(default)]
    pub theme_pref: String,
    /// Platform renderer preference. Windows uses software/auto/gpu; macOS uses
    /// software/femtovg/skia. Missing or foreign-platform values use the platform default.
    #[serde(default)]
    pub renderer_mode: String,
    /// Whether the one-time "GPU renderer for high-DPI / multi-monitor" hint was
    /// already shown (Windows software-renderer installs).
    #[serde(default)]
    pub renderer_gpu_hint_shown: bool,
    /// Terminal font family. Empty = the built-in default ("Meatshell Mono").
    #[serde(default)]
    pub font_family: String,
    /// Terminal font size in px. 0 = the built-in default.
    #[serde(default)]
    pub font_size: u32,
    /// Terminal line-height multiplier. 0 means the default 1.0.
    #[serde(default)]
    pub terminal_line_spacing: f32,
    /// Force regular terminal text to render with a bold face (#262).
    #[serde(default)]
    pub terminal_bold: bool,
    /// Terminal insertion cursor shape: block (default), bar, or underline (#275).
    #[serde(default)]
    pub terminal_cursor_style: String,
    /// Custom terminal cursor colour as #RRGGBB. Empty follows the theme (#275).
    #[serde(default)]
    pub terminal_cursor_color: String,
    /// Stored inverted so missing/legacy config keeps the automatic plain-text
    /// output highlighter enabled by default.
    #[serde(default)]
    pub output_highlight_disabled: bool,
    /// Built-in output highlight preset: "log" (default) or "devops".
    #[serde(default)]
    pub output_highlight_preset: String,
    /// User-defined rules applied before the selected built-in preset.
    #[serde(default)]
    pub output_highlight_rules: Vec<OutputHighlightRule>,
    /// Stored inverted so complete JSON lines are formatted and syntax-coloured
    /// by default while still allowing users to preserve byte-for-byte display.
    #[serde(default)]
    pub json_format_disabled: bool,
    /// Stored inverted so the built-in SFTP editor's syntax highlighting is on
    /// by default while remaining switchable under Settings → SFTP.
    #[serde(default)]
    pub editor_highlight_disabled: bool,
    // ── Action links (terminal clickable patterns) ─────────────────────────
    /// Enables terminal action links (IPv4 / host:port / http(s) URLs). One
    /// global switch; individual matcher kinds can be toggled below. Defaults
    /// to ON for new and existing configs (additive feature, links are drawn
    /// only on hover and require a modifier + click to activate).
    #[serde(default = "default_true")]
    pub action_links_enabled: bool,
    #[serde(default = "default_true")]
    pub action_links_ipv4: bool,
    #[serde(default = "default_true")]
    pub action_links_host_port: bool,
    #[serde(default = "default_true")]
    pub action_links_url: bool,
    // ── Terminal search ───────────────────────────────────────────────────
    /// Search mode: false = live buffer only (legacy), true = full scrollback
    /// history navigation. Persisted so the toggle sticks across sessions.
    #[serde(default)]
    pub search_history_mode: bool,
    /// Cap for full-history search results (0 = the default of 5000).
    #[serde(default = "default_search_history_limit")]
    pub search_history_limit: u32,
    // ── Large-output backpressure ─────────────────────────────────────────
    /// Soft backpressure (throttled reads + render downshift + banner) for
    /// large-output bursts. Defaults ON (additive; existing 33/8/100ms gating
    /// stays untouched, this only adds the pressure signal + banner).
    #[serde(default = "default_true")]
    pub output_backpressure_enabled: bool,
    // ── SFTP transfer queue ───────────────────────────────────────────────
    /// Concurrent transfer workers (1..=4). 0 = default (2).
    #[serde(default)]
    pub sftp_queue_concurrency: u32,
    /// Per-transfer rate limit in KiB/s (0 = unlimited).
    #[serde(default)]
    pub sftp_queue_rate_limit_kbps: u32,
    /// Duplicate-target policy: "ask" | "overwrite" | "skip" | "rename" (#v0.7.2).
    #[serde(default)]
    pub sftp_queue_dedup: String,
    /// Preserve the remote file's mtime after upload/download.
    #[serde(default)]
    pub sftp_queue_preserve_mtime: bool,
    /// Saved SFTP panel path bookmarks grouped per server (`add_sftp_bookmark`
    /// moves a re-added path to the end of that server's list).
    #[serde(default)]
    pub sftp_bookmarks: Vec<SftpBookmarkGroup>,
    // ── Command-history filters (fuzzy suggestions) ───────────────────────
    /// Minimum command length (chars) recorded in command history. 0 = no min.
    #[serde(default)]
    pub command_history_min_len: u32,
    /// Maximum command length (chars) recorded in command history. 0 = no max.
    #[serde(default)]
    pub command_history_max_len: u32,
    // ── Grace auto-reconnect (#P3-H) ──────────────────────────────────────
    /// Automatically reconnect a dropped (non-local) tab in place. Opt-in.
    #[serde(default)]
    pub auto_reconnect_enabled: bool,
    /// Max consecutive auto-reconnect attempts per tab before giving up. 0 = default (5).
    #[serde(default)]
    pub auto_reconnect_max_attempts: u32,
    /// Seconds between auto-reconnect scans. 0 = default (5).
    #[serde(default)]
    pub auto_reconnect_interval_secs: u64,
    /// Record terminal output of new tabs to plain-text session logs (#265).
    /// Off by default; saved sessions can override it either way.
    #[serde(default)]
    pub session_log_enabled: bool,
    /// Folder for session logs. Empty = `<log dir>/sessions`.
    #[serde(default)]
    pub session_log_dir: String,
    /// Global UI scale in percent (#100). 0 = default (100%).
    #[serde(default)]
    pub ui_scale: u32,
    /// Immersive wallpaper id: "" = none, "builtin:light" / "builtin:dark" /
    /// "builtin:tech", or a filesystem path to a custom image. Drives the
    /// wallpaper + tinted theme. Defaults to the "幻想 3048" built-in.
    #[serde(default = "default_wallpaper")]
    pub wallpaper: String,
    /// Explicit session groups/folders (#41), including empty ones so a folder
    /// can exist before any session is moved into it. "default" is implicit and
    /// not stored here.
    #[serde(default)]
    pub groups: Vec<String>,
    /// Quick Connect folders that were collapsed when the UI was last used.
    /// `None` is a legacy/new config and starts with every folder collapsed;
    /// `Some([])` means the user explicitly expanded every folder.
    #[serde(default)]
    pub collapsed_session_groups: Option<Vec<String>>,
    /// Quick Connect folder label colours (#561): display group name
    /// ("default" for ungrouped, "system"/"agents" for the built-in folders)
    /// → lowercase `#rrggbb`. Folders without an entry use the theme colours.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub session_group_colors: std::collections::BTreeMap<String, String>,
    /// Quick Connect folders the user moved by hand (#654), as full paths in
    /// display order. A folder that is not listed sorts after its listed
    /// siblings, alphabetically; empty = everything alphabetical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_group_order: Vec<String>,
    /// Stored inverted ("don't follow") so both serde and the Default derive
    /// yield `false` = the feature defaults to ON: the SFTP panel follows the
    /// terminal's cd (OSC 7) unless the user opts out in Interface settings.
    #[serde(default)]
    pub sftp_no_follow_cd: bool,
    /// Always prompt for the save location on each download instead of using the
    /// preset download dir. Defaults to false (#87).
    #[serde(default)]
    pub download_always_ask: bool,
    /// Retain interrupted SFTP downloads for a later retry.
    #[serde(default)]
    pub download_resume: bool,
    /// Hide the quick-command bar under the terminal. Defaults to false.
    #[serde(default)]
    pub hide_cmd_bar: bool,
    /// Stored inverted so multiline paste confirmation remains enabled for
    /// existing configurations unless the user explicitly disables it (#300).
    #[serde(default)]
    pub paste_confirm_disabled: bool,
    /// Right-click copies a selection or pastes when no selection exists.
    #[serde(default)]
    pub right_click_copy: bool,
    /// Stored inverted so configs from before #605 get the default: remote
    /// programs (tmux, Claude Code, Codex, Neovim) may copy to the local
    /// clipboard with OSC 52. Reading the clipboard is never allowed.
    #[serde(default)]
    pub osc52_clipboard_disabled: bool,
    /// Stored inverted so Ctrl+Alt+V, Shift+Insert, and middle-click paste stay
    /// enabled for existing users (#300).
    #[serde(default)]
    pub extra_paste_shortcuts_disabled: bool,
    /// Stored inverted so inline terminal command completion hints stay enabled
    /// for existing users unless explicitly turned off in Input settings.
    #[serde(default)]
    pub prompt_hint_disabled: bool,
    /// User-customised keyboard shortcuts: action id → chord string such as
    /// "Ctrl+Shift+C". Only overrides are stored; an action missing here uses
    /// its built-in (platform-specific) default, so "reset all" is just
    /// clearing the map.
    #[serde(default)]
    pub keybindings: std::collections::BTreeMap<String, String>,
    /// SFTP path bookmarks + recent folders, keyed by session id (#500).
    /// Sessions with nothing saved are pruned.
    #[serde(default)]
    pub sftp_places: std::collections::BTreeMap<String, super::SftpPlaces>,
    /// Open SFTP text files in a panel docked inside the main window instead of
    /// the detached editor window. Defaults to false (#494).
    #[serde(default)]
    pub editor_embedded: bool,
    /// Program used by "Edit with external editor" (#553). Empty = the OS
    /// default app for the file type, as before.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub external_editor: String,
    /// Arguments for `external_editor`; `{file}` marks where the file goes,
    /// otherwise it is appended last.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub external_editor_args: String,
    /// Hide auxiliary panels and edge strips so the terminal fills the window.
    #[serde(default)]
    pub zen_mode: bool,
    /// Saved quick commands (#55).
    #[serde(default)]
    pub quick_commands: Vec<QuickCommand>,
    /// Explicit quick-command group names — mirrors `groups` for sessions so that
    /// empty quick-command groups survive and can be renamed/deleted (#55).
    #[serde(default)]
    pub quick_groups: Vec<String>,
    /// Opt-in docked quick-command sidebar (#215). The command-bar popup remains
    /// available until the user actually drags it into the main dock layer.
    #[serde(default)]
    pub quick_commands_as_sidebar: bool,
    #[serde(default)]
    pub quick_panel_open: bool,
    #[serde(default)]
    pub quick_panel_collapsed: bool,
    #[serde(default = "default_quick_panel_width")]
    pub quick_panel_width: f32,
    #[serde(default = "default_quick_panel_height")]
    pub quick_panel_height: f32,
    #[serde(default)]
    pub quick_panel_dock: String,
    /// Recent commands sent from the command box, oldest first, capped (#55).
    #[serde(default)]
    pub command_history: Vec<String>,
    /// Collapse the left resource sidebar on startup (#78).
    #[serde(default)]
    pub collapse_sidebar_default: bool,
    /// Last resource-sidebar collapsed state. None means fall back to
    /// `collapse_sidebar_default` for older configs.
    #[serde(default)]
    pub sidebar_collapsed: Option<bool>,
    /// User-adjustable width of the left resource sidebar, in logical pixels.
    /// Persisted across restarts so the drag-resized width sticks.
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: f32,
    /// Resource-panel docking: size when docked top/bottom, and which edge it is
    /// docked to (left|right|top|bottom). Persisted so the layout sticks (#dock).
    #[serde(default = "default_sidebar_height")]
    pub sidebar_height: f32,
    #[serde(default)]
    pub sidebar_dock: String,
    /// SFTP-panel docking: extents (px) and docked edge, persisted (#dock).
    #[serde(default = "default_sftp_width")]
    pub sftp_panel_width: f32,
    #[serde(default = "default_sftp_height")]
    pub sftp_panel_height: f32,
    #[serde(default = "default_sftp_tree_width")]
    pub sftp_tree_width: f32,
    #[serde(default)]
    pub sftp_dock: String,
    /// Columns shown in the SFTP file list. Unknown values are ignored by the
    /// accessor so newer builds can safely read older or hand-edited configs.
    #[serde(default = "default_sftp_visible_columns")]
    pub sftp_visible_columns: Vec<String>,
    /// Split (local/remote) SFTP view: open in the split view next time (#532).
    #[serde(default)]
    pub sftp_split_enabled: bool,
    /// Last local folder the split view showed ("" = home). The pane re-checks
    /// it when it opens and falls back to home when it is gone.
    #[serde(default)]
    pub sftp_local_dir: String,
    /// Local pane's share of the SFTP panel (0.0 = even split, else 0.2–0.8).
    #[serde(default)]
    pub sftp_local_split: f32,
    /// Local folder bookmarks + recent folders for the split view (#532).
    /// Machine-wide: the same folders exist for every session.
    #[serde(default, skip_serializing_if = "super::LocalPlaces::is_empty")]
    pub local_places: super::LocalPlaces,
    /// Recently opened connections, most recent first. Machine-local: never
    /// exported or synced (see `recent_connections.rs`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_connections: Vec<super::RecentConnection>,
    /// Local pane display options (#532 follow-up): show hidden / system
    /// entries, and which column the list is sorted by.
    #[serde(default)]
    pub sftp_local_show_hidden: bool,
    #[serde(default)]
    pub sftp_local_sort_key: String,
    #[serde(default)]
    pub sftp_local_sort_dir: i32,
    /// Last window size in logical px (0 = unset → use the built-in default).
    /// Lets users keep their preferred window size across restarts.
    #[serde(default)]
    pub window_width: f32,
    #[serde(default)]
    pub window_height: f32,
    /// Last window position in logical px (0 = unset → use the default).
    /// Lets users keep their preferred window position across restarts.
    #[serde(default)]
    pub window_x: f32,
    #[serde(default)]
    pub window_y: f32,
    /// The monitor's pixel scale factor at the moment the position/size above
    /// were saved (0 = unset → fall back to the current window scale). On a
    /// mixed-DPI desktop the saved logical coordinates only restore to the
    /// physical spot they had on the monitor they came from when converted
    /// with that monitor's own scale, not today's.
    #[serde(default)]
    pub window_scale: f32,
    /// Collapse the bottom SFTP panel on startup (#78).
    #[serde(default)]
    pub collapse_sftp_default: bool,
    /// Collapse the Home sidebar after opening a connection (opt-in).
    #[serde(default)]
    pub auto_collapse_home: bool,
    /// When session-sync is on, also mirror SFTP uploads to the other online
    /// sessions (same path, falling back to each panel's current dir).
    #[serde(default)]
    pub sync_upload: bool,
    /// WebDAV sync settings (#185). Password is encrypted at rest like session
    /// passwords; remote_path is the JSON export object path under the endpoint.
    #[serde(default)]
    pub webdav_enabled: bool,
    #[serde(default)]
    pub webdav_url: String,
    #[serde(default)]
    pub webdav_username: String,
    #[serde(default)]
    pub webdav_password: Secret,
    #[serde(default)]
    pub webdav_remote_path: String,
    #[serde(default)]
    pub webdav_accept_invalid_certs: bool,
    /// Render the welcome page (session list) as a docked left sidebar instead of
    /// a "New tab" tab (v0.5). Persisted so the layout choice sticks.
    #[serde(default)]
    pub welcome_as_sidebar: bool,
    /// Width (logical px) of the welcome/session sidebar when docked (v0.5).
    #[serde(default)]
    pub welcome_sidebar_width: f32,
    /// Welcome/session sidebar dock edge (left|right|top|bottom).
    #[serde(default)]
    pub welcome_sidebar_dock: String,
    /// Welcome sidebar collapsed to the edge icon strip (IDEA-style) (v0.5).
    /// None means the user has not explicitly collapsed/expanded it yet.
    #[serde(default)]
    pub welcome_collapsed: Option<bool>,
    /// Background opacity shared by every page/window over a wallpaper
    /// (0.00–1.00, slider shows it as transparency); 0 = wallpaper fully
    /// visible, 1 = fully covered. Persisted via the Interface › Wallpaper
    /// transparency slider.
    #[serde(default)]
    pub wallpaper_overlay: f32,
    /// Legacy (rev 4) transparency-mode backdrop-layer opacity. Moved into
    /// `wallpaper_overlay` on load; kept so old configs migrate once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallpaper_gap_dim: Option<f32>,
    /// Keep dialogs, menus, dropdowns and editors on an opaque surface over a
    /// wallpaper (readability escape hatch). False = they follow the unified
    /// wallpaper transparency.
    #[serde(default)]
    pub opaque_popups: bool,
    /// Panel layout style (Settings › Wallpaper & theme): false = rounded
    /// floating cards separated by gaps, true = square panels flush together
    /// and divided by 1px lines. Default false keeps the card layout.
    #[serde(default)]
    pub flat_panels: bool,
    /// Colour theme preset id (Settings › Wallpaper & theme). Empty = default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub color_theme: String,
    /// `#RRGGBB` for the "custom" colour theme.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub color_theme_custom: String,
    /// Turn off immersive colours: a wallpaper stays, but no longer recolours
    /// the interface or switches light/dark. Default false keeps them on.
    #[serde(default)]
    pub immersive_colors_disabled: bool,
    /// Wallpaper display mode (Settings › Wallpaper & theme):
    /// "" / "transparency" = the sharp wallpaper shows through translucent
    /// panels (default); "frosted-glass" = blurred wallpaper + light/dark wash.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub wallpaper_display_mode: String,
    /// Terminal colour scheme used in dark mode (Settings › Terminal colours).
    /// Empty = the default MeatShell terminal colours.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub terminal_scheme_dark: String,
    /// Terminal colour scheme used in light mode. Empty = default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub terminal_scheme_light: String,
    /// Settings-panel font scale, percent (80–160). 0 = 100% default (v0.5).
    #[serde(default)]
    pub panel_font: u32,
    /// Turn off SSH keepalives (Settings › Connection, #515). Default false =
    /// keepalive on, as since #160.
    #[serde(default)]
    pub ssh_keepalive_disabled: bool,
    /// Seconds of server silence before a keepalive is sent. 0 = default (30).
    #[serde(default)]
    pub ssh_keepalive_interval: u32,
    /// Unanswered keepalives before the connection is treated as dead.
    /// 0 = default (3).
    #[serde(default)]
    pub ssh_keepalive_max: u32,
    /// Enable the local stdio MCP server (`meatshell mcp serve`).
    #[serde(default = "default_mcp_preview_enabled")]
    pub mcp_enabled: bool,
    /// Allow MCP tools to use credentials already stored by MeatShell. Secrets
    /// remain internal and are never included in protocol responses.
    #[serde(default = "default_mcp_preview_enabled")]
    pub mcp_use_saved_credentials: bool,
    /// Allow MCP clients to execute arbitrary commands on saved SSH sessions.
    #[serde(default = "default_mcp_preview_enabled")]
    pub mcp_allow_commands: bool,
    /// Allow MCP clients to upload local files and download remote files.
    #[serde(default = "default_mcp_preview_enabled")]
    pub mcp_allow_file_transfers: bool,
    /// Allow MCP run_command to elevate with sudo or run as another user
    /// (#614). Off unless the user opts in: elevation turns an agent's
    /// mistake into a system-wide one.
    #[serde(default)]
    pub mcp_allow_sudo: bool,
    /// Stored inverted so a missing key — every config written before #614 —
    /// keeps the MCP audit log on.
    #[serde(default)]
    pub mcp_audit_disabled: bool,
    /// One-time default-layout migration marker (#new-user-defaults). 0 = config
    /// predates the migration. `migrate_defaults` bumps it to `DEFAULTS_REV` after
    /// pushing the new look (default wallpaper / welcome-as-sidebar / right-docked
    /// resource panel / wallpaper overlay) to users still sitting on old defaults.
    #[serde(default)]
    pub defaults_rev: u32,
    /// AI assistant chat settings. `ai_api_key` is encrypted at rest like the
    /// WebDAV password. `ai_base_url` is an OpenAI-compatible base URL without
    /// a trailing slash (e.g. `https://api.openai.com/v1`).
    #[serde(default)]
    pub ai_base_url: String,
    #[serde(default)]
    pub ai_model: String,
    #[serde(default)]
    pub ai_api_key: Secret,
    /// AI-panel docking: extents (px) and docked edge (left|right|top|bottom),
    /// persisted so the layout sticks.
    #[serde(default)]
    pub ai_panel_open: bool,
    #[serde(default)]
    pub ai_panel_collapsed: bool,
    #[serde(default = "default_ai_panel_width")]
    pub ai_panel_width: f32,
    #[serde(default = "default_ai_panel_height")]
    pub ai_panel_height: f32,
    #[serde(default)]
    pub ai_panel_dock: String,
    /// AI agent mode: the chat panel may call the same permission-gated
    /// SSH/SFTP tools the MCP server exposes (run_command, SFTP browse /
    /// read / upload / download). Master switch only — every call still goes
    /// through the automation permission gates. Default off.
    #[serde(default)]
    pub ai_agent_enabled: bool,
    /// Ask in the chat panel before every state-changing tool call
    /// (run_command / upload_file / download_file) and before reading
    /// sensitive remote files. Default on.
    #[serde(default = "default_ai_require_tool_approval")]
    pub ai_require_tool_approval: bool,
    /// How the agent decides between running and asking:
    /// `confirm_each` (ask for every gated call) / `smart` (auto-run at or
    /// below `ai_auto_execute_max_risk`) / `auto` (run everything; Critical
    /// still asks). `None` on configs written before this field: derive from
    /// the legacy `ai_require_tool_approval` boolean (true → confirm_each,
    /// false → auto) instead of defaulting blindly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_command_execution_mode: Option<String>,
    /// Smart-mode ceiling: calls graded at or below this level auto-run.
    #[serde(default = "default_ai_auto_execute_max_risk")]
    pub ai_auto_execute_max_risk: String,
    /// Tool-call rounds per message before the forced wrap-up summary.
    #[serde(default = "default_ai_max_agent_steps")]
    pub ai_max_agent_steps: u16,
    /// Terminal lines handed to the assistant as context per message.
    #[serde(default = "default_ai_context_line_limit")]
    pub ai_context_line_limit: u32,
    /// User permission rules over tool calls (opencode-style): wildcard
    /// patterns on tool name and resource mapped to allow / ask / deny.
    /// Evaluated before risk grading; deny is monotone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ai_permission_rules: Vec<PermissionRuleSer>,
    /// Intent-aware relaxation: when the user's message clearly asks for the
    /// operation, smart mode relaxes the verdict one level. Default off.
    #[serde(default)]
    pub ai_intent_aware_execute: bool,
    /// Per-edge stacks of simultaneously-expanded docked panels (#dock-stack),
    /// e.g. session list + Quick shared on the left edge, split vertically.
    /// Empty (or <2 slots on a valid edge) → the legacy single-panel-per-edge
    /// layout.
    #[serde(default)]
    pub dock_stacks: Vec<DockEdgeSer>,
}

/// One user-authored AI permission rule: wildcard patterns over the tool
/// name and the call's resource (command text or remote path) mapped to an
/// effect — `allow` (run without asking, Critical still asks), `ask` (always
/// ask) or `deny` (refuse outright, cannot be undone). Matching semantics
/// live in `app::ai_risk`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionRuleSer {
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub resource: String,
    #[serde(default)]
    pub action: String,
}

/// Portable quick-commands export (#55 companion): names, commands and group
/// names only — no secrets, so the JSON stays plaintext.
/// `groups` preserves *empty* groups too (a command's own `group` field only
/// covers non-empty ones).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct QuickCommandsExportFile {
    /// Format marker / version so the schema can evolve later.
    pub(crate) meatshell_quick_commands: u32,
    #[serde(default)]
    pub(crate) commands: Vec<QuickCommand>,
    #[serde(default)]
    pub(crate) groups: Vec<String>,
}

/// Security note: a built-in key in open-source code is **obfuscation, not real
/// security** — anyone with the source can derive it. It only stops a casual
/// over-the-shoulder read of the file, same level as FinalShell's export.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ExportFile {
    /// Format marker / version so the schema can evolve later.
    pub(crate) meatshell_export: u32,
    pub(crate) sessions: Vec<Session>,
}
