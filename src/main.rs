// Hide the console window in release builds on Windows.
#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{Datelike, Local, Timelike};
use iced::widget::{
    button, checkbox, column, container, horizontal_space, mouse_area, opaque, pick_list, row,
    scrollable, stack, text, text_editor, text_input, tooltip,
};
use iced::{
    window, Alignment, Background, Border, Color, Element, Font, Length, Padding, Size,
    Subscription, Task, Theme,
};
use iced::Point;
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::collections::VecDeque;
#[cfg(windows)]
use tray_icon::menu::ContextMenu;
#[cfg(windows)]
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
#[cfg(windows)]
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const APP_NAME: &str = "StartupManager";
const APP_TITLE: &str = "Startup Manager";
/// Name used before the rename; its settings folder is migrated and its autostart entry removed.
const LEGACY_APP_NAME: &str = "ScriptManager";

// Layout
const PAD: f32 = 14.0;
const DIVIDER_W: f32 = 12.0;
const MIN_LEFT: f32 = 230.0;
const MIN_RIGHT: f32 = 220.0;
const MIN_WINDOW: (f32, f32) = (550.0, 300.0);

// Integrated console / log viewer
const CONSOLE_CAP: usize = 100_000; // bytes kept in memory per entry
const VIEW_LINES: usize = 400; // lines drawn on screen
const LOG_TAIL: u64 = 100_000; // bytes read from a saved log
const DAY_NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

// Windows menu ids (fixed strings).
#[cfg(windows)]
const ID_SHOW: &str = "sm_show";
#[cfg(windows)]
const ID_QUIT: &str = "sm_quit";
#[cfg(windows)]
const ID_CUT: &str = "sm_cut";
#[cfg(windows)]
const ID_COPY: &str = "sm_copy";
#[cfg(windows)]
const ID_PASTE: &str = "sm_paste";

#[cfg(windows)]
const AUTOSTART_LABEL: &str = "Start with Windows";
#[cfg(not(windows))]
const AUTOSTART_LABEL: &str = "Start at login";

#[cfg(windows)]
const PH_COMMAND: &str = "py   |   pwsh   |   cmd   |   node";
#[cfg(not(windows))]
const PH_COMMAND: &str = "python3   |   bash   |   pwsh   |   node";
#[cfg(windows)]
const PH_ARGS: &str = r#"-u "C:\scripts\job.py" --verbose"#;
#[cfg(not(windows))]
const PH_ARGS: &str = r#"-u "/home/me/scripts/job.py" --verbose"#;
#[cfg(windows)]
const PH_DIR: &str = r"C:\scripts";
#[cfg(not(windows))]
const PH_DIR: &str = "/home/me/scripts";

/// Marker icons. Windows uses an icon font; Linux uses plain Unicode symbols.
#[derive(Clone, Copy)]
enum Glyph {
    Edit,
    View,
    Clock,
    Settings,
}

const GREEN: Color = Color::from_rgb(0.25, 0.80, 0.35);
const RED: Color = Color::from_rgb(0.95, 0.35, 0.35);
const ORANGE: Color = Color::from_rgb(0.95, 0.60, 0.25);
const GRAY: Color = Color::from_rgb(0.60, 0.60, 0.60);

// Card colours: (background, background while editing, border)
const STARTUP_ON: (Color, Color, Color) = (
    Color::from_rgb(0.13, 0.27, 0.16),
    Color::from_rgb(0.06, 0.12, 0.07),
    Color::from_rgb(0.25, 0.65, 0.35),
);
const STARTUP_OFF: (Color, Color, Color) = (
    Color::from_rgb(0.30, 0.13, 0.13),
    Color::from_rgb(0.13, 0.06, 0.06),
    Color::from_rgb(0.75, 0.30, 0.30),
);

// ───────────────────────────── Data model ─────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Script {
    id: u64,
    name: String,
    /// Executable that runs the script, e.g. `py`, `pwsh`, `cmd`, `node`.
    command: String,
    /// Raw argument string, exactly as typed in a terminal.
    args: String,
    /// Working directory (PWD). Empty = inherit from the manager.
    working_dir: String,
    run_at_start: bool,
    start_delay_secs: u64,
    /// Comma separated `HH:MM` list (24h, local time).
    times: String,
    /// Days on which `times` fire (Mon..Sun).
    days: [bool; 7],
    /// true = own visible console; false = hidden, output goes to a log file.
    show_console: bool,
    /// Free-text note about the entry.
    note: String,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            id: 0,
            name: "New script".into(),
            command: String::new(),
            args: String::new(),
            working_dir: String::new(),
            run_at_start: false,
            start_delay_secs: 0,
            times: String::new(),
            days: [true; 7],
            show_console: false,
            note: String::new(),
        }
    }
}

impl Script {
    fn parsed_times(&self) -> Vec<(u32, u32)> {
        self.times
            .split(',')
            .filter_map(|t| {
                let (h, m) = t.trim().split_once(':')?;
                let (h, m): (u32, u32) = (h.trim().parse().ok()?, m.trim().parse().ok()?);
                (h < 24 && m < 60).then_some((h, m))
            })
            .collect()
    }

    fn has_invalid_times(&self) -> bool {
        let given = self.times.split(',').filter(|t| !t.trim().is_empty()).count();
        given != self.parsed_times().len()
    }

    fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.run_at_start {
            parts.push(if self.start_delay_secs > 0 {
                format!("Runs at startup (+{}s)", self.start_delay_secs)
            } else {
                "Runs at startup".into()
            });
        } else {
            parts.push("Not set to run at startup".into());
        }
        if !self.parsed_times().is_empty() {
            parts.push(format!("Scheduled: {}", self.times.trim()));
        }
        parts.join("  |  ")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum ConsoleFontStyle {
    #[default]
    Regular,
    Bold,
    Italic,
    BoldItalic,
}

impl std::fmt::Display for ConsoleFontStyle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Regular => "Regular",
            Self::Bold => "Bold",
            Self::Italic => "Italic",
            Self::BoldItalic => "Bold Italic",
        })
    }
}

/// App-wide settings (Settings dialog).
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    /// Font family of the console / log viewer. Empty = system monospace font.
    console_font: String,
    /// Old fixed style (only read to migrate old config files).
    console_font_style: ConsoleFontStyle,
    /// Chosen variant of the font family, e.g. "SemiLight" or "Bold Italic". Empty = automatic.
    console_variant: String,
    console_font_size: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            console_font: String::new(),
            console_font_style: ConsoleFontStyle::Regular,
            console_variant: String::new(),
            console_font_size: 13.0,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Config {
    scripts: Vec<Script>,
    start_with_windows: bool,
    settings: Settings,
    /// Width in pixels of the entry list (the divider position).
    left_width: f32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            scripts: Vec::new(),
            start_with_windows: false,
            settings: Settings::default(),
            left_width: 430.0,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct ExportFile {
    app: String,
    version: u32,
    scripts: Vec<Script>,
}

/// An in-progress edit. Nothing is written to the config until the user presses Save.
#[derive(Clone)]
struct Draft {
    script: Script,
    is_new: bool,
    original: Option<Script>,
}

impl Draft {
    fn is_dirty(&self) -> bool {
        self.is_new || Some(&self.script) != self.original.as_ref()
    }
}

/// Where the user wants to go next (used by the "unsaved changes" prompt).
#[derive(Debug, Clone, Copy)]
enum Nav {
    View(u64),
    Edit(u64),
    Add,
}

#[derive(Debug, Clone, Copy)]
enum Field {
    Name,
    Command,
    Args,
    WorkDir,
    Delay,
    Times,
    FontName,
}

fn field_id(f: Field) -> text_input::Id {
    text_input::Id::new(match f {
        Field::Name => "f_name",
        Field::Command => "f_command",
        Field::Args => "f_args",
        Field::WorkDir => "f_workdir",
        Field::Delay => "f_delay",
        Field::Times => "f_times",
        Field::FontName => "f_fontname",
    })
}

// ───────────────────────────── Persistence / import / export ─────────────────────────────

fn data_dir() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    let dir = base.join(APP_NAME);
    let old = base.join(LEGACY_APP_NAME);
    // First start after the rename: keep the user's entries and logs.
    if !dir.exists() && old.exists() {
        let _ = fs::rename(&old, &dir);
    }
    let _ = fs::create_dir_all(&dir);
    dir
}

fn load_config(path: &Path) -> Config {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn parse_import(data: &str) -> Result<Vec<Script>, String> {
    if let Ok(f) = serde_json::from_str::<ExportFile>(data) {
        return Ok(f.scripts);
    }
    serde_json::from_str::<Vec<Script>>(data).map_err(|e| format!("Not a valid export file: {e}"))
}

async fn export_dialog(file_name: String, json: String) -> Result<Option<String>, String> {
    let Some(handle) = rfd::AsyncFileDialog::new()
        .set_file_name(file_name)
        .add_filter("JSON", &["json"])
        .save_file()
        .await
    else {
        return Ok(None);
    };
    match fs::write(handle.path(), json) {
        Ok(()) => Ok(Some(handle.file_name())),
        Err(e) => Err(e.to_string()),
    }
}

async fn import_dialog() -> Result<Option<Vec<Script>>, String> {
    let Some(handle) = rfd::AsyncFileDialog::new()
        .add_filter("JSON", &["json"])
        .pick_file()
        .await
    else {
        return Ok(None);
    };
    match fs::read_to_string(handle.path()) {
        Ok(data) => parse_import(&data).map(Some),
        Err(e) => Err(e.to_string()),
    }
}

// ───────────────────────────── Output capture (console + log files) ─────────────────────────────

/// Live output of one entry (stdout and stderr interleaved), capped at `CONSOLE_CAP` bytes.
type SharedConsole = Arc<Mutex<String>>;

/// Does the manager capture this entry's output? (Windows: not when it has its own console.)
fn uses_pipes(s: &Script) -> bool {
    #[cfg(windows)]
    {
        !s.show_console
    }
    #[cfg(not(windows))]
    {
        let _ = s;
        true
    }
}

fn log_file_path(s: &Script, log_dir: &Path) -> PathBuf {
    let safe: String = s
        .name
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    log_dir.join(format!("{}_{}.log", s.id, safe))
}

/// Newest log file of an entry (its name may have changed since the log was written).
fn find_log(log_dir: &Path, id: u64) -> Option<PathBuf> {
    let prefix = format!("{id}_");
    fs::read_dir(log_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with(&prefix) && name.ends_with(".log")
        })
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}

fn read_log_tail(path: &Path, max: u64) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len > max {
        let _ = file.seek(SeekFrom::Start(len - max));
    }
    let mut bytes = Vec::new();
    let _ = file.read_to_end(&mut bytes);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if len > max {
        // The cut usually lands mid-line: drop the partial first line.
        if let Some((_, rest)) = text.split_once('\n') {
            text = rest.to_string();
        }
    }
    clean_output(&text)
}

fn append_log(path: &Path, text: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(text.as_bytes());
    }
}

fn push_console(console: &SharedConsole, text: &str) {
    if let Ok(mut buf) = console.lock() {
        buf.push_str(text);
        if buf.len() > CONSOLE_CAP {
            let mut cut = buf.len() - CONSOLE_CAP * 3 / 4;
            while !buf.is_char_boundary(cut) {
                cut += 1;
            }
            if let Some(i) = buf[cut..].find('\n') {
                cut += i + 1;
            }
            buf.drain(..cut);
        }
    }
}

/// Removes ANSI colour/cursor sequences and carriage returns, which a plain text view cannot show.
fn clean_output(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' {
                            break;
                        }
                        if n == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' => {}
            _ => out.push(c),
        }
    }
    out
}

fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= n {
        text.to_string()
    } else {
        lines[lines.len() - n..].join("\n")
    }
}

/// Reads one pipe line by line into the live console and the log file.
fn pump<R: Read + Send + 'static>(reader: R, console: SharedConsole, log: Arc<Mutex<File>>) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    if let Ok(mut f) = log.lock() {
                        let _ = f.write_all(line.as_bytes());
                    }
                    push_console(&console, &clean_output(&line));
                }
            }
        }
    });
}

/// Font families must be `&'static str`; typed names are kept in a small cache.
fn intern(name: &str) -> &'static str {
    static CACHE: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(found) = cache.iter().find(|c| **c == name) {
        return *found;
    }
    let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
    cache.push(leaked);
    leaked
}

