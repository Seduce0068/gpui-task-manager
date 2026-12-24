//! Linux XDG `.desktop` / freedesktop icon resolver with a bounded LRU cache.
//!
//! Resolves a running process's executable name and command line against
//! standard `.desktop` entries (`Exec=`, `StartupWMClass=`, `Icon=`,
//! `Categories=`) and maps each process to either a local icon asset path or a
//! deterministic [`AppIconCategory`] glyph fallback. No external crates or
//! `unsafe` code are required.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// Maximum number of entries kept in [`AppIconCache`].
pub const MAX_ICON_CACHE_ENTRIES: usize = 256;
/// Maximum number of `.desktop` files indexed per startup scan.
const MAX_DESKTOP_FILES: usize = 1024;
/// Maximum total directory entries visited per startup scan.
const MAX_DIR_ENTRIES: usize = 4096;
/// Maximum size of a single `.desktop` file read into memory (64 KiB).
const MAX_DESKTOP_BYTES: u64 = 64 * 1024;

/// High-level application category used for badge tinting and glyph fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AppIconCategory {
    /// Web browsers (Firefox, Chrome, Chromium, etc.).
    Browser,
    /// Terminal emulators and shells.
    Terminal,
    /// Code editors and IDEs.
    Editor,
    /// Messaging and collaboration apps.
    Chat,
    /// Audio, video, and graphics tools.
    Media,
    /// Desktop environment and core OS components.
    System,
    /// Background daemons and network/database services.
    Service,
    /// Uncategorized applications.
    Generic,
}

impl AppIconCategory {
    /// Short single-character or compact glyph displayed inside the icon badge.
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Browser => "◎",
            Self::Terminal => ">_",
            Self::Editor => "{}",
            Self::Chat => "◆",
            Self::Media => "♪",
            Self::System => "⚙",
            Self::Service => "≡",
            Self::Generic => "•",
        }
    }

    /// Accessible Japanese label describing this process category.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Browser => "ブラウザー",
            Self::Terminal => "ターミナル",
            Self::Editor => "エディター",
            Self::Chat => "チャット",
            Self::Media => "メディア",
            Self::System => "システム",
            Self::Service => "サービス",
            Self::Generic => "アプリ",
        }
    }
}

/// Resolution outcome for a process icon lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAppIcon {
    /// Resolved application category (always present for fallback rendering).
    pub category: AppIconCategory,
    /// Freedesktop `Icon=` name from a matched `.desktop` file, if any.
    pub icon_name: Option<String>,
    /// Verified local `.svg` or `.png` file path on disk, if resolved.
    pub icon_path: Option<PathBuf>,
    /// Whether this process represents a user-facing foreground application
    /// rather than a browser/Electron child worker, shell, CLI tool, or daemon.
    pub is_app: bool,
}

impl ResolvedAppIcon {
    /// Returns `true` when the process should appear under the Applications
    /// ("アプリケーション") group rather than Background Processes.
    pub fn is_foreground_app(&self) -> bool {
        self.is_app
    }
}

/// Parsed fields extracted from a single `[Desktop Entry]` section.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DesktopEntry {
    exec_bin: Option<String>,
    wm_class: Option<String>,
    icon: Option<String>,
    categories: Vec<String>,
    no_display: bool,
    terminal: bool,
}

/// Indexed map of XDG `.desktop` entries keyed by lowercase executable basename
/// and `StartupWMClass`.
#[derive(Clone, Debug, Default)]
pub struct DesktopIconIndex {
    by_key: HashMap<String, DesktopEntry>,
    icon_roots: Vec<PathBuf>,
}

impl DesktopIconIndex {
    /// Builds an index from standard XDG directories on the current host.
    pub fn from_system_env() -> Self {
        let app_dirs = xdg_application_dirs();
        let icon_roots = xdg_icon_dirs();
        Self::from_dirs(&app_dirs, icon_roots)
    }

    /// Builds an index from explicit application and icon directories.
    pub fn from_dirs(app_dirs: &[PathBuf], icon_roots: Vec<PathBuf>) -> Self {
        let mut ranked: HashMap<String, (usize, DesktopEntry)> = HashMap::new();
        let mut scanned = 0usize;
        let mut visited = 0usize;

        for (dir_rank, dir) in app_dirs.iter().enumerate() {
            if scanned >= MAX_DESKTOP_FILES || visited >= MAX_DIR_ENTRIES {
                break;
            }
            let Ok(read_dir) = fs::read_dir(dir) else {
                continue;
            };
            let mut paths = Vec::new();
            for entry in read_dir.flatten() {
                if visited >= MAX_DIR_ENTRIES {
                    break;
                }
                visited += 1;
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) == Some("desktop") {
                    paths.push(path);
                }
            }
            paths.sort();
            for path in paths {
                if scanned >= MAX_DESKTOP_FILES {
                    break;
                }
                let Ok(meta) = fs::metadata(&path) else {
                    continue;
                };
                if !meta.is_file() || meta.len() > MAX_DESKTOP_BYTES {
                    continue;
                }
                let Some(content) = read_desktop_bounded(&path) else {
                    continue;
                };
                scanned += 1;
                let Some(parsed) = parse_desktop_entry(&content) else {
                    continue;
                };
                if let Some(ref bin) = parsed.exec_bin {
                    insert_desktop_entry(&mut ranked, dir_rank, bin.clone(), &parsed);
                }
                if let Some(ref wm) = parsed.wm_class {
                    insert_desktop_entry(&mut ranked, dir_rank, wm.clone(), &parsed);
                }
            }
        }

