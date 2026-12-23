# Sack Terminal

Native, cross-platform terminal emulator written in Rust using `eframe`/`egui` (`glow` and `wgpu`), with no WebView or Electron runtime. Designed around a minimal borderless interface, a collapsible project/Git sidebar, split panes, and a built-in agent usage tracker.

## Features

- **Borderless Chrome-style tabs**: unified titlebar (`with_decorations(false)`), tab pinning, color dots, inline renaming, duplication, and a titlebar dropdown menu.
- **Split panes**: vertical (`Split Right`) and horizontal (`Split Down`) splits per tab, pane focus cycling, and docking inactive single-pane tabs into the active split.
- **Project & Git sidebar**: dynamically tracks the active pane's working directory as you navigate folders (`cd`, tab switch, or split focus), displaying a full-height `.gitignore`-aware file tree (`ignore`), live filesystem and `.git` ref watching (`notify`), click-to-insert relative paths, and a compact terminal bottom status bar (`git2`) showing the active branch (`no-git` when uninitialized) and dirty file count when greater than 0.
- **Agent Usage & Quota view**: tracks per-pane token throughput and parses `/usage` output from terminal grids.
- **Themes & TOML configuration**: 4 built-in themes (`sack-dark`, `nord-slate`, `amber-carbon`, `catppuccin-mocha`), configurable renderer backend (`glow` or `wgpu`), font family/size, default shell, and rebindable shortcuts via the Settings modal or `config.toml`.

## Build and Installation

### Prerequisites

- Rust toolchain (`rustc` / `cargo`, edition 2021)

#### Linux

Required development libraries for `eframe` (Wayland/X11 + OpenGL/Vulkan), `libgit2-sys`, and clipboard/windowing:

- **Debian / Ubuntu**:
  ```bash
  sudo apt install build-essential pkg-config libssl-dev libgl1-mesa-dev \
    libx11-dev libxcb1-dev libxkbcommon-dev libwayland-dev libxcursor-dev \
    libxrandr-dev libxi-dev libfontconfig1-dev
  ```
- **Fedora**:
  ```bash
  sudo dnf install gcc gcc-c++ pkg-config openssl-devel mesa-libGL-devel \
    libX11-devel libxcb-devel libxkbcommon-devel wayland-devel libXcursor-devel \
    libXrandr-devel libXi-devel fontconfig-devel
  ```
- **Arch Linux**:
  ```bash
  sudo pacman -S base-devel pkgconf openssl mesa libx11 libxcb libxkbcommon \
    wayland libxcursor libxrandr libxi fontconfig
  ```

#### macOS

- Xcode Command Line Tools (`xcode-select --install`). Defaults to the `wgpu` (Metal) renderer backend.

#### Windows

- Visual Studio Build Tools with the **Desktop development with C++** workload (MSVC). Defaults to the `glow` (OpenGL) renderer backend and `powershell.exe`.

### Build from Source

```bash
git clone https://github.com/mbazerque/sack-terminal.git
cd sack-terminal
cargo build --release -p app-ui
```

Run directly from the workspace:

```bash
cargo run --release -p app-ui
```

### Install Locally (`PATH`)

Install the binary into Cargo's bin directory (`~/.cargo/bin/app-ui` on Linux/macOS, `%USERPROFILE%\.cargo\bin\app-ui.exe` on Windows):

```bash
cargo install --path crates/app-ui
```

On Linux, if you built with `cargo build --release -p app-ui` without `cargo install`, you can copy or symlink the binary into a directory on your `PATH`:

```bash
sudo install -m 755 target/release/app-ui /usr/local/bin/sack-terminal
```

## Usage & Keybindings

### Default Shortcuts