// ───────────────────────────── Installed fonts ─────────────────────────────
//
// Iced registers a font only under its *typographic* family ("Cascadia Code"), and its weight
// setting has no step for e.g. SemiLight (350). So the manager scans the installed fonts itself,
// lists the real variants of a family, understands Windows-style names such as
// "Cascadia Code SemiLight", and loads a renamed copy of the exact face to draw with.

#[derive(Clone)]
struct Variant {
    label: String,
    weight: u16,
    italic: bool,
    /// Slanted rather than a true italic design.
    oblique: bool,
    /// OS/2 width class, 1 (ultra condensed) .. 9 (ultra expanded), 5 = normal.
    width_class: u16,
    id: fontdb::ID,
    /// Other names that identify this variant ("Cascadia Code SemiLight", PostScript name, ...).
    aliases: Vec<String>,
}

impl Variant {
    fn display(&self) -> String {
        self.label.clone()
    }
}

/// Identifies one generated font copy: the face it was made from.
type AliasKey = fontdb::ID;

struct FamilyEntry {
    name: String,
    variants: Vec<Variant>,
}

struct FontCatalog {
    db: fontdb::Database,
    families: Vec<FamilyEntry>,
    by_name: HashMap<String, usize>,
    aliases: HashMap<String, (usize, usize)>,
}

impl std::fmt::Debug for FontCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FontCatalog({} families)", self.families.len())
    }
}

impl FontCatalog {
    /// Family name, or an alias that also names one variant.
    fn find(&self, name: &str) -> Option<(usize, Option<usize>)> {
        let key = name.trim().to_lowercase();
        if let Some(&family) = self.by_name.get(&key) {
            return Some((family, None));
        }
        self.aliases.get(&key).map(|&(f, v)| (f, Some(v)))
    }

    fn pick_variant(&self, family: usize, wanted: &str, alias: Option<usize>) -> usize {
        let variants = &self.families[family].variants;
        let wanted = wanted.trim().to_lowercase();
        if !wanted.is_empty() {
            if let Some(i) = variants.iter().position(|v| {
                v.display().to_lowercase() == wanted || v.label.to_lowercase() == wanted
            }) {
                return i;
            }
        }
        if let Some(a) = alias {
            return a;
        }
        // Otherwise the upright face closest to Regular.
        variants
            .iter()
            .enumerate()
            .min_by_key(|(_, v)| (v.italic as u8, (v.weight as i32 - 400).abs()))
            .map(|(i, _)| i)
            .unwrap_or(0)
    }
}

/// Preferred English name string, else any Unicode one.
fn name_string(face: &ttf_parser::Face, id: u16) -> Option<String> {
    let mut fallback = None;
    for name in face.names() {
        if name.name_id != id || !name.is_unicode() {
            continue;
        }
        let Some(text) = name.to_string() else {
            continue;
        };
        if name.language_id == 0x0409 {
            return Some(text);
        }
        fallback.get_or_insert(text);
    }
    fallback
}

/// Family name + variant (with its alias names) of one font face.
fn parse_face(id: fontdb::ID, data: &[u8], index: u32) -> Vec<(String, Variant)> {
    let Ok(face) = ttf_parser::Face::parse(data, index) else {
        return Vec::new();
    };
    let Some(family) = name_string(&face, 16).or_else(|| name_string(&face, 1)) else {
        return Vec::new();
    };
    let subfamily = name_string(&face, 17)
        .or_else(|| name_string(&face, 2))
        .unwrap_or_else(|| "Regular".to_string());

    let mut aliases = Vec::new();
    if let Some(gdi) = name_string(&face, 1) {
        if !gdi.eq_ignore_ascii_case(&family) {
            aliases.push(gdi); // e.g. "Cascadia Code SemiLight"
        }
    }
    aliases.extend(name_string(&face, 4)); // full name
    aliases.extend(name_string(&face, 6)); // PostScript name

    vec![(
        family,
        Variant {
            label: subfamily,
            weight: face.weight().to_number(),
            italic: face.is_italic() || face.is_oblique(),
            oblique: face.is_oblique() && !face.is_italic(),
            width_class: face.width().to_number(),
            id,
            aliases,
        },
    )]
}

/// Scans all installed fonts (including Windows fonts registered outside the font folder).
fn build_font_catalog() -> FontCatalog {
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    #[cfg(windows)]
    for path in registered_custom_font_paths() {
        let _ = db.load_font_file(path);
    }

    let ids: Vec<fontdb::ID> = db.faces().map(|f| f.id).collect();
    let mut found: Vec<(String, Variant)> = Vec::new();
    for id in ids {
        if let Some(list) = db.with_face_data(id, |data, index| parse_face(id, data, index)) {
            found.extend(list);
        }
    }

    // Group the faces by family.
    let mut families: Vec<FamilyEntry> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (family, variant) in found {
        let key = family.to_lowercase();
        let at = match index.get(&key) {
            Some(&i) => i,
            None => {
                families.push(FamilyEntry {
                    name: family,
                    variants: Vec::new(),
                });
                index.insert(key, families.len() - 1);
                families.len() - 1
            }
        };
        let list = &mut families[at].variants;
        match list.iter_mut().find(|v| {
            v.weight == variant.weight
                && v.italic == variant.italic
                && v.width_class == variant.width_class
        }) {
            Some(existing) => existing.aliases.extend(variant.aliases),
            None => list.push(variant),
        }
    }
    families.sort_by_key(|f| f.name.to_lowercase());
    for f in &mut families {
        f.variants.sort_by_key(|v| (v.weight, v.italic));
    }

    let mut by_name = HashMap::new();
    let mut aliases = HashMap::new();
    for (fi, f) in families.iter().enumerate() {
        by_name.insert(f.name.to_lowercase(), fi);
        for (vi, v) in f.variants.iter().enumerate() {
            for a in &v.aliases {
                aliases.entry(a.to_lowercase()).or_insert((fi, vi));
            }
        }
    }

    FontCatalog {
        db,
        families,
        by_name,
        aliases,
    }
}

fn table_checksum(table: &[u8]) -> u32 {
    let mut sum = 0u32;
    for chunk in table.chunks(4) {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum = sum.wrapping_add(u32::from_be_bytes(word));
    }
    sum
}

/// Minimal `name` table that only says: family = `family`, style = Regular.
fn build_name_table(family: &str) -> Vec<u8> {
    let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(|u| u.to_be_bytes()).collect() };
    let postscript: String = family.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let entries: [(u16, Vec<u8>); 4] = [
        (1, utf16(family)),
        (2, utf16("Regular")),
        (4, utf16(family)),
        (6, utf16(&postscript)),
    ];
    let mut records = Vec::new();
    let mut strings = Vec::new();
    for (id, text) in &entries {
        records.extend_from_slice(&3u16.to_be_bytes()); // platform: Windows
        records.extend_from_slice(&1u16.to_be_bytes()); // encoding: Unicode BMP
        records.extend_from_slice(&0x0409u16.to_be_bytes()); // English (US)
        records.extend_from_slice(&id.to_be_bytes());
        records.extend_from_slice(&(text.len() as u16).to_be_bytes());
        records.extend_from_slice(&(strings.len() as u16).to_be_bytes());
        strings.extend_from_slice(text);
    }
    let mut table = Vec::new();
    table.extend_from_slice(&0u16.to_be_bytes()); // format 0
    table.extend_from_slice(&(entries.len() as u16).to_be_bytes());
    table.extend_from_slice(&((6 + 12 * entries.len()) as u16).to_be_bytes());
    table.extend(records);
    table.extend(strings);
    table
}

/// Table directory of one face (also works for a face inside a .ttc collection).
fn read_font_tables(data: &[u8], face_index: u32) -> Option<(Vec<u8>, Vec<([u8; 4], Vec<u8>)>)> {
    let be16 = |o: usize| -> Option<u16> {
        Some(u16::from_be_bytes(data.get(o..o + 2)?.try_into().ok()?))
    };
    let be32 = |o: usize| -> Option<u32> {
        Some(u32::from_be_bytes(data.get(o..o + 4)?.try_into().ok()?))
    };

    // Font collections (.ttc): 'ttcf', version, count, then one offset per face.
    let base = if data.get(0..4)? == b"ttcf" {
        be32(12 + 4 * face_index as usize)? as usize
    } else {
        0
    };
    let version = data.get(base..base + 4)?.to_vec();
    let table_count = be16(base + 4)? as usize;

    let mut tables = Vec::with_capacity(table_count + 4);
    for i in 0..table_count {
        let record = base + 12 + 16 * i;
        let tag = <[u8; 4]>::try_from(data.get(record..record + 4)?).ok()?;
        let offset = be32(record + 8)? as usize;
        let length = be32(record + 12)? as usize;
        tables.push((tag, data.get(offset..offset.checked_add(length)?)?.to_vec()));
    }
    Some((version, tables))
}

/// Writes a standalone sfnt font from its tables.
fn assemble_font(version: Vec<u8>, mut tables: Vec<([u8; 4], Vec<u8>)>) -> Vec<u8> {
    tables.sort_by(|a, b| a.0.cmp(&b.0));
    let n = tables.len();
    let mut pow = 1usize;
    let mut entry_selector = 0u16;
    while pow * 2 <= n {
        pow *= 2;
        entry_selector += 1;
    }
    let search_range = (pow * 16) as u16;
    let range_shift = (n * 16) as u16 - search_range;

    let mut out = Vec::new();
    out.extend_from_slice(&version);
    out.extend_from_slice(&(n as u16).to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());

    let directory_end = 12 + 16 * n;
    let mut body: Vec<u8> = Vec::new();
    for (tag, table) in &tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&table_checksum(table).to_be_bytes());
        out.extend_from_slice(&((directory_end + body.len()) as u32).to_be_bytes());
        out.extend_from_slice(&(table.len() as u32).to_be_bytes());
        body.extend_from_slice(table);
        while body.len() % 4 != 0 {
            body.push(0);
        }
    }
    out.extend_from_slice(&body);
    out
}

/// Standalone copy of one face of a font file whose family name is `family`. Drawing with that
/// name selects exactly this face, whatever its weight (e.g. SemiLight = 350).
fn font_with_family_name(data: &[u8], face_index: u32, family: &str) -> Option<Vec<u8>> {
    let (version, mut tables) = read_font_tables(data, face_index)?;
    tables.retain(|(tag, _)| tag != b"name" && tag != b"DSIG");
    tables.push((*b"name", build_name_table(family)));
    make_upright_regular(&mut tables);
    Some(assemble_font(version, tables))
}

/// Marks a font as upright, normal width and regular in its OS/2, head and post tables, so a
/// request for (Normal, Normal) always matches it. The outlines are not touched.
fn make_upright_regular(tables: &mut [([u8; 4], Vec<u8>)]) {
    for (tag, table) in tables.iter_mut() {
        match &tag[..] {
            b"OS/2" => {
                if table.len() >= 8 {
                    table[6..8].copy_from_slice(&5u16.to_be_bytes()); // usWidthClass: normal
                }
                if table.len() >= 64 {
                    let selection = u16::from_be_bytes([table[62], table[63]]);
                    // clear italic / bold / oblique, set "regular"
                    let selection = (selection & !(0x0001 | 0x0020 | 0x0200)) | 0x0040;
                    table[62..64].copy_from_slice(&selection.to_be_bytes());
                }
            }
            b"head" if table.len() >= 46 => {
                table[44..46].copy_from_slice(&0u16.to_be_bytes()); // macStyle
            }
            b"post" if table.len() >= 8 => {
                table[4..8].copy_from_slice(&0u32.to_be_bytes()); // italicAngle
            }
            _ => {}
        }
    }
}

/// Parses a generated font the way the text engine will, and checks that it registers as `alias`.
fn verify_generated_font(bytes: &[u8], alias: &str) -> bool {
    let mut db = fontdb::Database::new();
    db.load_font_data(bytes.to_vec());
    let found = db
        .faces()
        .any(|face| face.families.iter().any(|(name, _)| name == alias));
    found
}

fn iced_stretch(width_class: u16) -> iced::font::Stretch {
    use iced::font::Stretch;
    match width_class {
        1 => Stretch::UltraCondensed,
        2 => Stretch::ExtraCondensed,
        3 => Stretch::Condensed,
        4 => Stretch::SemiCondensed,
        6 => Stretch::SemiExpanded,
        7 => Stretch::Expanded,
        8 => Stretch::ExtraExpanded,
        9 => Stretch::UltraExpanded,
        _ => Stretch::Normal,
    }
}