        let by_key = ranked
            .into_iter()
            .map(|(k, (_, entry))| (k, entry))
            .collect();
        Self { by_key, icon_roots }
    }

    /// Resolves a process name and command line against indexed `.desktop`
    /// entries and category heuristics.
    pub fn resolve(&self, name: &str, command: &str) -> ResolvedAppIcon {
        let name_key = normalize_exec_basename(name);
        let cmd_key = extract_exec_basename(command);

        let matched = self
            .lookup_pwa_entry(name_key.as_deref(), cmd_key.as_deref(), command)
            .or_else(|| name_key.as_deref().and_then(|k| self.by_key.get(k)))
            .or_else(|| cmd_key.as_deref().and_then(|k| self.by_key.get(k)))
            .or_else(|| self.lookup_alias_entry(name_key.as_deref(), cmd_key.as_deref()));

        let mut icon_name = matched.and_then(|entry| entry.icon.clone());
        let mut icon_path = icon_name
            .as_deref()
            .and_then(|icon| resolve_icon_path(icon, &self.icon_roots));
        if icon_path.is_none() {
            if let Some((fallback_name, fallback_path)) =
                self.resolve_alias_icon_path(name_key.as_deref(), cmd_key.as_deref())
            {
                icon_name = Some(fallback_name.to_string());
                icon_path = Some(fallback_path);
            }
        }

        let desktop_cats = matched
            .map(|entry| entry.categories.as_slice())
            .unwrap_or(&[]);
        let category = classify_category(name, command, desktop_cats);
        let desktop_visible = matched
            .map(|entry| !entry.no_display && !entry.terminal)
            .unwrap_or(true);
        let is_app = !is_background_child_or_daemon(name, command)
            && desktop_visible
            && (icon_path.is_some()
                || matches!(
                    category,
                    AppIconCategory::Browser
                        | AppIconCategory::Terminal
                        | AppIconCategory::Editor
                        | AppIconCategory::Chat
                        | AppIconCategory::Media
                ));

        ResolvedAppIcon {
            category,
            icon_name,
            icon_path,
            is_app,
        }
    }

    fn lookup_pwa_entry(
        &self,
        name_key: Option<&str>,
        cmd_key: Option<&str>,
        command: &str,
    ) -> Option<&DesktopEntry> {
        let app_id = extract_chromium_app_id(command)?;
        let is_edge = matches!(name_key, Some("msedge" | "msedge-bin" | "microsoft-edge"))
            || matches!(cmd_key, Some("msedge" | "msedge-bin" | "microsoft-edge"));
        let primary_prefix = if is_edge { "msedge" } else { "chrome" };
        let secondary_prefix = if is_edge { "chrome" } else { "msedge" };
        for candidate in [
            format!("{primary_prefix}-_{app_id}-default"),
            format!("{primary_prefix}-{app_id}-default"),
            format!("crx__{app_id}"),
            format!("crx_{app_id}"),
            format!("{secondary_prefix}-_{app_id}-default"),
            format!("{secondary_prefix}-{app_id}-default"),
        ] {
            if let Some(entry) = self.by_key.get(&candidate) {
                if !entry.no_display && !entry.terminal {
                    return Some(entry);
                }
            }
        }
        None
    }

    fn lookup_alias_entry(
        &self,
        name_key: Option<&str>,
        cmd_key: Option<&str>,
    ) -> Option<&DesktopEntry> {
        for key in [name_key, cmd_key].into_iter().flatten() {
            for alias in browser_icon_aliases(key) {
                if let Some(entry) = self.by_key.get(*alias) {
                    if !entry.no_display && !entry.terminal {
                        return Some(entry);
                    }
                }
            }
        }
        None
    }

    fn resolve_alias_icon_path(
        &self,
        name_key: Option<&str>,
        cmd_key: Option<&str>,
    ) -> Option<(&'static str, PathBuf)> {
        for key in [name_key, cmd_key].into_iter().flatten() {
            for alias in browser_icon_aliases(key) {
                if let Some(path) = resolve_icon_path(alias, &self.icon_roots) {
                    return Some((alias, path));
                }
            }
        }
        None
    }
}

fn insert_desktop_entry(
    by_key: &mut HashMap<String, (usize, DesktopEntry)>,
    dir_rank: usize,
    key: String,
    parsed: &DesktopEntry,
) {
    let parsed_visible = !parsed.no_display && !parsed.terminal;
    match by_key.get_mut(&key) {
        None => {
            by_key.insert(key, (dir_rank, parsed.clone()));
        }
        Some((existing_rank, existing))
            if *existing_rank == dir_rank
                && (existing.no_display || existing.terminal)
                && parsed_visible =>
        {
            *existing = parsed.clone();
        }
        Some(_) => {}
    }
}

/// Bounded LRU cache of resolved process icons.
#[derive(Clone, Debug)]
pub struct AppIconCache {
    index: DesktopIconIndex,
    entries: HashMap<String, (u64, ResolvedAppIcon)>,
    clock: u64,
    capacity: usize,
}