| Action | Shortcut | Config Key |
| --- | --- | --- |
| New tab | `Ctrl + T` | `new_tab` |
| Close tab | `Ctrl + W` | `close_tab` |
| Split right (vertical) | `Ctrl + Shift + D` | `split_vertical` |
| Split down (horizontal) | `Ctrl + Shift + E` | `split_horizontal` |
| Close pane | `Ctrl + Shift + W` | `close_pane` |
| Copy selection | `Ctrl + Shift + C` | `copy` |
| Paste | `Ctrl + V` | `paste` |
| Zoom in | `Ctrl + =` | `zoom_in` |
| Zoom out | `Ctrl + -` | `zoom_out` |
| Reset zoom | `Ctrl + 0` | `zoom_reset` |
| Open Settings | `Ctrl + ,` | `open_settings` |
| Open Usage | `Ctrl + Shift + U` | `open_usage` |
| Toggle sidebar | `Ctrl + B` | `toggle_sidebar` |

### Navigation & Menus

- **Switch tabs**: `Ctrl + Tab` / `Ctrl + Shift + Tab`, or `Alt + 1` through `Alt + 9`.
- **Cycle split panes**: `Alt + [` / `Alt + ]` or `Ctrl + Shift + Left` / `Ctrl + Shift + Right`.
- **Tab context menu** (right-click a tab): split or dock into active split, rename, duplicate, pin/unpin, move left/right, assign color dot, and close tabs.
- **Pane context menu** (right-click inside a terminal): copy, paste, split right/down, close pane, and clear terminal (`Ctrl + L`).
- **Titlebar menu** (top-right menu button): `New Tab`, `Agent Usage & Quota`, `Settings...`, and `About Sack Terminal`.
- **Close active modal/menu**: `Esc`.

### Dynamic Sidebar & Git Status Bar

The sidebar and bottom status bar stay synchronized with the focused terminal pane's current working directory:

- **Directory tracking**: `term-core` resolves the active shell directory via kernel procfs (`/proc/<pid>/cwd` on Linux), `lsof` on macOS, and `OSC 7` (`file://`) / `OSC 9;9` sequences (with PowerShell and `cmd.exe` prompt fallback on Windows).
- **Automatic workspace reload**: entering a different folder reloads the file tree asynchronously, resets and rebinds the `notify` watcher to the new directory, and spawns new tabs or split panes in that folder.
- **Full-height sidebar**: the file tree occupies the full height of the sidebar without a footer below it.
- **Compact terminal status bar** (~22px, shown once at the bottom of the terminal panel rather than repeated per split):
  - Displays `no-git` discreetly when outside a Git repository.
  - Displays the checked-out branch on the left (e.g. `main`, including unborn branches right after `git init`), truncated with an ellipsis when narrow, and `● <count>` on the right only when there are uncommitted changes.
  - Can be hidden by setting `show_status_bar = false` in `config.toml` (defaults to `true`).

### Configuration

`app-config` loads `config.toml` from the current working directory when running inside a project/workspace with `config.toml` or `Cargo.toml`. Otherwise it uses:

- **Linux / macOS**: `$XDG_CONFIG_HOME/sack-terminal/config.toml` or `~/.config/sack-terminal/config.toml`
- **Windows**: `%APPDATA%\sack-terminal\config.toml`

Themes (`sack-dark`, `nord-slate`, `amber-carbon`, `catppuccin-mocha`) and keybindings can be edited in the **Settings** modal (`Ctrl + ,`) or directly in `config.toml`.

## Workspace Architecture

The workspace is split into 4 crates with strict boundaries between core logic and UI:

- `crates/term-core` — PTY management (`portable-pty`), VT/ANSI parser (`vte`) including `OSC 7` / `OSC 9;9` directory reporting, live shell CWD and foreground agent monitoring, and in-memory cell grid with scrollback. No UI dependencies.
- `crates/project-tree` — `.gitignore`-aware file scanner (`ignore`), filesystem and `.git/refs` watcher (`notify`), and Git repository branch, working-tree status, and commit history queries (`git2`). No UI dependencies.
- `crates/app-config` — TOML configuration persistence (`serde`, `toml`), theme palettes, renderer selection, and keybinding definitions. No UI dependencies.
- `crates/app-ui` — Binary crate (`eframe`/`egui`) handling GPU rendering, borderless titlebar/tabs, split layout, CWD-synchronized full-height sidebar, compact Git status bar, settings modal, input dispatch, and the `/usage` parser.

## License

Licensed under the [MIT License](LICENSE).