fn iced_weight(weight: u16) -> iced::font::Weight {
    use iced::font::Weight;
    match ((weight as f32 / 100.0).round() as u32).clamp(1, 9) {
        1 => Weight::Thin,
        2 => Weight::ExtraLight,
        3 => Weight::Light,
        4 => Weight::Normal,
        5 => Weight::Medium,
        6 => Weight::Semibold,
        7 => Weight::Bold,
        8 => Weight::ExtraBold,
        _ => Weight::Black,
    }
}

// ───────────────────────────── Executable lookup (PATH) ─────────────────────────────

fn candidate_names(cmd: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        let has_ext = Path::new(cmd)
            .extension()
            .map(|e| e.eq_ignore_ascii_case("exe") || e.eq_ignore_ascii_case("com"))
            .unwrap_or(false);
        if has_ext {
            vec![cmd.to_string()]
        } else {
            vec![format!("{cmd}.exe"), format!("{cmd}.com")]
        }
    }
    #[cfg(not(windows))]
    {
        vec![cmd.to_string()]
    }
}

/// Windows: a regular file. Unix: a regular file with an execute bit.
fn is_runnable_file(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// Looks for the command in every directory listed in PATH
/// (Windows: `<cmd>.exe` / `<cmd>.com`, Linux: an executable file named `<cmd>`).
fn find_executable(cmd: &str) -> bool {
    let cmd = cmd.trim().trim_matches('"');
    if cmd.is_empty() {
        return false;
    }
    let names = candidate_names(cmd);

    // Explicit path (contains a separator): check it directly.
    if cmd.contains('\\') || cmd.contains('/') {
        return names.iter().any(|n| is_runnable_file(Path::new(n)));
    }

    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| names.iter().any(|n| is_runnable_file(&dir.join(n))))
}

// ───────────────────────────── Process handling ─────────────────────────────

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

/// Linux only: environment variables the manager changed for itself
/// (see `prepare_linux_session`). Scripts get the original values back.
#[cfg(target_os = "linux")]
static ORIGINAL_ENV: std::sync::OnceLock<Vec<(&'static str, Option<std::ffi::OsString>)>> =
    std::sync::OnceLock::new();

fn launch(s: &Script, log_dir: &Path, console: &SharedConsole) -> std::io::Result<Child> {
    if s.command.trim().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "command is empty",
        ));
    }

    let mut cmd = Command::new(s.command.trim());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if !s.args.trim().is_empty() {
            // Pass arguments verbatim, so quoting works like in cmd/PowerShell.
            cmd.raw_arg(s.args.trim());
        }
        cmd.creation_flags(if s.show_console {
            CREATE_NEW_CONSOLE
        } else {
            CREATE_NO_WINDOW
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Shell-style splitting (quotes and backslashes); no variable/~ expansion.
        match shlex::split(&s.args) {
            Some(args) => {
                cmd.args(args);
            }
            None => {
                cmd.args(s.args.split_whitespace());
            }
        }
        // Own process group, so Kill can take down the whole tree.
        cmd.process_group(0);
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(saved) = ORIGINAL_ENV.get() {
            for (key, value) in saved {
                match value {
                    Some(v) => {
                        cmd.env(key, v);
                    }
                    None => {
                        cmd.env_remove(key);
                    }
                }
            }
        }
    }

    if !s.working_dir.trim().is_empty() {
        cmd.current_dir(s.working_dir.trim());
    }

    // Output goes through pipes into the integrated console and the log file.
    // (Windows only: an entry with "own console window" keeps a real console instead.)
    let log_file = if uses_pipes(s) {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_file_path(s, log_dir))?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Python buffers piped output unless told otherwise.
            .env("PYTHONUNBUFFERED", "1");
        Some(file)
    } else {
        None
    };

    let mut child = cmd.spawn()?;

    if let Some(file) = log_file {
        let log = Arc::new(Mutex::new(file));
        let header = format!(
            "\n=== Started {} (PID {}) ===\n",
            Local::now().format("%Y-%m-%d %H:%M:%S"),
            child.id()
        );
        if let Ok(mut f) = log.lock() {
            let _ = f.write_all(header.as_bytes());
        }
        push_console(console, &header);
        if let Some(out) = child.stdout.take() {
            pump(out, console.clone(), log.clone());
        }
        if let Some(err) = child.stderr.take() {
            pump(err, console.clone(), log.clone());
        }
    }

    Ok(child)
}

/// Kill the process and everything it spawned.
fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(unix)]
    {
        // Negative pid = the whole process group created in `launch`.
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

// ───────────────────────────── Platform helpers ─────────────────────────────

#[cfg(windows)]
fn set_autostart(enable: bool) -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")
        .map_err(|e| e.to_string())?;
    let _ = key.delete_value(LEGACY_APP_NAME);
    if enable {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        key.set_value(APP_NAME, &format!("\"{}\" --minimized", exe.display()))
            .map_err(|e| e.to_string())
    } else {
        let _ = key.delete_value(APP_NAME);
        Ok(())
    }
}

/// Linux: an XDG autostart entry in ~/.config/autostart.
#[cfg(target_os = "linux")]
fn set_autostart(enable: bool) -> Result<(), String> {
    let dir = dirs::config_dir()
        .ok_or("no config directory")?
        .join("autostart");
    let file = dir.join("startup-manager.desktop");
    let _ = fs::remove_file(dir.join("script-manager.desktop")); // pre-rename entry
    if enable {
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exec = exe
            .display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=Startup Manager\n\
             Comment=Runs scripts at login and lives in the system tray\n\
             Exec=\"{exec}\" --minimized\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
        );
        fs::write(file, entry).map_err(|e| e.to_string())
    } else {
        match fs::remove_file(file) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn set_autostart(_enable: bool) -> Result<(), String> {
    Err("Autostart is only implemented for Windows and Linux".into())
}

/// Windows 11 starts at build 22000.
#[cfg(windows)]
fn is_windows_11() -> bool {
    use winreg::enums::HKEY_LOCAL_MACHINE;
    use winreg::RegKey;
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
        .ok()
        .and_then(|k| k.get_value::<String, _>("CurrentBuildNumber").ok())
        .and_then(|b| b.parse::<u32>().ok())
        .map(|b| b >= 22000)
        .unwrap_or(false)
}

/// Iced only scans the standard font folders. Fonts that an installer registered in the Windows
/// registry with a path somewhere else (HKLM/HKCU ...\CurrentVersion\Fonts) are invisible to it,
/// so their files are read here and handed to the font system at startup.
#[cfg(windows)]
fn registered_custom_font_paths() -> Vec<PathBuf> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    use winreg::RegKey;

    let system_fonts = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("windir"))
        .map(|root| PathBuf::from(root).join("Fonts").to_string_lossy().to_lowercase());

    let mut paths: Vec<PathBuf> = Vec::new();
    for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        let Ok(key) = RegKey::predef(root)
            .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Fonts")
        else {
            continue;
        };
        for (name, _) in key.enum_values().filter_map(|v| v.ok()) {
            let Ok(value) = key.get_value::<String, _>(&name) else {
                continue;
            };
            let path = PathBuf::from(value.trim().trim_matches('"'));
            let is_font = path
                .extension()
                .map(|e| {
                    let e = e.to_string_lossy().to_lowercase();
                    matches!(e.as_str(), "ttf" | "otf" | "ttc" | "otc")
                })
                .unwrap_or(false);
            if !path.is_absolute() || !is_font {
                continue; // relative names live in the Windows font folder
            }
            // The Windows font folder is already scanned.
            if let Some(sys) = &system_fonts {
                if path.to_string_lossy().to_lowercase().starts_with(sys.as_str()) {
                    continue;
                }
            }
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths
}

#[cfg(windows)]
fn registered_custom_fonts() -> Vec<Vec<u8>> {
    registered_custom_font_paths()
        .into_iter()
        .filter_map(|p| fs::read(p).ok())
        .collect()
}

/// Win11 ships "Segoe Fluent Icons"; Win10 ships "Segoe MDL2 Assets".
#[cfg(windows)]
fn pick_icon_font() -> Font {
    if is_windows_11() {
        Font::with_name("Segoe Fluent Icons")
    } else {
        Font::with_name("Segoe MDL2 Assets")
    }
}

#[cfg(not(windows))]
fn pick_icon_font() -> Font {
    Font::DEFAULT
}

/// Windows: injects Ctrl+<key> into the focused control (used by the Cut/Copy/Paste menu).
#[cfg(windows)]
fn send_ctrl_combo(key: u16) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

    fn kb(vk: u16, up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }
    let inputs = [kb(VK_CONTROL, false), kb(key, false), kb(key, true), kb(VK_CONTROL, true)];
    unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        );
    }
}

/// Linux: winit cannot hide a window on Wayland, which "hide to tray" needs. So, unless the
/// user opts out with SCRIPT_MANAGER_WAYLAND=1, run through XWayland. Scripts started by the
/// manager get the original environment back (see `ORIGINAL_ENV`).
#[cfg(target_os = "linux")]
fn prepare_linux_session() {
    if std::env::var_os("SCRIPT_MANAGER_WAYLAND").is_some()
        || std::env::var_os("DISPLAY").is_none()
    {
        return;
    }
    let Some(wayland) = std::env::var_os("WAYLAND_DISPLAY") else {
        return; // already an X11 session
    };
    let session = std::env::var_os("XDG_SESSION_TYPE");
    let _ = ORIGINAL_ENV.set(vec![
        ("WAYLAND_DISPLAY", Some(wayland)),
        ("XDG_SESSION_TYPE", session),
    ]);
    std::env::remove_var("WAYLAND_DISPLAY");
    std::env::set_var("XDG_SESSION_TYPE", "x11");
}

// ───────────────────────────── Single instance ─────────────────────────────

/// Windows: a named, auto-reset event is both the "already running?" check and the signal
/// telling the running instance to show its window.
#[cfg(windows)]
mod single {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
    use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

    pub struct Guard(isize);

    impl Guard {
        /// true once if another instance asked us to show the window.
        pub fn poll(&self) -> bool {
            self.0 != 0 && unsafe { WaitForSingleObject(self.0 as HANDLE, 0) == WAIT_OBJECT_0 }
        }
    }

    pub enum Instance {
        First(Guard),
        Already,
    }

    /// `signal`: ask an already-running instance to show its window.
    pub fn acquire(signal: bool) -> Instance {
        let name: Vec<u16> = "Local\\StartupManager_ShowWindow"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let h = CreateEventW(std::ptr::null(), 0, 0, name.as_ptr());
            if h.is_null() {
                return Instance::First(Guard(0)); // could not create it: do not block startup
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                if signal {
                    // Let the running instance take the foreground.
                    AllowSetForegroundWindow(u32::MAX);
                    SetEvent(h);
                }
                return Instance::Already;
            }
            Instance::First(Guard(h as isize))
        }
    }
}

/// Linux: a Unix socket in the runtime dir. If connecting works, an instance is already
/// running; a stale socket file (nobody listening) is replaced.
#[cfg(not(windows))]
mod single {
    use std::io::Write;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;

    pub struct Guard(Option<UnixListener>);

    impl Guard {
        /// true if another instance asked us to show the window.
        pub fn poll(&self) -> bool {
            let Some(listener) = &self.0 else {
                return false;
            };
            let mut asked = false;
            while let Ok((stream, _)) = listener.accept() {
                asked = true;
                drop(stream);
            }
            asked
        }
    }

    pub enum Instance {
        First(Guard),
        Already,
    }

    fn socket_path() -> PathBuf {
        dirs::runtime_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("startup-manager.sock")
    }

    pub fn acquire(signal: bool) -> Instance {
        let path = socket_path();
        if let Ok(mut stream) = UnixStream::connect(&path) {
            if signal {
                let _ = stream.write_all(b"show\n");
            }
            return Instance::Already;
        }
        let _ = std::fs::remove_file(&path);
        match UnixListener::bind(&path) {
            Ok(listener) => {
                let _ = listener.set_nonblocking(true);
                Instance::First(Guard(Some(listener)))
            }
            Err(_) => Instance::First(Guard(None)), // do not block startup
        }
    }
}

// ───────────────────────────── Tray icon ─────────────────────────────

/// Set once a tray icon exists. If it never does (no tray host on the desktop, ...),
/// "hide to tray" falls back to minimizing so the window can never get stranded.
static TRAY_OK: AtomicBool = AtomicBool::new(false);