impl AppIconCache {
    /// Creates a cache backed by the host's XDG `.desktop` index.
    pub fn from_system_env() -> Self {
        Self::new(DesktopIconIndex::from_system_env(), MAX_ICON_CACHE_ENTRIES)
    }

    /// Creates a cache with an explicit index and positive capacity.
    pub fn new(index: DesktopIconIndex, capacity: usize) -> Self {
        Self {
            index,
            entries: HashMap::new(),
            clock: 0,
            capacity: capacity.max(1),
        }
    }

    /// Looks up (or resolves and caches) the icon for `(name, command)`.
    pub fn lookup(&mut self, name: &str, command: &str) -> ResolvedAppIcon {
        let key = format!("{name}\0{command}");
        self.clock = self.clock.saturating_add(1);
        let stamp = self.clock;
        if let Some((last_used, icon)) = self.entries.get_mut(&key) {
            *last_used = stamp;
            return icon.clone();
        }
        if self.entries.len() >= self.capacity {
            self.evict_lru();
        }
        let resolved = self.index.resolve(name, command);
        self.entries.insert(key, (stamp, resolved.clone()));
        resolved
    }

    fn evict_lru(&mut self) {
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, (stamp, _))| *stamp)
            .map(|(k, _)| k.clone());
        if let Some(key) = oldest {
            self.entries.remove(&key);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Parses the `[Desktop Entry]` group of a `.desktop` file.
fn parse_desktop_entry(content: &str) -> Option<DesktopEntry> {
    let mut in_entry = false;
    let mut exec_bin = None;
    let mut wm_class = None;
    let mut icon = None;
    let mut categories = Vec::new();
    let mut no_display = false;
    let mut terminal = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Exec" => {
                if extract_chromium_app_id(value).is_none() {
                    exec_bin = extract_exec_basename(value);
                }
            }
            "StartupWMClass" => {
                if !value.is_empty() {
                    wm_class = Some(value.to_ascii_lowercase());
                }
            }
            "Icon" => {
                if is_safe_icon_name(value) {
                    icon = Some(value.to_string());
                }
            }
            "Categories" => {
                categories = value
                    .split(';')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase)
                    .collect();
            }
            "NoDisplay" => {
                no_display = value.eq_ignore_ascii_case("true");
            }
            "Terminal" => {
                terminal = value.eq_ignore_ascii_case("true");
            }
            _ => {}
        }
    }

    if no_display && wm_class.is_none() {
        return None;
    }
    if exec_bin.is_none() && wm_class.is_none() {
        return None;
    }
    Some(DesktopEntry {
        exec_bin,
        wm_class,
        icon,
        categories,
        no_display,
        terminal,
    })
}

/// Splits an `Exec=` or command line string into tokens while respecting
/// single/double quotes and backslash escapes (for paths containing spaces).
fn split_exec_tokens(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in command.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }
    if escaped {
        current.push('\\');
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Extracts and lowercases the executable basename from an `Exec=` or command
/// line string, skipping `env` wrappers and stripping quotes / field codes.
pub fn extract_exec_basename(command: &str) -> Option<String> {
    for token in split_exec_tokens(command) {
        let cleaned = token.trim();
        if cleaned.is_empty() || cleaned.starts_with('%') || cleaned == "env" {
            continue;
        }
        if cleaned.contains('=') && !cleaned.starts_with('/') {
            continue;
        }
        return normalize_exec_basename(cleaned);
    }
    None
}

fn normalize_exec_basename(token: &str) -> Option<String> {
    let trimmed = token.trim().trim_matches(|c| c == '"' || c == '\'');
    if trimmed.is_empty() {
        return None;
    }
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if base.is_empty() {
        return None;
    }
    Some(base.to_ascii_lowercase())
}

fn extract_chromium_app_id(command: &str) -> Option<String> {
    for token in command.split_whitespace() {
        let trimmed = token.trim_matches(|c| c == '"' || c == '\'');
        if let Some(raw_id) = trimmed.strip_prefix("--app-id=") {
            let id = raw_id.trim_matches(|c| c == '"' || c == '\'');
            if !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Some(id.to_ascii_lowercase());
            }
        }
    }
    None
}

fn browser_icon_aliases(key: &str) -> &'static [&'static str] {
    match key {
        "msedge" | "msedge-bin" => &[
            "microsoft-edge",
            "microsoft-edge-stable",
            "microsoft-edge-beta",
            "microsoft-edge-dev",
        ],
        "chrome" | "chromium" => &[
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "google-chrome-beta",
            "google-chrome-unstable",
        ],
        "brave" => &["brave-browser", "brave-browser-stable"],
        "vivaldi" | "vivaldi-bin" => &["vivaldi-stable", "vivaldi"],
        "firefox-bin" | "firefox-esr" => &["firefox", "firefox-esr"],
        _ => &[],
    }
}

fn is_safe_icon_name(value: &str) -> bool {
    if value.is_empty() || value.chars().any(char::is_control) {
        return false;
    }
    !Path::new(value)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
}

