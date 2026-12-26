# Startup Manager (Rust + Iced)

## The Code

- [x] Vibe coded

- [ ] Vibe coded and manually modified

- AI model
    
    - [ ] ChatGPT
    - [x] Claude
    - [ ] Gemini
    - [ ] Qwen
    - [ ] Deepseek

- [ ] Hand typed

- [x] Tested and verified

Runs scripts at manager start (with optional delay) or at specific times, lives in the
system tray, and gives every script a Kill button.

## Build

```powershell
cargo run                # debug
cargo build --release    # target\release\script-manager.exe
```

## Usage

- **+** (next to the title) adds an entry, **gear** opens Settings. Nothing is saved until you press
  **Save** next to the Name field.
- Click an entry to see its details (read-only). **Show console** (running) / **Show logs** (stopped)
  at the top right of the panel switches to the output view; **Show details** switches back.
- The **Start / Kill** button on each card is one button: Start while stopped, Kill while running.
- Drag the bar between the list and the details to resize both sides (the position is remembered).
- Minimum window size is 550x300; below about 780 px wide the action buttons move to a second row.

| Field | Example |
|---|---|
| Command | `py`, `pwsh`, `cmd`, `python3`, `bash`, `node` |
| Arguments | `-u "C:\scripts\job.py" --flag` (typed exactly like a terminal) |
| Start in | `C:\scripts` |

- Windows: for `.bat` files use command `cmd`, arguments `/c nothing.bat`; for PowerShell use `pwsh`
  with `-NoProfile -File "C:\x\a.ps1"`.
- The console shows stdout and stderr (not interactive). ANSI colour codes are stripped. Python output
  is unbuffered automatically (`PYTHONUNBUFFERED=1`).
- Everything a script prints is also appended to `<config>/logs/<id>_<name>.log`, with
  `=== Started ... ===` / `=== Exited ... ===` lines. The viewer shows the last ~100 KB.
- Windows only: "Open in its own console window" gives an entry a real console; its output is then
  not captured by the built-in console.

- Each entry has a free-text **Note** (multi-line while editing, shown read-only in the details);
  it is saved with the entry and included in Export / Import.

## Settings

- Start with Windows (Linux: Start at login)
- Console and log viewer font: family name (empty = system monospace), **variant** and size.
  - The Variant list shows the variants that are really installed for that family (for example
    ExtraLight, Light, SemiLight, Regular, SemiBold, Bold and their italics).
  - You can type a family ("Cascadia Code") or a Windows-style name ("Cascadia Code SemiLight");
    the status line under the field shows what it was matched to.
  - The exact installed face is used, so weights such as SemiLight (350) work, which Iced's own
    weight setting cannot express.
  - Variable fonts are not supported specially: such a font is treated like any other and drawn
    with its default instance.
  - On Windows, fonts registered in the registry with a path outside the Windows font folder
    (typical for installer-based fonts) are loaded at startup too.

## Files

| | Windows | Linux |
|---|---|---|
| Config | `%APPDATA%\StartupManager\config.json` | `~/.config/StartupManager/config.json` |
| Logs | `...\StartupManager\logs\` | `~/.config/StartupManager/logs/` |

The first start after the rename moves an existing `ScriptManager` folder to `StartupManager`
and replaces the old autostart entry.

## Linux notes

Only the Rust toolchain and its linker (`cc`) are needed to build. At runtime: a GPU driver
(Vulkan/OpenGL), X11 or Wayland, and `xdg-desktop-portal` for the Import/Export dialogs.

| Area | Linux behaviour |
|---|---|
| Arguments | Shell-style quoting; no `$VAR` or `~` expansion (no shell involved) |
| Executable check | An executable file named `<cmd>` in a PATH directory |
| Kill | SIGKILL to the script's whole process group |
| Start at login | `~/.config/autostart/startup-manager.desktop` |
| Single instance | Unix socket in `$XDG_RUNTIME_DIR`; starting again shows the running window |
| Right-click menu | In-app Cut / Copy / Paste popup (acts on the whole field) |
| Tray | Pure-Rust StatusNotifierItem (`ksni`); GNOME needs the AppIndicator extension |

Wayland: winit cannot hide windows there, so the manager runs through XWayland (scripts still get
your original environment). `SCRIPT_MANAGER_WAYLAND=1` opts out (hide to tray then won't work).
If no tray icon exists, "Hide to tray" minimizes instead and a `--minimized` autostart launch shows the
window after 5 seconds.