fn icon_rgba() -> Vec<u8> {
    let size = 32u32;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (dx, dy) = (x as f32 - 15.5, y as f32 - 15.5);
            let inside_circle = (dx * dx + dy * dy).sqrt() <= 14.5;
            let in_triangle = (11..=23).contains(&x) && (dy.abs() <= (23.0 - x as f32) * 0.8);
            let px: [u8; 4] = if inside_circle && in_triangle {
                [255, 255, 255, 255]
            } else if inside_circle {
                [40, 120, 220, 255]
            } else {
                [0, 0, 0, 0]
            };
            rgba.extend_from_slice(&px);
        }
    }
    rgba
}

// ── Windows: tray-icon crate, on the main/UI thread ──

#[cfg(windows)]
fn make_icon() -> Icon {
    Icon::from_rgba(icon_rgba(), 32, 32).expect("valid icon")
}

#[cfg(windows)]
fn build_tray() -> Option<TrayIcon> {
    let menu = Menu::new();
    let show = MenuItem::with_id(ID_SHOW, "Show window", true, None);
    let quit = MenuItem::with_id(ID_QUIT, "Quit (stops all scripts)", true, None);
    let _ = menu.append(&show);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&quit);

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("Startup Manager")
        .with_icon(make_icon())
        .build()
        .ok()?;
    TRAY_OK.store(true, Ordering::SeqCst);
    Some(tray)
}

// ── Linux: pure-Rust StatusNotifierItem (D-Bus) via `ksni`, no GTK / appindicator ──

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum TrayCmd {
    Show,
    Quit,
}

/// The tray runs on its own thread; its clicks are queued here and handled by the GUI tick.
#[cfg(target_os = "linux")]
static TRAY_CMDS: Mutex<VecDeque<TrayCmd>> = Mutex::new(VecDeque::new());

#[cfg(target_os = "linux")]
fn push_tray_cmd(cmd: TrayCmd) {
    if let Ok(mut queue) = TRAY_CMDS.lock() {
        queue.push_back(cmd);
    }
}

#[cfg(target_os = "linux")]
struct LinuxTray;

#[cfg(target_os = "linux")]
impl ksni::Tray for LinuxTray {
    fn id(&self) -> String {
        "startup-manager".into()
    }

    fn title(&self) -> String {
        "Startup Manager".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        // StatusNotifierItem wants ARGB32.
        let data = icon_rgba()
            .chunks_exact(4)
            .flat_map(|p| [p[3], p[0], p[1], p[2]])
            .collect();
        vec![ksni::Icon {
            width: 32,
            height: 32,
            data,
        }]
    }