fn resolve_icon_path(icon: &str, roots: &[PathBuf]) -> Option<PathBuf> {
    if !is_safe_icon_name(icon) {
        return None;
    }
    let candidate = Path::new(icon);
    if candidate.is_absolute() {
        return validate_icon_file(candidate);
    }
    const EXTENSIONS: [&str; 2] = ["svg", "png"];
    const THEMES: [&str; 4] = ["hicolor", "breeze", "Adwaita", "Papirus"];
    const SIZES: [&str; 11] = [
        "scalable/apps",
        "48x48/apps",
        "32x32/apps",
        "24x24/apps",
        "64x64/apps",
        "128x128/apps",
        "256x256/apps",
        "apps/scalable",
        "apps/48",
        "apps/32",
        "apps/64",
    ];

    for root in roots {
        // Direct pixmaps / flat root lookup
        for ext in EXTENSIONS {
            let direct = root.join(format!("{icon}.{ext}"));
            if let Some(found) = validate_icon_file(&direct) {
                return Some(found);
            }
        }
        // Standard freedesktop theme hierarchy
        for theme in THEMES {
            for size in SIZES {
                for ext in EXTENSIONS {
                    let path = root.join(theme).join(size).join(format!("{icon}.{ext}"));
                    if let Some(found) = validate_icon_file(&path) {
                        return Some(found);
                    }
                }
            }
        }
    }
    None
}