    /// Left click (not every desktop sends this; the menu always works).
    fn activate(&mut self, _x: i32, _y: i32) {
        push_tray_cmd(TrayCmd::Show);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        vec![
            StandardItem {
                label: "Show window".into(),
                activate: Box::new(|_| push_tray_cmd(TrayCmd::Show)),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "Quit (stops all scripts)".into(),
                activate: Box::new(|_| push_tray_cmd(TrayCmd::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Registers the tray on a helper thread. Without a tray host on the session bus (e.g. GNOME
/// without the AppIndicator extension, or a panel that is still starting at login) it keeps
/// retrying every 5 seconds; until it succeeds, `TRAY_OK` stays false and the window is never hidden.
#[cfg(target_os = "linux")]
fn spawn_tray_thread() {
    std::thread::spawn(|| {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        runtime.block_on(async {
            use ksni::TrayMethods;
            loop {
                match LinuxTray.spawn().await {
                    Ok(handle) => {
                        TRAY_OK.store(true, Ordering::SeqCst);
                        let _keep_alive = handle;
                        std::future::pending::<()>().await;
                    }
                    Err(_) => tokio::time::sleep(Duration::from_secs(5)).await,
                }
            }
        });
    });
}

// ───────────────────────────── Application ─────────────────────────────

struct App {
    config: Config,
    config_path: PathBuf,
    log_dir: PathBuf,

    selected: Option<u64>,
    draft: Option<Draft>,
    prompt: Option<Nav>,
    confirm_delete: Option<u64>,
    exe_found: Option<bool>,

    running: HashMap<u64, Child>,
    pending: HashMap<u64, Instant>,
    status: HashMap<u64, String>,
    last_minute: Option<(i32, u32, u32, u32)>,

    window_id: Option<window::Id>,
    notice: Option<(String, bool, Instant)>,
    entry_notice: Option<(u64, String, Instant)>,
    instance: single::Guard,
    icon_font: Font,
    minimized_start: bool,
    started: Instant,
    startup_checked: bool,

    // Integrated console / log viewer
    consoles: HashMap<u64, SharedConsole>,
    log_paths: HashMap<u64, PathBuf>,
    show_output: bool,
    log_view: Option<(u64, String)>,

    // Settings dialog and the resizable divider
    settings_open: bool,
    win_w: f32,
    dragging: bool,
    cursor: Point,

    // Installed-font catalog and the exact-face copy used for the console font
    font_catalog: Option<Arc<FontCatalog>>,
    console_alias: Option<(AliasKey, &'static str)>,
    alias_pending: Option<AliasKey>,
    alias_error: Option<(AliasKey, String)>,
    // Editor state of the note field (kept in sync with the draft)
    note_content: text_editor::Content,
    alias_counter: u32,

    // Windows: tray icon lives here, plus the native Cut/Copy/Paste popup.
    #[cfg(windows)]
    hwnd: isize,
    #[cfg(windows)]
    _tray: Option<TrayIcon>,
    #[cfg(windows)]
    ctx_menu: Menu,
    // Linux: the field context menu is drawn in-app.
    #[cfg(not(windows))]
    field_menu: Option<(Field, Point)>,
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    GotWindowId(Option<window::Id>),
    #[cfg(windows)]
    GotHwnd(isize),
    CloseRequested(window::Id),
    HideToTray,
    ShowWindow,
    Quit,
    ToggleAutostart(bool),

    Add,
    StopAll,
    OpenSettings,
    CloseSettings,
    FontName(String),
    FontVariant(String),
    CatalogReady(Arc<FontCatalog>),
    AliasBytes(AliasKey, String, Result<Vec<u8>, String>),
    AliasLoaded(AliasKey, String),
    NoteAction(text_editor::Action),
    FontSizeStep(f32),
    ToggleOutput,
    CopyOutput,
    ClearOutput,
    CursorMoved(Point),
    DragStart,
    DragEnd,
    Resized(Size),
    #[cfg(windows)]
    CustomFonts(Vec<Vec<u8>>),
    #[cfg(windows)]
    FontLoaded,
    View(u64),
    EditBtn(u64),
    AskDelete(u64),
    DeleteConfirmed,
    DeleteCancelled,
    Delete(u64),
    Start(u64),
    Kill(u64),
    SaveDraft,
    DiscardDraft,
    PromptSave,
    PromptDiscard,
    PromptCancel,

    Name(String),
    Command(String),
    Args(String),
    WorkDir(String),
    BrowseDir,
    DirPicked(Option<PathBuf>),
    RunAtStart(bool),
    Delay(String),
    Times(String),
    Day(usize, bool),
    #[cfg(windows)]
    ShowConsole(bool),

    RightClick(Field),
    #[cfg(windows)]
    ShowCtx,
    #[cfg(not(windows))]
    CtxClose,
    #[cfg(not(windows))]
    CtxCut,
    #[cfg(not(windows))]
    CtxCopy,
    #[cfg(not(windows))]
    CtxPaste,
    #[cfg(not(windows))]
    PasteInto(Field, Option<String>),

    Export,
    Exported(Result<Option<String>, String>),
    Import,
    Imported(Result<Option<Vec<Script>>, String>),
}

fn main() -> iced::Result {
    #[cfg(target_os = "linux")]
    prepare_linux_session();

    let minimized = std::env::args().any(|a| a == "--minimized");

    // Only one manager at a time: if one is running, wake it up and exit.
    // (A second instance started with --minimized, e.g. by autostart, stays silent.)
    let instance = match single::acquire(!minimized) {
        single::Instance::Already => return Ok(()),
        single::Instance::First(guard) => guard,
    };

    #[cfg(target_os = "linux")]
    spawn_tray_thread();

    iced::application("Startup Manager", App::update, App::view)
        .subscription(App::subscription)
        .theme(|_| Theme::Dark)
        .window(window::Settings {
            size: Size::new(1000.0, 660.0),
            min_size: Some(Size::new(MIN_WINDOW.0, MIN_WINDOW.1)),
            exit_on_close_request: false, // close button -> hide to tray
            visible: !minimized,
            icon: window::icon::from_rgba(icon_rgba(), 32, 32).ok(),
            ..Default::default()
        })
        .run_with(move || App::new(minimized, instance))
}

impl App {
    fn new(minimized: bool, instance: single::Guard) -> (Self, Task<Message>) {
        let dir = data_dir();
        let log_dir = dir.join("logs");
        let _ = fs::create_dir_all(&log_dir);
        let config_path = dir.join("config.json");
        let mut config = load_config(&config_path);
        // Old config files stored a fixed style (Bold, Italic, ...): keep it as the variant.
        if config.settings.console_variant.is_empty()
            && config.settings.console_font_style != ConsoleFontStyle::Regular
        {
            config.settings.console_variant = config.settings.console_font_style.to_string();
        }
        // Re-register on every start: repairs the entry after the rename or after moving the exe.
        if config.start_with_windows {
            let _ = set_autostart(true);
        }

        // Windows: tray icon + menu on the main/UI thread (Linux: see spawn_tray_thread).
        #[cfg(windows)]
        let tray = build_tray();

        // Windows: native right-click popup for text fields (Cut / Copy / Paste only).
        #[cfg(windows)]
        let ctx_menu = {
            let menu = Menu::new();
            for (id, label) in [(ID_CUT, "Cut"), (ID_COPY, "Copy"), (ID_PASTE, "Paste")] {
                let _ = menu.append(&MenuItem::with_id(id, label, true, None));
            }
            menu
        };

        let now = Instant::now();
        let pending = config
            .scripts
            .iter()
            .filter(|s| s.run_at_start)
            .map(|s| (s.id, now + Duration::from_secs(s.start_delay_secs)))
            .collect();

        let icon_font = pick_icon_font();

        let mut app = Self {
            selected: config.scripts.first().map(|s| s.id),
            config,
            config_path,
            log_dir,
            draft: None,
            prompt: None,
            confirm_delete: None,
            exe_found: None,
            running: HashMap::new(),
            pending,
            status: HashMap::new(),
            last_minute: None,
            window_id: None,
            notice: None,
            entry_notice: None,
            instance,
            icon_font,
            minimized_start: minimized,
            started: Instant::now(),
            startup_checked: false,
            #[cfg(windows)]
            hwnd: 0,
            #[cfg(windows)]
            _tray: tray,
            #[cfg(windows)]
            ctx_menu,
            consoles: HashMap::new(),
            log_paths: HashMap::new(),
            show_output: false,
            log_view: None,
            settings_open: false,
            win_w: 1000.0,
            dragging: false,
            cursor: Point::ORIGIN,
            font_catalog: None,
            console_alias: None,
            alias_pending: None,
            alias_error: None,
            note_content: text_editor::Content::new(),
            alias_counter: 0,
            #[cfg(not(windows))]
            field_menu: None,
        };
        app.refresh_exe();

        // Windows: load fonts that installers registered outside the standard font folder.
        #[cfg(windows)]
        let fonts_task = Task::perform(async { registered_custom_fonts() }, Message::CustomFonts);
        #[cfg(not(windows))]
        let fonts_task = Task::none();

        (
            app,
            Task::batch([
                window::get_oldest().map(Message::GotWindowId),
                fonts_task,
                Task::perform(
                    async { Arc::new(build_font_catalog()) },
                    Message::CatalogReady,
                ),
            ]),
        )
    }

    // ───────── helpers ─────────

    fn save(&self) {
        if let Ok(json) = serde_json::to_string_pretty(&self.config) {
            let _ = fs::write(&self.config_path, json);
        }
    }

    fn notify(&mut self, msg: impl Into<String>, is_error: bool) {
        self.notice = Some((msg.into(), is_error, Instant::now()));
    }

    fn next_id(&self) -> u64 {
        let a = self.config.scripts.iter().map(|s| s.id).max().unwrap_or(0);
        let b = self.draft.as_ref().map(|d| d.script.id).unwrap_or(0);
        a.max(b) + 1
    }

    /// The script currently shown in the right panel.
    fn shown_script(&self) -> Option<&Script> {
        if let Some(d) = &self.draft {
            return Some(&d.script);
        }
        self.selected
            .and_then(|id| self.config.scripts.iter().find(|s| s.id == id))
    }

    fn refresh_exe(&mut self) {
        self.exe_found = self
            .shown_script()
            .map(|s| s.command.clone())
            .filter(|c| !c.trim().is_empty())
            .map(|c| find_executable(&c));
    }

    fn edit_draft(&mut self, f: impl FnOnce(&mut Script)) {
        if let Some(d) = &mut self.draft {
            f(&mut d.script);
        }
    }

    fn commit_draft(&mut self) -> bool {
        let Some(draft) = self.draft.clone() else {
            return true;
        };
        if draft.script.name.trim().is_empty() {
            self.notify("Name cannot be empty.", true);
            return false;
        }
        let s = draft.script;
        let id = s.id;
        match self.config.scripts.iter_mut().find(|x| x.id == id) {
            Some(existing) => *existing = s,
            None => self.config.scripts.push(s),
        }
        self.draft = None;
        self.selected = Some(id);
        self.save();
        self.entry_notice = Some((id, "Saved.".into(), Instant::now()));
        true
    }

    fn apply_nav(&mut self, nav: Nav) {
        if matches!(nav, Nav::Edit(_) | Nav::Add) {
            self.show_output = false;
        }
        match nav {
            Nav::View(id) => self.selected = Some(id),
            Nav::Edit(id) => {
                if let Some(s) = self.config.scripts.iter().find(|s| s.id == id).cloned() {
                    self.draft = Some(Draft {
                        script: s.clone(),
                        is_new: false,
                        original: Some(s),
                    });
                    self.selected = Some(id);
                }
            }
            Nav::Add => {
                let id = self.next_id();
                self.draft = Some(Draft {
                    script: Script {
                        id,
                        ..Default::default()
                    },
                    is_new: true,
                    original: None,
                });
                self.selected = Some(id);
            }
        }
        // The note editor starts from the note of the entry being edited.
        if matches!(nav, Nav::Edit(_) | Nav::Add) {
            let note = self
                .draft
                .as_ref()
                .map(|d| d.script.note.clone())
                .unwrap_or_default();
            self.note_content = text_editor::Content::with_text(&note);
        }
    }

    fn request_nav(&mut self, nav: Nav) {
        if let Some(d) = &self.draft {
            if let Nav::View(id) = nav {
                if id == d.script.id {
                    return; // already showing this entry
                }
            }
            if d.is_dirty() {
                self.prompt = Some(nav);
                return;
            }
            self.draft = None;
        }
        self.apply_nav(nav);
    }

    fn start_script(&mut self, id: u64) {
        if self.running.contains_key(&id) {
            return;
        }
        let Some(script) = self.config.scripts.iter().find(|s| s.id == id) else {
            return;
        };
        let stamp = Local::now().format("%H:%M:%S");
        let piped = uses_pipes(script);
        let console = self.consoles.entry(id).or_default().clone();
        match launch(script, &self.log_dir, &console) {
            Ok(child) => {
                if piped {
                    self.log_paths.insert(id, log_file_path(script, &self.log_dir));
                }
                self.status
                    .insert(id, format!("Started {stamp} (PID {})", child.id()));
                self.running.insert(id, child);
            }
            Err(e) => {
                let line = format!("\n=== Failed to start at {stamp}: {e} ===\n");
                push_console(&console, &line);
                if piped {
                    append_log(&log_file_path(script, &self.log_dir), &line);
                }
                self.status.insert(id, format!("Failed to start {stamp}: {e}"));
            }
        }
        self.log_view = None;
    }

    fn kill_script(&mut self, id: u64) {
        if let Some(mut child) = self.running.remove(&id) {
            kill_tree(&mut child);
            let stamp = Local::now().format("%H:%M:%S");
            self.status.insert(id, format!("Killed {stamp}"));
            self.finish_output(id, &format!("Killed by user at {stamp}"));
        }
        self.pending.remove(&id);
    }

    /// Writes the closing line of a run into the console and the log file.
    fn finish_output(&mut self, id: u64, msg: &str) {
        if let Some(path) = self.log_paths.remove(&id) {
            let line = format!("\n=== {msg} ===\n");
            append_log(&path, &line);
            if let Some(c) = self.consoles.get(&id) {
                push_console(c, &line);
            }
        }
        if matches!(&self.log_view, Some((lid, _)) if *lid == id) {
            self.log_view = None; // reload from disk
        }
    }

    /// Loads the saved log of the selected entry when the output view needs it.
    fn ensure_log(&mut self) {
        if !self.show_output || self.draft.is_some() {
            return;
        }
        let Some(id) = self.selected else {
            return;
        };
        if self.running.contains_key(&id) {
            return;
        }
        if matches!(&self.log_view, Some((lid, _)) if *lid == id) {
            return;
        }
        let text = find_log(&self.log_dir, id)
            .map(|p| read_log_tail(&p, LOG_TAIL))
            .unwrap_or_default();
        self.log_view = Some((id, text));
    }

    /// Text currently shown in the output view (for Copy).
    fn output_text(&self) -> String {
        let Some(id) = self.selected else {
            return String::new();
        };
        if self.running.contains_key(&id) {
            self.consoles
                .get(&id)
                .and_then(|c| c.lock().ok().map(|b| (*b).clone()))
                .unwrap_or_default()
                .trim_start()
                .to_string()
        } else {
            self.log_view
                .as_ref()
                .filter(|(lid, _)| *lid == id)
                .map(|(_, t)| t.trim_start().to_string())
                .unwrap_or_default()
        }
    }

    fn clamp_left(&self, width: f32) -> f32 {
        let max_left = (self.win_w - 2.0 * PAD - DIVIDER_W - MIN_RIGHT).max(MIN_LEFT);
        width.clamp(MIN_LEFT, max_left)
    }

    /// (family, variant) of the configured console font in the installed-font catalog.
    fn resolve_console(&self) -> Option<(usize, usize)> {
        let catalog = self.font_catalog.as_ref()?;
        let st = &self.config.settings;
        let name = st.console_font.trim();
        if name.is_empty() {
            return None;
        }
        let (family, alias_variant) = catalog.find(name)?;
        Some((
            family,
            catalog.pick_variant(family, &st.console_variant, alias_variant),
        ))
    }

    fn alias_key(&self, variant: &Variant) -> AliasKey {
        variant.id
    }

    fn console_font(&self) -> Font {
        let st = &self.config.settings;

        if let (Some((fi, vi)), Some(catalog)) = (self.resolve_console(), self.font_catalog.as_ref())
        {
            let family = &catalog.families[fi];
            let variant = &family.variants[vi];
            // Exact face through the renamed copy, once it is loaded.
            if let Some((key, alias)) = &self.console_alias {
                if *key == self.alias_key(variant) {
                    return Font {
                        family: iced::font::Family::Name(*alias),
                        ..Font::DEFAULT
                    };
                }
            }
            // Until then: the family with the face's own weight, style and width.
            return Font {
                family: iced::font::Family::Name(intern(&family.name)),
                weight: iced_weight(variant.weight),
                stretch: iced_stretch(variant.width_class),
                style: if variant.oblique {
                    iced::font::Style::Oblique
                } else if variant.italic {
                    iced::font::Style::Italic
                } else {
                    iced::font::Style::Normal
                },
                ..Font::DEFAULT
            };
        }

        // Font not (yet) in the catalog: use the typed name and read bold/italic from the label.
        let label = st.console_variant.to_lowercase();
        let name = st.console_font.trim();
        Font {
            family: if name.is_empty() {
                iced::font::Family::Monospace
            } else {
                iced::font::Family::Name(intern(name))
            },
            weight: if label.contains("bold") {
                iced::font::Weight::Bold
            } else {
                iced::font::Weight::Normal
            },
            style: if label.contains("italic") || label.contains("oblique") {
                iced::font::Style::Italic
            } else {
                iced::font::Style::Normal
            },
            ..Font::DEFAULT
        }
    }

    /// Starts loading a renamed copy of the selected face, so it is drawn exactly.
    fn ensure_console_alias(&mut self) -> Task<Message> {
        let Some(catalog) = self.font_catalog.clone() else {
            return Task::none();
        };
        let Some((fi, vi)) = self.resolve_console() else {
            return Task::none();
        };
        let id = catalog.families[fi].variants[vi].id;
        if self.alias_pending == Some(id)
            || self.console_alias.as_ref().is_some_and(|(k, _)| *k == id)
        {
            return Task::none();
        }
        self.alias_pending = Some(id);
        self.alias_counter += 1;
        let alias = format!("Startup Manager Console {}", self.alias_counter);
        Task::perform(
            async move {
                let result = match catalog
                    .db
                    .with_face_data(id, |data, index| font_with_family_name(data, index, &alias))
                {
                    None => Err("the font file could not be read".to_string()),
                    Some(None) => Err("the font could not be converted (unsupported tables)".to_string()),
                    Some(Some(bytes)) => {
                        if verify_generated_font(&bytes, &alias) {
                            Ok(bytes)
                        } else {
                            Err("the generated copy was rejected by the font parser".to_string())
                        }
                    }
                };
                (id, alias, result)
            },
            |(key, alias, result)| Message::AliasBytes(key, alias, result),
        )
    }

    fn kill_all(&mut self) {
        let ids: Vec<u64> = self.running.keys().copied().collect();
        for id in ids {
            self.kill_script(id);
        }
    }

    fn hide_window(&self) -> Task<Message> {
        match self.window_id {
            Some(id) if TRAY_OK.load(Ordering::SeqCst) => {
                window::change_mode(id, window::Mode::Hidden)
            }
            // No working tray icon: hiding would strand the window, so minimize instead.
            Some(id) => window::minimize(id, true),
            None => Task::none(),
        }
    }

    #[cfg(not(windows))]
    fn field_value(&self, f: Field) -> String {
        if let Field::FontName = f {
            return self.config.settings.console_font.clone();
        }
        let Some(d) = &self.draft else {
            return String::new();
        };
        let s = &d.script;
        match f {
            Field::Name => s.name.clone(),
            Field::Command => s.command.clone(),
            Field::Args => s.args.clone(),
            Field::WorkDir => s.working_dir.clone(),
            Field::Delay => s.start_delay_secs.to_string(),
            Field::Times => s.times.clone(),
            Field::FontName => String::new(),
        }
    }

    fn show_window(&self) -> Task<Message> {
        match self.window_id {
            Some(id) => Task::batch([
                window::change_mode(id, window::Mode::Windowed),
                window::minimize(id, false),
                window::gain_focus(id),
            ]),
            None => Task::none(),
        }
    }

    // ───────── update ─────────

    fn update(&mut self, message: Message) -> Task<Message> {
        let is_tick = matches!(
            message,
            Message::Tick | Message::CursorMoved(_) | Message::DragEnd | Message::Resized(_)
        );
        let mut task = Task::none();

        match message {
            Message::Tick => task = self.on_tick(),
            Message::GotWindowId(id) => {
                self.window_id = id;
                #[cfg(windows)]
                {
                    if let Some(id) = id {
                        task = window::run_with_handle(id, |handle| match handle.as_raw() {
                            raw_window_handle::RawWindowHandle::Win32(h) => h.hwnd.get(),
                            _ => 0isize,
                        })
                        .map(Message::GotHwnd);
                    }
                }
            }
            #[cfg(windows)]
            Message::GotHwnd(h) => {
                self.hwnd = h;
                if h != 0 {
                    // Lets the popup menu deliver its click events for this window.
                    unsafe {
                        self.ctx_menu.attach_menu_subclass_for_hwnd(h);
                    }
                }
            }
            Message::CloseRequested(_) | Message::HideToTray => task = self.hide_window(),
            Message::ShowWindow => task = self.show_window(),
            Message::Quit => {
                self.kill_all();
                return iced::exit();
            }
            Message::ToggleAutostart(on) => match set_autostart(on) {
                Ok(()) => {
                    self.config.start_with_windows = on;
                    self.save();
                }
                Err(e) => self.notify(format!("Autostart: {e}"), true),
            },

            // ── navigation / entries ──
            Message::Add => self.request_nav(Nav::Add),
            Message::OpenSettings => self.settings_open = true,
            Message::CloseSettings => self.settings_open = false,
            Message::FontName(v) => {
                self.config.settings.console_font = v;
                self.config.settings.console_variant.clear(); // a new family: pick its default variant
                self.save();
            }
            Message::FontVariant(v) => {
                self.config.settings.console_variant = v;
                self.save();
            }
            Message::CatalogReady(catalog) => self.font_catalog = Some(catalog),
            Message::AliasBytes(key, alias, result) => match result {
                Ok(bytes) => {
                    task = iced::font::load(bytes)
                        .map(move |_| Message::AliasLoaded(key.clone(), alias.clone()));
                }
                // `alias_pending` stays set, so the same font is not retried in a loop.
                Err(reason) => self.alias_error = Some((key, reason)),
            },
            Message::AliasLoaded(key, alias) => {
                if self.alias_pending.as_ref() == Some(&key) {
                    self.alias_pending = None;
                }
                if self.alias_error.as_ref().is_some_and(|(k, _)| *k == key) {
                    self.alias_error = None;
                }
                self.console_alias = Some((key, intern(&alias)));
            }
            Message::NoteAction(action) => {
                let is_edit = action.is_edit();
                self.note_content.perform(action);
                if is_edit {
                    let note = self.note_content.text().trim_end_matches('\n').to_string();
                    self.edit_draft(|s| s.note = note);
                }
            }
            Message::FontSizeStep(d) => {
                let size = self.config.settings.console_font_size;
                self.config.settings.console_font_size = (size + d).clamp(8.0, 32.0);
                self.save();
            }
            Message::ToggleOutput => self.show_output = !self.show_output,
            Message::CopyOutput => task = iced::clipboard::write(self.output_text()),
            Message::ClearOutput => {
                if let Some(id) = self.selected {
                    if let Some(c) = self.consoles.get(&id) {
                        if let Ok(mut buf) = c.lock() {
                            buf.clear();
                        }
                    }
                }
            }
            Message::StopAll => {
                let n = self.running.len();
                self.pending.clear();
                self.kill_all();
                let msg = if n > 0 {
                    format!("Stopped {n} script(s).")
                } else {
                    String::from("Cancelled pending starts.")
                };
                self.notify(msg, false);
            }
            Message::View(id) => self.request_nav(Nav::View(id)),
            Message::EditBtn(id) => self.request_nav(Nav::Edit(id)),
            Message::SaveDraft => {
                self.commit_draft();
            }
            Message::DiscardDraft => {
                self.draft = None;
                if self
                    .selected
                    .map(|id| !self.config.scripts.iter().any(|s| s.id == id))
                    .unwrap_or(true)
                {
                    self.selected = self.config.scripts.first().map(|s| s.id);
                }
            }
            Message::PromptSave => {
                let nav = self.prompt.take();
                if self.commit_draft() {
                    if let Some(nav) = nav {
                        self.apply_nav(nav);
                    }
                }
            }
            Message::PromptDiscard => {
                self.draft = None;
                if let Some(nav) = self.prompt.take() {
                    self.apply_nav(nav);
                }
            }
            Message::PromptCancel => self.prompt = None,
            Message::AskDelete(id) => self.confirm_delete = Some(id),
            Message::DeleteCancelled => self.confirm_delete = None,
            Message::DeleteConfirmed => {
                if let Some(id) = self.confirm_delete.take() {
                    task = self.update(Message::Delete(id));
                }
            }
            Message::Delete(id) => {
                self.kill_script(id);
                self.config.scripts.retain(|s| s.id != id);
                self.status.remove(&id);
                if self.draft.as_ref().is_some_and(|d| d.script.id == id) {
                    self.draft = None;
                }
                if self.selected == Some(id) {
                    self.selected = self.config.scripts.first().map(|s| s.id);
                }
                self.save();
            }
            Message::Start(id) => {
                self.pending.remove(&id);
                self.start_script(id);
            }
            Message::Kill(id) => self.kill_script(id),

            // ── field edits (draft only) ──
            Message::Name(v) => self.edit_draft(|s| s.name = v),
            Message::Command(v) => self.edit_draft(|s| s.command = v),
            Message::Args(v) => self.edit_draft(|s| s.args = v),
            Message::WorkDir(v) => self.edit_draft(|s| s.working_dir = v),
            Message::BrowseDir => {
                task = Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .pick_folder()
                            .await
                            .map(|h| h.path().to_path_buf())
                    },
                    Message::DirPicked,
                );
            }
            Message::DirPicked(p) => {
                if let Some(p) = p {
                    self.edit_draft(|s| s.working_dir = p.display().to_string());
                }
            }
            Message::RunAtStart(v) => self.edit_draft(|s| s.run_at_start = v),
            Message::Delay(v) => {
                let v = v.trim();
                if v.is_empty() {
                    self.edit_draft(|s| s.start_delay_secs = 0);
                } else if let Ok(n) = v.parse::<u64>() {
                    self.edit_draft(|s| s.start_delay_secs = n);
                }
            }
            Message::Times(v) => self.edit_draft(|s| s.times = v),
            Message::Day(i, v) => self.edit_draft(|s| s.days[i] = v),
            #[cfg(windows)]
            Message::ShowConsole(v) => self.edit_draft(|s| s.show_console = v),

            // ── context menu ──
            #[cfg(windows)]
            Message::RightClick(f) => {
                // Focus the field and select its content, then show the native popup.
                let id = field_id(f);
                task = text_input::focus(id.clone())
                    .chain(text_input::select_all(id))
                    .chain(Task::done(Message::ShowCtx));
            }
            #[cfg(windows)]
            Message::ShowCtx => {
                if self.hwnd != 0 {
                    // Blocks until the popup closes; the click arrives as a MenuEvent.
                    unsafe {
                        self.ctx_menu.show_context_menu_for_hwnd(self.hwnd, None);
                    }
                }
            }

            // Linux: in-app popup. Like on Windows, it acts on the whole field.
            Message::CursorMoved(p) => {
                self.cursor = p;
                if self.dragging {
                    self.config.left_width = self.clamp_left(p.x - PAD);
                }
            }
            #[cfg(windows)]
            Message::CustomFonts(fonts) => {
                task = Task::batch(fonts.into_iter().map(|bytes| {
                    iced::font::load(bytes).map(|_| Message::FontLoaded)
                }));
            }
            #[cfg(windows)]
            Message::FontLoaded => {}
            Message::DragStart => self.dragging = true,
            Message::DragEnd => {
                if self.dragging {
                    self.dragging = false;
                    self.save();
                }
            }
            Message::Resized(size) => {
                if size.width > 0.0 {
                    self.win_w = size.width;
                }
            }
            #[cfg(not(windows))]
            Message::RightClick(f) => self.field_menu = Some((f, self.cursor)),
            #[cfg(not(windows))]
            Message::CtxClose => self.field_menu = None,
            #[cfg(not(windows))]
            Message::CtxCopy => {
                if let Some((f, _)) = self.field_menu.take() {
                    task = iced::clipboard::write(self.field_value(f));
                }
            }
            #[cfg(not(windows))]
            Message::CtxCut => {
                if let Some((f, _)) = self.field_menu.take() {
                    let value = self.field_value(f);
                    task = Task::batch([
                        iced::clipboard::write(value),
                        self.update(field_message(f, String::new())),
                    ]);
                }
            }
            #[cfg(not(windows))]
            Message::CtxPaste => {
                if let Some((f, _)) = self.field_menu.take() {
                    task = iced::clipboard::read().map(move |t| Message::PasteInto(f, t));
                }
            }
            #[cfg(not(windows))]
            Message::PasteInto(f, pasted) => {
                if let Some(t) = pasted {
                    task = self.update(field_message(f, t.replace(['\r', '\n'], "")));
                }
            }

            // ── import / export ──
            Message::Export => {
                let payload = ExportFile {
                    app: APP_NAME.into(),
                    version: 1,
                    scripts: self.config.scripts.clone(),
                };
                match serde_json::to_string_pretty(&payload) {
                    Ok(json) => {
                        let name = format!(
                            "Startup-Manager_{}.json",
                            Local::now().format("%Y_%m_%d_%H_%M_%S")
                        );
                        task = Task::perform(export_dialog(name, json), Message::Exported);
                    }
                    Err(e) => self.notify(format!("Export failed: {e}"), true),
                }
            }
            Message::Exported(res) => match res {
                Ok(Some(name)) => self.notify(format!("Exported to {name}"), false),
                Ok(None) => {}
                Err(e) => self.notify(format!("Export failed: {e}"), true),
            },
            Message::Import => task = Task::perform(import_dialog(), Message::Imported),
            Message::Imported(res) => match res {
                Ok(Some(list)) => {
                    let count = list.len();
                    let mut id = self.next_id();
                    for mut s in list {
                        s.id = id;
                        id += 1;
                        self.config.scripts.push(s);
                    }
                    self.save();
                    self.notify(format!("Imported {count} script(s)."), false);
                }
                Ok(None) => {}
                Err(e) => self.notify(format!("Import failed: {e}"), true),
            },
        }

        if !is_tick {
            self.refresh_exe();
        }
        self.ensure_log();
        if !is_tick {
            let alias_task = self.ensure_console_alias();
            task = Task::batch([task, alias_task]);
        }
        task
    }

    fn on_tick(&mut self) -> Task<Message> {
        let mut task = Task::none();

        // 0. Expire notices.
        if let Some((_, _, t)) = &self.notice {
            if t.elapsed() > Duration::from_secs(8) {
                self.notice = None;
            }
        }

        if let Some((_, _, t)) = &self.entry_notice {
            if t.elapsed() > Duration::from_secs(4) {
                self.entry_notice = None;
            }
        }

        // Another instance was launched: bring this window to the front.
        if self.instance.poll() {
            task = Task::batch([task, self.show_window()]);
        }

        // Started hidden (autostart) but no tray icon appeared: show the window.
        if !self.startup_checked && self.started.elapsed() > Duration::from_secs(5) {
            self.startup_checked = true;
            if self.minimized_start && !TRAY_OK.load(Ordering::SeqCst) {
                task = Task::batch([task, self.show_window()]);
            }
        }

        // 1. Tray + context-menu events.
        #[cfg(windows)]
        {
            while let Ok(ev) = MenuEvent::receiver().try_recv() {
                match ev.id.0.as_str() {
                    ID_SHOW => task = Task::batch([task, self.show_window()]),
                    ID_QUIT => {
                        self.kill_all();
                        return iced::exit();
                    }
                    ID_CUT => send_ctrl_combo(b'X' as u16),
                    ID_COPY => send_ctrl_combo(b'C' as u16),
                    ID_PASTE => send_ctrl_combo(b'V' as u16),
                    _ => {}
                }
            }
            while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = ev
                {
                    task = Task::batch([task, self.show_window()]);
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            let cmds: Vec<TrayCmd> = match TRAY_CMDS.lock() {
                Ok(mut queue) => queue.drain(..).collect(),
                Err(_) => Vec::new(),
            };
            for cmd in cmds {
                match cmd {
                    TrayCmd::Show => task = Task::batch([task, self.show_window()]),
                    TrayCmd::Quit => {
                        self.kill_all();
                        return iced::exit();
                    }
                }
            }
        }

        // 2. Reap finished processes.
        let mut finished = Vec::new();
        for (id, child) in self.running.iter_mut() {
            let stamp = Local::now().format("%H:%M:%S");
            match child.try_wait() {
                Ok(Some(st)) => finished.push((*id, format!("Exited at {stamp} ({st})"))),
                Ok(None) => {}
                Err(e) => finished.push((*id, format!("Lost track of process: {e}"))),
            }
        }
        for (id, msg) in finished {
            self.running.remove(&id);
            self.finish_output(id, &msg);
            self.status.insert(id, msg);
        }

        // 3. Delayed startup launches.
        let now_i = Instant::now();
        let ready: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, t)| **t <= now_i)
            .map(|(id, _)| *id)
            .collect();
        for id in ready {
            self.pending.remove(&id);
            self.start_script(id);
        }

        // 4. Time-of-day schedule (evaluated once per minute, uses saved config).
        let now = Local::now();
        let key = (now.year(), now.ordinal(), now.hour(), now.minute());
        if self.last_minute != Some(key) {
            self.last_minute = Some(key);
            let wd = now.weekday().num_days_from_monday() as usize;
            let due: Vec<u64> = self
                .config
                .scripts
                .iter()
                .filter(|s| {
                    s.days[wd] && s.parsed_times().contains(&(now.hour(), now.minute()))
                })
                .map(|s| s.id)
                .collect();
            for id in due {
                self.start_script(id);
            }
        }

        task
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![
            iced::time::every(Duration::from_millis(100)).map(|_| Message::Tick),
            window::close_requests().map(Message::CloseRequested),
        ];
        // Cursor position (divider drag, Linux context menu) and left-button release.
        subs.push(iced::event::listen_with(|event, _status, _id| match event {
            iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                Some(Message::CursorMoved(position))
            }
            iced::Event::Mouse(iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left)) => {
                Some(Message::DragEnd)
            }
            _ => None,
        }));
        subs.push(window::resize_events().map(|(_id, size)| Message::Resized(size)));
        Subscription::batch(subs)
    }

    // ───────── view ─────────

    fn glyph<'a>(&self, glyph: Glyph) -> iced::widget::Text<'a> {
        #[cfg(windows)]
        let ch = match glyph {
            Glyph::Edit => '\u{E70F}',
            Glyph::View => '\u{E7B3}',
            Glyph::Clock => '\u{E916}',
            Glyph::Settings => '\u{E713}',
        };
        #[cfg(not(windows))]
        let ch = match glyph {
            Glyph::Edit => '✎',
            Glyph::View => '◉',
            Glyph::Clock => '◷',
            Glyph::Settings => '⚙',
        };
        text(ch.to_string()).font(self.icon_font)
    }

    fn view(&self) -> Element<'_, Message> {
        let narrow = self.win_w < 780.0;

        // ── header: title, [+] [settings], notices, action buttons ──
        let add_btn = tooltip(
            button(text("+").size(18))
                .padding([2, 12])
                .on_press(Message::Add),
            tip("Add a new entry"),
            tooltip::Position::Bottom,
        );
        let settings_btn = tooltip(
            button(self.glyph(Glyph::Settings))
                .padding([5, 10])
                .style(button::secondary)
                .on_press(Message::OpenSettings),
            tip("Settings"),
            tooltip::Position::Bottom,
        );
        let title_group = row![text(APP_TITLE).size(24), add_btn, settings_btn]
            .spacing(10)
            .align_y(Alignment::Center);

        // Global notices live in the header, so showing one never shifts the layout.
        let notice_el: Element<Message> = match &self.notice {
            Some((msg, is_err, _)) => container(
                text(msg.as_str())
                    .size(13)
                    .color(if *is_err { RED } else { GREEN }),
            )
            .padding(Padding {
                left: 14.0,
                ..Padding::ZERO
            })
            .width(Length::Fill)
            .into(),
            None => horizontal_space().into(),
        };

        let actions = row![
            button("Stop all")
                .style(button::danger)
                .on_press_maybe(
                    (!self.running.is_empty() || !self.pending.is_empty())
                        .then_some(Message::StopAll)
                ),
            button("Import").on_press(Message::Import),
            button("Export").on_press(Message::Export),
            button("Hide to tray").on_press(Message::HideToTray),
            button("Quit").style(button::danger).on_press(Message::Quit),
        ]
        .spacing(8);

        // Narrow windows: the action buttons move to their own row.
        let header: Element<Message> = if narrow {
            column![
                row![title_group, notice_el].align_y(Alignment::Center),
                row![horizontal_space(), actions],
            ]
            .spacing(8)
            .into()
        } else {
            row![title_group, notice_el, actions]
                .align_y(Alignment::Center)
                .into()
        };

        // ── left: list of entries ──
        let mut list = column![].spacing(8);
        if let Some(d) = &self.draft {
            if d.is_new {
                list = list.push(self.script_card(&d.script));
            }
        }
        for s in &self.config.scripts {
            let shown = match &self.draft {
                Some(d) if d.script.id == s.id => &d.script,
                _ => s,
            };
            list = list.push(self.script_card(shown));
        }
        let scroll_pad = Padding {
            right: 14.0,
            ..Padding::ZERO
        };
        let left = scrollable(container(list).padding(scroll_pad))
            .height(Length::Fill)
            .width(Length::Fixed(self.clamp_left(self.config.left_width)));

        // ── right: details / editor / console / saved log ──
        let editing = self.draft.is_some();
        let shown = self.shown_script();
        let output_mode = self.show_output && !editing && shown.is_some();

        let right_inner: Element<Message> = match shown {
            None => text("Select an entry, or press the + button.").into(),
            Some(s) => {
                let running = self.running.contains_key(&s.id);
                let title = if editing {
                    if self.draft.as_ref().is_some_and(|d| d.is_new) {
                        "New script"
                    } else {
                        "Edit script"
                    }
                } else if output_mode {
                    if running {
                        "Console"
                    } else {
                        "Saved log"
                    }
                } else {
                    "Script details (read-only)"
                };
                let toggle: Element<Message> = if editing {
                    horizontal_space().into()
                } else {
                    button(if output_mode {
                        "Show details"
                    } else if running {
                        "Show console"
                    } else {
                        "Show logs"
                    })
                    .style(button::secondary)
                    .padding([3, 10])
                    .on_press(Message::ToggleOutput)
                    .into()
                };
                let panel_header = row![text(title).size(20), horizontal_space(), toggle]
                    .align_y(Alignment::Center);
                let body: Element<Message> = if output_mode {
                    self.output_view(s)
                } else {
                    scrollable(
                        container(self.editor(s, editing))
                            .padding(scroll_pad)
                            .width(Length::Fill),
                    )
                    .height(Length::Fill)
                    .into()
                };
                column![panel_header, body]
                    .spacing(8)
                    .height(Length::Fill)
                    .into()
            }
        };
        let right = container(right_inner)
            .padding(10)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(container::bordered_box);

        let body = row![left, self.divider(), right].height(Length::Fill);
        let page = column![header, body].spacing(10).padding(PAD);

        // ── dialogs / popups on top ──
        let mut layered: Element<Message> = page.into();
        if self.prompt.is_some() {
            layered = stack![layered, self.prompt_view()].into();
        } else if self.confirm_delete.is_some() {
            layered = stack![layered, self.delete_view()].into();
        } else if self.settings_open {
            layered = stack![layered, self.settings_view()].into();
        }
        #[cfg(not(windows))]
        {
            if let Some((_, pos)) = self.field_menu {
                layered = stack![layered, field_menu_view(pos)].into();
            }
        }
        layered
    }

    /// Draggable bar between the entry list and the details panel.
    fn divider(&self) -> Element<'_, Message> {
        let active = self.dragging;
        let bar = container(horizontal_space())
            .width(4)
            .height(Length::Fill)
            .style(move |_t: &Theme| container::Style {
                background: Some(Background::Color(if active {
                    Color::from_rgb(0.30, 0.50, 0.95)
                } else {
                    Color::from_rgb(0.32, 0.32, 0.36)
                })),
                border: Border {
                    radius: 2.0.into(),
                    ..Border::default()
                },
                ..container::Style::default()
            });
        mouse_area(
            container(bar)
                .center_x(Length::Fixed(DIVIDER_W))
                .height(Length::Fill),
        )
        .on_press(Message::DragStart)
        .interaction(iced::mouse::Interaction::ResizingHorizontally)
        .into()
    }

    /// Live console (running) or saved log (stopped) of the entry.
    fn output_view<'a>(&'a self, s: &'a Script) -> Element<'a, Message> {
        let running = self.running.contains_key(&s.id);
        let mut can_clear = false;

        let (caption, content): (&str, String) = if running {
            if self.log_paths.contains_key(&s.id) {
                can_clear = true;
                let live = self
                    .consoles
                    .get(&s.id)
                    .and_then(|c| c.lock().ok().map(|b| (*b).clone()))
                    .unwrap_or_default();
                (
                    "Live output (stdout + stderr). The full output is also written to the log file.",
                    live,
                )
            } else {
                (
                    "This entry runs in its own console window, so its output is not captured here.",
                    String::new(),
                )
            }
        } else {
            let saved = match &self.log_view {
                Some((id, text)) if *id == s.id => text.clone(),
                _ => String::new(),
            };
            ("Saved log (most recent output of the log file).", saved)
        };

        let shown = if content.trim().is_empty() {
            String::from("(no output yet)")
        } else {
            tail_lines(content.trim_start(), VIEW_LINES)
        };

        let mut toolbar = row![
            text(caption).size(12).color(GRAY),
            horizontal_space(),
            button("Copy")
                .style(button::secondary)
                .padding([2, 8])
                .on_press(Message::CopyOutput),
        ]
        .spacing(6)
        .align_y(Alignment::Center);
        if can_clear {
            toolbar = toolbar.push(
                button("Clear")
                    .style(button::secondary)
                    .padding([2, 8])
                    .on_press(Message::ClearOutput),
            );
        }

        let st = &self.config.settings;
        let screen = container(
            scrollable(
                container(
                    text(shown)
                        .font(self.console_font())
                        .size(st.console_font_size),
                )
                .padding(8)
                .width(Length::Fill),
            )
            .anchor_bottom()
            .width(Length::Fill)
            .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .style(|_t: &Theme| container::Style {
            background: Some(Background::Color(Color::from_rgb(0.07, 0.07, 0.08))),
            text_color: Some(Color::from_rgb(0.86, 0.86, 0.86)),
            border: Border {
                color: Color::from_rgb(0.25, 0.25, 0.28),
                width: 1.0,
                radius: 4.0.into(),
            },
            ..container::Style::default()
        });

        column![toolbar, screen]
            .spacing(6)
            .height(Length::Fill)
            .into()
    }

    fn settings_view(&self) -> Element<'_, Message> {
        let st = &self.config.settings;

        let size_row = row![
            button("−")
                .padding([2, 12])
                .on_press_maybe((st.console_font_size > 8.0).then_some(Message::FontSizeStep(-1.0))),
            text(format!("{:.0} pt", st.console_font_size)).width(60),
            button("+")
                .padding([2, 12])
                .on_press_maybe((st.console_font_size < 32.0).then_some(Message::FontSizeStep(1.0))),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let preview = container(
            text("The quick brown fox 0123456789 {}[]")
                .font(self.console_font())
                .size(st.console_font_size),
        )
        .padding(8)
        .width(Length::Fill)
        .style(|_t: &Theme| container::Style {
            background: Some(Background::Color(Color::from_rgb(0.07, 0.07, 0.08))),
            text_color: Some(Color::from_rgb(0.86, 0.86, 0.86)),
            border: Border {
                color: Color::from_rgb(0.25, 0.25, 0.28),
                width: 1.0,
                radius: 4.0.into(),
            },
            ..container::Style::default()
        });

        // Installed-font lookup: what the typed name resolves to, and its real variants.
        let name = st.console_font.trim();
        let (status, status_color): (String, Color) = match (name.is_empty(), self.font_catalog.as_ref()) {
            (true, _) => ("Using the system monospace font.".into(), GRAY),
            (false, None) => ("Scanning installed fonts…".into(), GRAY),
            (false, Some(catalog)) => match catalog.find(name) {
                Some((fi, alias_variant)) => {
                    let family = &catalog.families[fi];
                    let matched = alias_variant
                        .map(|vi| format!("; \"{name}\" is the variant {}", family.variants[vi].label))
                        .unwrap_or_default();
                    (
                        format!(
                            "Found: {} ({} variant(s) installed{matched})",
                            family.name,
                            family.variants.len()
                        ),
                        GREEN,
                    )
                }
                None => ("Not found among the installed fonts.".into(), RED),
            },
        };
        let (variant_options, variant_selected): (Vec<String>, Option<String>) =
            match (self.resolve_console(), self.font_catalog.as_ref()) {
                (Some((fi, vi)), Some(catalog)) => {
                    let family = &catalog.families[fi];
                    (
                        family.variants.iter().map(|v| v.display()).collect(),
                        Some(family.variants[vi].display()),
                    )
                }
                _ => (
                    ["Regular", "Bold", "Italic", "Bold Italic"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    Some(if st.console_variant.is_empty() {
                        "Regular".to_string()
                    } else {
                        st.console_variant.clone()
                    }),
                ),
            };
        let alias_note: Element<Message> =
            match (self.resolve_console(), self.font_catalog.as_ref(), &self.alias_error) {
                (Some((fi, vi)), Some(catalog), Some((key, reason)))
                    if *key == self.alias_key(&catalog.families[fi].variants[vi]) =>
                {
                    text(format!(
                        "Could not prepare this font: {reason}. Its family name is used instead, which the text engine may not match."
                    ))
                    .size(12)
                    .color(RED)
                    .into()
                }
                _ => column![].into(),
            };
        let variant_hint: Element<Message> =
            text("Use a family (\"Cascadia Code\") or a style name (\"Cascadia Code SemiLight\").")
                .size(12)
                .color(GRAY)
                .into();

        let content = column![
            text("Settings").size(22),
            checkbox(AUTOSTART_LABEL, self.config.start_with_windows)
                .on_toggle(Message::ToggleAutostart),
            text("Console and log viewer font").size(16),
            field(
                "Font name",
                tinput(
                    Field::FontName,
                    "Default monospace font",
                    &st.console_font,
                    true,
                    Message::FontName
                )
            ),
            text(status).size(12).color(status_color),
            alias_note,
            field(
                "Variant",
                pick_list(variant_options, variant_selected, Message::FontVariant)
            ),
            variant_hint,
            field("Size", size_row),
            preview,
            row![
                horizontal_space(),
                button("Close").on_press(Message::CloseSettings)
            ],
        ]
        .spacing(12);

        let dialog = container(scrollable(container(content).padding(Padding {
            right: 12.0,
            ..Padding::ZERO
        })))
        .padding(20)
        .width(500)
        .style(container::rounded_box);

        modal(dialog.into())
    }

    fn prompt_view(&self) -> Element<'_, Message> {
        let name = self
            .draft
            .as_ref()
            .map(|d| d.script.name.as_str())
            .unwrap_or("This entry");
        let dialog = container(
            column![
                text("Unsaved changes").size(20),
                text(format!("“{name}” has changes that are not saved.")),
                row![
                    button("Save")
                        .style(button::success)
                        .on_press(Message::PromptSave),
                    button("Discard")
                        .style(button::danger)
                        .on_press(Message::PromptDiscard),
                    button("Cancel")
                        .style(button::secondary)
                        .on_press(Message::PromptCancel),
                ]
                .spacing(8),
            ]
            .spacing(14),
        )
        .padding(20)
        .width(440)
        .style(container::rounded_box);

        modal(dialog.into())
    }

    fn delete_view(&self) -> Element<'_, Message> {
        let id = self.confirm_delete.unwrap_or(0);
        let name = self
            .config
            .scripts
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.name.as_str())
            .unwrap_or("this entry");
        let running_note = if self.running.contains_key(&id) {
            "It is currently running and will be stopped. "
        } else {
            ""
        };
        let dialog = container(
            column![
                text("Delete script?").size(20),
                text(format!(
                    "“{name}” will be permanently removed. {running_note}This cannot be undone."
                )),
                row![
                    button("Delete")
                        .style(button::danger)
                        .on_press(Message::DeleteConfirmed),
                    button("Cancel")
                        .style(button::secondary)
                        .on_press(Message::DeleteCancelled),
                ]
                .spacing(8),
            ]
            .spacing(14),
        )
        .padding(20)
        .width(440)
        .style(container::rounded_box);

        modal(dialog.into())
    }