fn validate_icon_file(path: &Path) -> Option<PathBuf> {
    let ext = path.extension()?.to_str()?;
    if !matches!(ext, "svg" | "png") {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    if meta.is_file() {
        Some(path.to_path_buf())
    } else {
        None
    }
}

/// Classifies a process into a deterministic [`AppIconCategory`] using
/// desktop entry categories first, then name/command heuristics.
pub fn classify_category(
    name: &str,
    command: &str,
    desktop_categories: &[String],
) -> AppIconCategory {
    let mut saw_system = false;
    for cat in desktop_categories {
        match cat.as_str() {
            "webbrowser" => return AppIconCategory::Browser,
            "terminalemulator" => return AppIconCategory::Terminal,
            "ide" | "texteditor" | "development" => return AppIconCategory::Editor,
            "instantmessaging" | "chat" | "email" => return AppIconCategory::Chat,
            "audio" | "video" | "audiovideo" | "graphics" => return AppIconCategory::Media,
            "system" | "settings" => saw_system = true,
            _ => {}
        }
    }
    if saw_system {
        return AppIconCategory::System;
    }

    let name_l = normalize_exec_basename(name).unwrap_or_else(|| name.to_ascii_lowercase());
    let exec_l = extract_exec_basename(command).unwrap_or_default();
    let matches_any = |needles: &[&str]| {
        needles.iter().any(|needle| {
            matches_exec_token(&name_l, needle) || matches_exec_token(&exec_l, needle)
        })
    };

    if matches_any(&[
        "firefox", "chrome", "chromium", "brave", "vivaldi", "edge", "msedge",
    ]) {
        AppIconCategory::Browser
    } else if matches_any(&[
        "konsole",
        "alacritty",
        "kitty",
        "wezterm",
        "gnome-terminal",
        "xterm",
        "bash",
        "zsh",
        "fish",
        "tmux",
    ]) {
        AppIconCategory::Terminal
    } else if matches_any(&[
        "code",
        "vscode",
        "nvim",
        "neovim",
        "vim",
        "emacs",
        "zed",
        "rust-analyzer",
        "cargo",
        "rustc",
    ]) {
        AppIconCategory::Editor
    } else if matches_any(&[
        "slack",
        "discord",
        "signal",
        "telegram",
        "thunderbird",
        "teams",
    ]) {
        AppIconCategory::Chat
    } else if matches_any(&["vlc", "mpv", "spotify", "obs", "gimp"]) {
        AppIconCategory::Media
    } else if matches_any(&[
        "systemd",
        "kwin",
        "plasmashell",
        "gnome-shell",
        "xorg",
        "wayland",
        "dbus",
    ]) {
        AppIconCategory::System
    } else if name_l.ends_with('d')
        || matches_any(&[
            "postgres",
            "redis",
            "nginx",
            "docker",
            "containerd",
            "sshd",
            "pipewire",
            "pulseaudio",
            "wireplumber",
        ])
    {
        AppIconCategory::Service
    } else {
        AppIconCategory::Generic
    }
}

/// Returns a normalised application identity used to detect child or duplicate
/// helper processes that belong to an already-listed foreground application.
pub fn app_identity(name: &str, command: &str) -> String {
    if let Some(exec) = extract_exec_basename(command) {
        if exec == "flatpak" {
            if let Some(app_id) = extract_flatpak_app_id(command) {
                return format!("flatpak:{app_id}");
            }
        } else if !exec.is_empty() && !is_wrapper_executable(&exec) {
            return exec;
        }
    }
    normalize_exec_basename(name).unwrap_or_else(|| name.trim().to_ascii_lowercase())
}

fn is_wrapper_executable(exec: &str) -> bool {
    matches!(
        exec,
        "python"
            | "python3"
            | "sh"
            | "bash"
            | "zsh"
            | "dash"
            | "env"
            | "flatpak"
            | "flatpak-spawn"
            | "bwrap"
            | "node"
            | "npx"
            | "npm"
            | "electron"
            | "xdg-open"
            | "setsid"
            | "nohup"
            | "nice"
            | "ionice"
            | "timeout"
            | "stdbuf"
    )
}

fn extract_flatpak_app_id(command: &str) -> Option<String> {
    let mut iter = command.split_whitespace();
    if !iter.any(|tok| tok == "run") {
        return None;
    }
    let app_id = iter.find(|tok| !tok.starts_with('-'))?;
    let clean = app_id.trim().to_ascii_lowercase();
    (!clean.is_empty() && clean.contains('.')).then_some(clean)
}

/// Returns `true` when `(name, command)` identifies a browser/Electron child
/// process, worker, helper, interactive shell, build tool, kernel thread, or
/// system daemon that belongs under Background Processes rather than
/// Applications.
pub fn is_background_child_or_daemon(name: &str, command: &str) -> bool {
    let raw_name = name.trim();
    if raw_name.starts_with('[') && raw_name.ends_with(']') {
        return true;
    }
    let name_full = raw_name.to_ascii_lowercase();
    let name_l = normalize_exec_basename(name).unwrap_or_else(|| name_full.clone());
    let exec_l = extract_exec_basename(command).unwrap_or_default();
    let cmd_l = command.to_ascii_lowercase();

    if cmd_l.contains("<defunct>") {
        return true;
    }
    if name_full.contains("crashpad") || exec_l.contains("crashpad") {
        return true;
    }
    if exec_l.ends_with("-daemon") || name_l.ends_with("-daemon") {
        return true;
    }
    if name_full == "mainthread" && cmd_l.contains("/node/") {
        return true;
    }

    // Known browser / Electron / runtime helper & child process names
    // (including 15-byte Linux /proc/<pid>/comm truncations such as
    // "Isolated Web Co" and "Privileged Cont").
    const CHILD_NAME_PREFIXES: &[&str] = &[
        "isolated web co",
        "isolated serv",
        "web content",
        "webextensions",
        "privileged cont",
        "rdd process",
        "socket process",
        "utility process",
        "gpu process",
        "file:// content",
        "forkserver",
        "audioipc",
        "chrome_iothread",
        "chrome_crashpad",
        "chrome-remote-d",
        "kiri-daemon",
        "crashpad",
        "nacl_helper",
        "plugin-container",
        "glxtest",
        "vaapitest",
        "xdg-desktop-portal",
        "xdg-document-portal",
        "xdg-permission-store",
        "xdg-desktop-por",
        "xdg-document-po",
        "xdg-permission-",
        "xdg-dbus-proxy",
        "at-spi-bus-laun",
        "at-spi2-registr",
        "kwin_wayland_wr",
        "kactivitymanage",
        "org_kde_powerde",
        "gmenudbusmenupr",
        "kunifiedpush-di",
        "discovernotifie",
        "flatpak-session",
        "flatpak-portal",
        "nvidia-persiste",
        "switcheroo-cont",
        "networkd-dispat",
        "unattended-upgr",
        "systemd-journal",
        "systemd-resolve",
        "systemd-udevd",
        "systemd-oomd",
        "systemd-logind",
        "systemd-machine",
        "node-mainthread",
        "node_repl",
        "kworker/",
        "ksoftirqd/",
        "migration/",
        "rcu_",
        "irq/",
    ];
    if CHILD_NAME_PREFIXES
        .iter()
        .any(|prefix| name_full.starts_with(prefix))
    {
        return true;
    }

    // Command-line flags indicating a child/worker/headless/daemon process
    // even when argv[0] points to a GUI app executable (e.g. firefox -contentproc,
    // chrome --type=renderer, electron --type=utility).
    const CHILD_CMD_FLAGS: &[&str] = &[
        "-contentproc",
        "-childid",
        "--type=",
        "--type=renderer",
        "--type=gpu-process",
        "--type=utility",
        "--type=zygote",
        "--type=ppapi",
        "--type=broker",
        "--type=crashpad-handler",
        "--utility-sub-type=",
        "--crashpad-handler",
        "--headless",
        "--daemon",
        "--gapplication-service",
        "--start-as-service",
        "--node-ipc",
        "--clientprocessid=",
        "--ms-enable-electron-run-as-node",
        "--child-process",
        "--host-config=",
        "--stdio",
    ];
    if CHILD_CMD_FLAGS.iter().any(|flag| {
        cmd_l.split_whitespace().any(|tok| {
            if flag.ends_with('=') {
                tok.starts_with(flag)
            } else {
                tok == *flag
                    || tok
                        .strip_prefix(flag)
                        .is_some_and(|rest| rest.starts_with('='))
            }
        })
    }) {
        return true;
    }

    // Shells, CLI multiplexers, build/LSP workers, and desktop/audio daemons.
    const BACKGROUND_BINARIES: &[&str] = &[
        "sh",
        "bash",
        "zsh",
        "fish",
        "dash",
        "csh",
        "tcsh",
        "tmux",
        "screen",
        "login",
        "su",
        "sudo",
        "ssh",
        "sshd",
        "ssh-agent",
        "gpg-agent",
        "cargo",
        "rustc",
        "rust-analyzer",
        "cc1",
        "ld",
        "lld",
        "mold",
        "cmake",
        "ninja",
        "make",
        "npm",
        "npx",
        "pnpm",
        "pnpx",
        "yarn",
        "corepack",
        "bun",
        "bunx",
        "deno",
        "node",
        "nodejs",
        "uv",
        "uvx",
        "pip",
        "pip3",
        "pipx",
        "gopls",
        "clangd",
        "pylsp",
        "tsserver",
        "pipewire",
        "pipewire-pulse",
        "wireplumber",
        "pulseaudio",
        "dbus-daemon",
        "dbus-broker",
        "systemd",
        "kwin",
        "kwin_wayland",
        "kwin_x11",
        "plasmashell",
        "kded5",
        "kded6",
        "kioslave",
        "kioslave5",
        "kioworker",
        "krunner",
        "kwalletd",
        "kwalletd5",
        "kwalletd6",
        "baloo_file",
        "akonadi",
        "gvfs",
        "gvfsd",
        "at-spi-bus-launcher",
        "at-spi2-registryd",
        "ibus-daemon",
        "fcitx",
        "fcitx5",
        "dconf-service",
        "polkitd",
        "rtkit-daemon",
        "upowerd",
        "udisksd",
        "networkmanager",
        "wpa_supplicant",
        "bluetoothd",
        "avahi-daemon",
        "cupsd",
        "colord",
        "accounts-daemon",
        "power-profiles-daemon",
        "thermald",
        "irqbalance",
        "cron",
        "crond",
        "atd",
        "rsyslogd",
        "journald",
        "udevd",
        "bwrap",
        "bws",
        "p11-kit-server",
        "p11-kit-remote",
        "mpris-proxy",
        "ydotoold",
        "fcitx5-plasma-theme-generator",
        "fusermount3",
        "cat",
        "ksmserver",
        "kaccess",
        "xembedsniproxy",
        "xsettingsd",
        "obexd",
        "knighttimed",
        "geoclue",
        "qdrant",
        "ollama",
        "postgres",
        "smartd",
        "snapd",
        "libvirtd",
        "virtlockd",
        "virtlogd",
        "lxcfs",
        "lxc-monitord",
        "dnsmasq",
        "charon-systemd",
        "modemmanager",
        "chronyd",
        "sddm",
        "chrome-remote-desktop",
        "chrome-remote-desktop-host",
        "kiri-daemon",
    ];
    BACKGROUND_BINARIES
        .iter()
        .any(|needle| matches_exec_token(&name_l, needle) || matches_exec_token(&exec_l, needle))
}

fn matches_exec_token(candidate: &str, needle: &str) -> bool {
    if candidate.is_empty() {
        return false;
    }
    if candidate == needle {
        return true;
    }
    candidate
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|segment| segment == needle)
}