    fn script_card<'a>(&'a self, s: &'a Script) -> Element<'a, Message> {
        let running = self.running.contains_key(&s.id);
        let editing = self.draft.as_ref().is_some_and(|d| d.script.id == s.id);
        let unsaved = editing && self.draft.as_ref().is_some_and(|d| d.is_new);
        let viewing = self.selected == Some(s.id) && !editing;

        let (bg_normal, bg_edit, border_col) = if s.run_at_start {
            STARTUP_ON
        } else {
            STARTUP_OFF
        };
        let bg = if editing { bg_edit } else { bg_normal };
        let border_w = if editing || viewing { 2.5 } else { 1.0 };

        let marker: Element<Message> = if editing {
            self.glyph(Glyph::Edit).into()
        } else if viewing {
            self.glyph(Glyph::View).into()
        } else {
            text("").into()
        };

        let state: Element<Message> = if unsaved {
            text("unsaved").color(ORANGE).into()
        } else if running {
            text("● Running").color(GREEN).into()
        } else if let Some(t) = self.pending.get(&s.id) {
            let left = t.saturating_duration_since(Instant::now()).as_secs();
            row![self.glyph(Glyph::Clock), text(format!(" starts in {left}s"))].into()
        } else {
            text("○ Stopped").color(GRAY).into()
        };

        let status = self.status.get(&s.id).map(String::as_str).unwrap_or("");
        let entry_note = self
            .entry_notice
            .as_ref()
            .filter(|(id, _, _)| *id == s.id)
            .map(|(_, m, _)| m.as_str())
            .unwrap_or("");

        let delete_msg = if unsaved {
            Message::DiscardDraft
        } else {
            Message::AskDelete(s.id)
        };

        // One button: Start when stopped, Kill when running.
        let action: Element<Message> = if running {
            button("Kill")
                .style(button::danger)
                .width(64)
                .on_press(Message::Kill(s.id))
                .into()
        } else {
            button("Start")
                .style(button::success)
                .width(64)
                .on_press_maybe((!unsaved).then_some(Message::Start(s.id)))
                .into()
        };

        let content = column![
            row![
                container(marker).width(26),
                text(&s.name).size(18),
                horizontal_space(),
                state
            ]
            .align_y(Alignment::Center),
            row![
                text(s.summary()).size(12),
                horizontal_space(),
                text(entry_note).size(12).color(GREEN),
            ]
            .align_y(Alignment::Center),
            text(status).size(12).color(GRAY),
            row![
                action,
                button("Edit")
                    .style(button::secondary)
                    .on_press_maybe((!editing).then_some(Message::EditBtn(s.id))),
                horizontal_space(),
                button(if unsaved { "Discard" } else { "Delete" })
                    .style(button::secondary)
                    .on_press(delete_msg),
            ]
            .spacing(6),
        ]
        .spacing(6);

        let card = container(content)
            .padding(10)
            .width(Length::Fill)
            .style(move |_t: &Theme| container::Style {
                background: Some(Background::Color(bg)),
                border: Border {
                    color: border_col,
                    width: border_w,
                    radius: 6.0.into(),
                },
                ..container::Style::default()
            });

        // Clicking the card body (not its buttons) shows the entry read-only.
        mouse_area(card)
            .on_press(Message::View(s.id))
            .interaction(iced::mouse::Interaction::Pointer)
            .into()
    }

    fn editor<'a>(&'a self, s: &'a Script, editable: bool) -> Element<'a, Message> {
        // Name (+ Save / Discard while editing)
        let name_input = tinput(Field::Name, "My nightly job", &s.name, editable, Message::Name);
        let name_row: Element<Message> = if editable {
            row![
                name_input,
                button("Save")
                    .style(button::success)
                    .on_press(Message::SaveDraft),
                button("Discard")
                    .style(button::secondary)
                    .on_press(Message::DiscardDraft),
            ]
            .spacing(6)
            .into()
        } else {
            name_input
        };

        // Command label reflects whether the executable was found in PATH.
        let cmd_label: Element<Message> = match self.exe_found {
            Some(true) => row![
                text("Command (").size(13),
                text("found").size(13).color(GREEN),
                text(")").size(13),
            ]
            .into(),
            Some(false) => row![
                text("Command (").size(13),
                text("not found").size(13).color(RED),
                text(")").size(13),
            ]
            .into(),
            None => text("Command (executable)").size(13).into(),
        };

        let workdir_row: Element<Message> = {
            let input = tinput(Field::WorkDir, PH_DIR, &s.working_dir, editable, Message::WorkDir);
            if editable {
                row![input, button("Browse…").on_press(Message::BrowseDir)]
                    .spacing(6)
                    .into()
            } else {
                input
            }
        };

        let days = DAY_NAMES
            .iter()
            .enumerate()
            .fold(row![].spacing(10), |r, (i, n)| {
                r.push(
                    checkbox(*n, s.days[i])
                        .on_toggle_maybe(editable.then_some(move |b| Message::Day(i, b))),
                )
            });

        let times_hint = if s.has_invalid_times() {
            "⚠ Some entries are not valid HH:MM (24h) and will be ignored"
        } else {
            "Comma separated, 24h local time, e.g. 08:30, 17:00"
        };

        // Note: multi-line editor while editing, plain text otherwise.
        let note_el: Element<Message> = if editable {
            text_editor(&self.note_content)
                .placeholder("Notes about this entry…")
                .on_action(Message::NoteAction)
                .height(110)
                .into()
        } else {
            let empty = s.note.trim().is_empty();
            container(
                text(if empty { "(no note)" } else { s.note.as_str() })
                    .size(14)
                    .color(if empty {
                        GRAY
                    } else {
                        Color::from_rgb(0.85, 0.85, 0.85)
                    }),
            )
            .padding(8)
            .width(Length::Fill)
            .style(container::bordered_box)
            .into()
        };

        // Windows can give a script its own console window; Linux always logs to a file.
        #[cfg(windows)]
        let console_opt: Element<Message> = checkbox(
            "Open in its own console window (otherwise output appears in the built-in console)",
            s.show_console,
        )
        .on_toggle_maybe(editable.then_some(Message::ShowConsole))
        .into();
        #[cfg(not(windows))]
        let console_opt: Element<Message> =
            text("Output appears in the built-in console and is saved to the log file below.")
                .size(12)
                .into();

        column![
            field("Name", name_row),
            field("Note", note_el),
            field_el(
                cmd_label,
                tinput(
                    Field::Command,
                    PH_COMMAND,
                    &s.command,
                    editable,
                    Message::Command
                )
            ),
            field(
                "Arguments",
                tinput(
                    Field::Args,
                    PH_ARGS,
                    &s.args,
                    editable,
                    Message::Args
                )
            ),
            field("Start in (working directory)", workdir_row),
            console_opt,
            text("Triggers").size(20),
            checkbox("Launch when the manager starts", s.run_at_start)
                .on_toggle_maybe(editable.then_some(Message::RunAtStart)),
            field(
                "Startup delay (seconds)",
                tinput(
                    Field::Delay,
                    "0",
                    &s.start_delay_secs.to_string(),
                    editable,
                    Message::Delay
                )
            ),
            field(
                "Launch at specific times",
                column![
                    tinput(Field::Times, "08:30, 17:00", &s.times, editable, Message::Times),
                    text(times_hint).size(12),
                ]
                .spacing(4)
            ),
            field("On these days", days),
            text(format!("Logs: {}", self.log_dir.display())).size(12),
        ]
        .spacing(10)
        .into()
    }
}