fn read_desktop_bounded(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(MAX_DESKTOP_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_DESKTOP_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn xdg_data_home() -> Option<PathBuf> {
    if let Ok(data_home) = std::env::var("XDG_DATA_HOME") {
        let p = PathBuf::from(data_home);
        if p.is_absolute() {
            return Some(p);
        }
    }
    std::env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(".local/share"))
}

fn xdg_application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(data_home) = xdg_data_home() {
        dirs.push(data_home.join("applications"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    for root in data_dirs.split(':') {
        let p = PathBuf::from(root);
        if p.is_absolute() {
            dirs.push(p.join("applications"));
        }
    }
    dirs
}

fn xdg_icon_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(data_home) = xdg_data_home() {
        dirs.push(data_home.join("icons"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    for root in data_dirs.split(':') {
        let p = PathBuf::from(root);
        if p.is_absolute() {
            dirs.push(p.join("icons"));
            dirs.push(p.join("pixmaps"));
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tm-app-icons-{label}-{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        // Symlinked desktop files need an absolute target: with a relative
        // TMPDIR a relative target would resolve against the link's directory.
        fs::canonicalize(&dir).expect("canonicalize temp dir")
    }

    #[test]
    fn parse_desktop_entry_extracts_exec_wm_class_icon_and_categories() {
        let raw = r#"
[Desktop Entry]
Name=Firefox
Exec=env MOZ_ENABLE_WAYLAND=1 /usr/lib/firefox/firefox %u
StartupWMClass=firefox-esr
Icon=firefox
Categories=Network;WebBrowser;
"#;
        let entry = parse_desktop_entry(raw).expect("valid desktop entry");
        assert_eq!(entry.exec_bin.as_deref(), Some("firefox"));
        assert_eq!(entry.wm_class.as_deref(), Some("firefox-esr"));
        assert_eq!(entry.icon.as_deref(), Some("firefox"));
        assert_eq!(entry.categories, vec!["network", "webbrowser"]);
    }

    #[test]
    fn parse_desktop_entry_rejects_parent_traversal_icon_names() {
        let raw = r#"
[Desktop Entry]
Exec=/usr/bin/badapp
Icon=../../etc/passwd
"#;
        let entry = parse_desktop_entry(raw).expect("entry parses");
        assert_eq!(entry.icon, None);
    }

    #[test]
    fn index_resolves_freedesktop_icon_path_and_category() {
        let base = unique_temp_dir("resolve");
        let apps = base.join("applications");
        let icons = base.join("icons");
        let icon_dir = icons.join("hicolor/scalable/apps");
        fs::create_dir_all(&apps).expect("apps");
        fs::create_dir_all(&icon_dir).expect("icon_dir");

        fs::write(
            apps.join("myterm.desktop"),
            "[Desktop Entry]\nExec=/usr/bin/myterm %F\nIcon=myterm\nCategories=System;TerminalEmulator;\n",
        )
        .expect("write desktop");
        let expected_icon = icon_dir.join("myterm.svg");
        fs::write(&expected_icon, "<svg/>").expect("write icon");

        let index = DesktopIconIndex::from_dirs(&[apps], vec![icons]);
        let resolved = index.resolve("myterm", "/usr/bin/myterm --tab");
        assert_eq!(resolved.category, AppIconCategory::Terminal);
        assert_eq!(resolved.icon_name.as_deref(), Some("myterm"));
        assert_eq!(resolved.icon_path.as_deref(), Some(expected_icon.as_path()));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cache_evicts_least_recently_used_entry() {
        let mut cache = AppIconCache::new(DesktopIconIndex::default(), 2);
        let _ = cache.lookup("alpha", "/bin/alpha");
        let _ = cache.lookup("beta", "/bin/beta");
        // Touch alpha so beta becomes LRU.
        let _ = cache.lookup("alpha", "/bin/alpha");
        let _ = cache.lookup("gamma", "/bin/gamma");

        assert_eq!(cache.len(), 2);
        assert!(cache.entries.contains_key("alpha\0/bin/alpha"));
        assert!(cache.entries.contains_key("gamma\0/bin/gamma"));
        assert!(!cache.entries.contains_key("beta\0/bin/beta"));
    }

    #[test]
    fn category_fallback_classifies_common_processes() {
        assert_eq!(
            classify_category("firefox", "/usr/lib/firefox/firefox", &[]),
            AppIconCategory::Browser
        );
        assert_eq!(
            classify_category("alacritty", "/usr/bin/alacritty", &[]),
            AppIconCategory::Terminal
        );
        assert_eq!(
            classify_category("nvim", "nvim Cargo.toml", &[]),
            AppIconCategory::Editor
        );
        assert_eq!(
            classify_category("sshd", "/usr/sbin/sshd -D", &[]),
            AppIconCategory::Service
        );
        assert_eq!(
            classify_category("customtool", "/opt/customtool", &[]),
            AppIconCategory::Generic
        );
    }

    #[test]
    fn extract_exec_basename_handles_quoted_paths_with_spaces() {
        assert_eq!(
            extract_exec_basename(r#""/opt/My App/bin/my-app" %U"#).as_deref(),
            Some("my-app")
        );
        assert_eq!(
            extract_exec_basename("env FOO=1 '/usr/local/My Tools/editor' --new").as_deref(),
            Some("editor")
        );
        assert_eq!(
            extract_exec_basename(r"/opt/My\ App/runner --flag").as_deref(),
            Some("runner")
        );
    }

    #[cfg(unix)]
    #[test]
    fn from_dirs_indexes_symlinked_desktop_files() {
        use std::os::unix::fs::symlink;

        let base = unique_temp_dir("symlink");
        let store = base.join("store");
        let apps = base.join("applications");
        fs::create_dir_all(&store).expect("store");
        fs::create_dir_all(&apps).expect("apps");

        let target = store.join("nixterm.desktop");
        fs::write(
            &target,
            "[Desktop Entry]
Exec=/nix/store/abc-nixterm/bin/nixterm
Icon=nixterm
Categories=System;TerminalEmulator;
",
        )
        .expect("write target");
        symlink(&target, apps.join("nixterm.desktop")).expect("create symlink");

        let index = DesktopIconIndex::from_dirs(&[apps], Vec::new());
        let resolved = index.resolve("nixterm", "/nix/store/abc-nixterm/bin/nixterm");
        assert_eq!(resolved.category, AppIconCategory::Terminal);
        assert_eq!(resolved.icon_name.as_deref(), Some("nixterm"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn category_heuristics_avoid_false_positive_substrings() {
        assert_eq!(
            classify_category("encode", "/usr/bin/encode --codec h264", &[]),
            AppIconCategory::Generic
        );
        assert_eq!(
            classify_category("knowledge", "/usr/bin/knowledge --ledger", &[]),
            AppIconCategory::Generic
        );
        assert_eq!(
            classify_category("jobs", "/usr/bin/jobs --observability", &[]),
            AppIconCategory::Generic
        );
        assert_eq!(
            classify_category("fisher", "/usr/bin/fisher --initialized", &[]),
            AppIconCategory::Generic
        );
        assert_eq!(
            classify_category("code-insiders", "/usr/bin/code-insiders .", &[]),
            AppIconCategory::Editor
        );
        assert_eq!(
            classify_category("microsoft-edge", "/usr/bin/microsoft-edge-stable", &[]),
            AppIconCategory::Browser
        );
        assert_eq!(
            classify_category("obs-studio", "/usr/bin/obs", &[]),
            AppIconCategory::Media
        );
    }

    #[test]
    fn browser_children_shells_and_daemons_classify_as_background() {
        let base = unique_temp_dir("grouping");
        let apps = base.join("applications");
        let icons = base.join("icons");
        let icon_dir = icons.join("hicolor/scalable/apps");
        fs::create_dir_all(&apps).expect("apps");
        fs::create_dir_all(&icon_dir).expect("icon_dir");

        fs::write(
            apps.join("firefox.desktop"),
            "[Desktop Entry]
Exec=/usr/lib/firefox/firefox %u
Icon=firefox
Categories=Network;WebBrowser;
",
        )
        .expect("write firefox desktop");
        fs::write(icon_dir.join("firefox.svg"), "<svg/>").expect("write icon");

        let index = DesktopIconIndex::from_dirs(&[apps], vec![icons]);

        // Main Firefox process is a foreground app.
        let main_ff = index.resolve("firefox", "/usr/lib/firefox/firefox");
        assert!(main_ff.is_foreground_app());
        assert!(main_ff.icon_path.is_some());

        // Firefox content process ("Isolated Web Co" truncated comm) is background,
        // even though argv[0] is /usr/lib/firefox/firefox.
        let isolated = index.resolve(
            "Isolated Web Co",
            "/usr/lib/firefox/firefox -contentproc -childID 7 -isForBrowser",
        );
        assert!(!isolated.is_foreground_app());
        assert!(isolated.icon_path.is_some());

        // Chrome renderer / GPU helper is background.
        let chrome_renderer = index.resolve(
            "chrome",
            "/opt/google/chrome/chrome --type=renderer --enable-crashpad",
        );
        assert!(!chrome_renderer.is_foreground_app());

        // Interactive shells, LSP workers, and audio daemons are background.
        assert!(!index.resolve("bash", "/bin/bash").is_foreground_app());
        assert!(!index
            .resolve("rust-analyzer", "/usr/bin/rust-analyzer")
            .is_foreground_app());
        assert!(!index
            .resolve("pipewire", "/usr/bin/pipewire")
            .is_foreground_app());
        assert!(!index.resolve("[kworker/0:1]", "").is_foreground_app());

        // Flags ending with '=' keep prefix matching, while bare flags match exact or flag=value.
        assert!(!index
            .resolve(
                "chrome",
                "/opt/google/chrome/chrome --utility-sub-type=network.mojom.NetworkService"
            )
            .is_foreground_app());
        assert!(!index
            .resolve("firefox", "/usr/lib/firefox/firefox --headless=new")
            .is_foreground_app());
        assert!(index
            .resolve("firefox", "/usr/lib/firefox/firefox --daemonize-disabled")
            .is_foreground_app());

        // Terminal emulator itself remains a foreground app.
        assert!(index
            .resolve("alacritty", "/usr/bin/alacritty")
            .is_foreground_app());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn crashpad_helpers_and_cli_runners_stay_background() {
        let index = DesktopIconIndex::default();

        for (name, command) in [
            (
                "msedge_crashpad",
                "/opt/microsoft/msedge/msedge --type=utility --crashpad-handler",
            ),
            (
                "chrome_crashpad_handler",
                "/opt/google/chrome/chrome_crashpad_handler --no-periodic-tasks",
            ),
            (
                "electron_crashpad",
                "/usr/lib/electron/electron --crashpad-handler-pid=1",
            ),
            (
                "npm exec chrome-devtools-mcp",
                "npm exec chrome-devtools-mcp",
            ),
            ("node", "node /tmp/chrome-runner.js"),
        ] {
            assert!(
                is_background_child_or_daemon(name, command),
                "{name} / {command} must be classified as background"
            );
            let resolved = index.resolve(name, command);
            assert!(
                !resolved.is_app,
                "{name} / {command} must not be classified as an app"
            );
        }

        let msedge = index.resolve(
            "msedge",
            "/opt/microsoft/msedge/msedge --profile-directory=Default",
        );
        assert!(msedge.is_app);
        let chrome = index.resolve("chrome", "/opt/google/chrome/chrome");
        assert!(chrome.is_app);
    }

    #[test]
    fn truncated_comm_and_wrapper_processes_stay_background() {
        let index = DesktopIconIndex::default();
        for (name, command) in [
            ("npm", "npm exec @mozilla/firefox-mcp@latest --headless"),
            (
                "npm",
                "npm exec @playwright/mcp@latest --browser chromium --headless",
            ),
            ("xdg-desktop-por", "/usr/libexec/xdg-desktop-portal"),
            ("xdg-document-po", "/usr/libexec/xdg-document-portal"),
            ("xdg-permission-", "/usr/libexec/xdg-permission-store"),
            ("at-spi-bus-laun", "/usr/libexec/at-spi-bus-launcher"),
            ("MainThread", "/usr/lib/code-server/out/node/entry"),
        ] {
            assert!(
                is_background_child_or_daemon(name, command),
                "{name} / {command} must be classified as background"
            );
            let resolved = index.resolve(name, command);
            assert!(
                !resolved.is_app,
                "{name} / {command} must not be classified as an app"
            );
        }
    }

    #[test]
    fn desktop_index_resolution_is_deterministic_across_duplicate_exec_entries() {
        let base = std::env::temp_dir().join(format!(
            "gtm-app-icons-order-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir_all(&base).expect("create dir");
        fs::write(
            base.join("z-second.desktop"),
            "[Desktop Entry]\nExec=/usr/bin/demo-app\nIcon=second-icon\nCategories=Utility;\n",
        )
        .expect("write z");
        fs::write(
            base.join("a-first.desktop"),
            "[Desktop Entry]\nExec=/usr/bin/demo-app\nIcon=first-icon\nCategories=Utility;\n",
        )
        .expect("write a");

        let index = DesktopIconIndex::from_dirs(std::slice::from_ref(&base), Vec::new());
        let resolved = index.resolve("demo-app", "/usr/bin/demo-app");
        assert_eq!(resolved.icon_name.as_deref(), Some("first-icon"));

        let _ = fs::remove_dir_all(&base);
    }
}