/// Text input that is read-only when `editable` is false. Editable inputs get a
/// right-click handler that opens the Cut / Copy / Paste menu.
fn tinput<'a>(
    f: Field,
    placeholder: &str,
    value: &str,
    editable: bool,
    on_input: fn(String) -> Message,
) -> Element<'a, Message> {
    let input = text_input(placeholder, value)
        .id(field_id(f))
        .on_input_maybe(editable.then_some(on_input));
    if editable {
        mouse_area(input)
            .on_right_press(Message::RightClick(f))
            .into()
    } else {
        input.into()
    }
}

fn field<'a>(label: &'a str, input: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    field_el(text(label).size(13), input)
}

fn field_el<'a>(
    label: impl Into<Element<'a, Message>>,
    input: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    column![label.into(), input.into()].spacing(4).into()
}

/// Dims the window and blocks clicks to everything behind the dialog.
fn modal<'a>(dialog: Element<'a, Message>) -> Element<'a, Message> {
    opaque(
        container(dialog)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(|_t: &Theme| container::Style {
                background: Some(Background::Color(Color {
                    a: 0.6,
                    ..Color::BLACK
                })),
                ..container::Style::default()
            }),
    )
    .into()
}

/// Linux: maps a field + new value to the message that edits it.
#[cfg(not(windows))]
fn field_message(f: Field, v: String) -> Message {
    match f {
        Field::Name => Message::Name(v),
        Field::Command => Message::Command(v),
        Field::Args => Message::Args(v),
        Field::WorkDir => Message::WorkDir(v),
        Field::Delay => Message::Delay(v),
        Field::Times => Message::Times(v),
        Field::FontName => Message::FontName(v),
    }
}

/// Linux: the Cut / Copy / Paste popup, drawn at the cursor position.
#[cfg(not(windows))]
fn field_menu_view<'a>(pos: Point) -> Element<'a, Message> {
    let menu = container(
        column![
            button("Cut")
                .style(button::secondary)
                .width(110)
                .on_press(Message::CtxCut),
            button("Copy")
                .style(button::secondary)
                .width(110)
                .on_press(Message::CtxCopy),
            button("Paste")
                .style(button::secondary)
                .width(110)
                .on_press(Message::CtxPaste),
        ]
        .spacing(2),
    )
    .padding(4)
    .style(container::bordered_box);

    // Full-window layer: clicking anywhere outside the menu closes it.
    opaque(
        mouse_area(
            container(menu)
                .padding(Padding {
                    top: pos.y,
                    left: pos.x,
                    ..Padding::ZERO
                })
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .on_press(Message::CtxClose)
        .on_right_press(Message::CtxClose),
    )
    .into()
}

fn tip<'a>(label: &'a str) -> Element<'a, Message> {
    container(text(label).size(13))
        .padding(6)
        .style(container::rounded_box)
        .into()
}
