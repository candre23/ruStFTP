# ruStFTP

**ruStFTP** is a fast, cross-platform SFTP/SSH transfer engine, CLI tool, and native desktop client written in Rust for **Windows** and **Linux**.  It is designed to saturate high-bandwidth links consistently across mixed workloads - many small files, huge single files, and nested directory trees.

---

## Key Features

### Transfer Engine (`rustftp-core`)
- **Unified N-slot work-stealing scheduler:** A single persistent pool of SSH/SFTP connections pulls both whole small files and dynamic chunks of large files from one shared queue. All slots stay saturated from start to finish, transferring queued folders in strict alphabetical order.
- **Pipelined SFTP I/O:** Issues multiple concurrent `SSH_FXP_READ` / `SSH_FXP_WRITE` packets per slot over a 16 MiB SSH window, writing directly to pre-allocated local files using positioned I/O (`seek_write` on Windows, `write_at` on Unix).
- **Automatic SSH shell acceleration (with SFTP fallback):** Safely verifies that the remote SSH shell root matches the SFTP root (`pwd -P == realpath(".")`), then uses single-round-trip `find` for instant recursive directory scans/folder properties and `rm -rf --` for instant remote folder deletion—falling back cleanly to parallel SFTP whenever shell access is unavailable.
- **Crash-safe multi-part pause & resume:** Downloads write to `<file>.rustftp.part` alongside a chunk-bitmap `<file>.rustftp.state` sidecar and atomically rename on completion. Pausing, interrupting, or killing the process resumes only incomplete chunks.
- **Proactive connection recycling:** Pooled SSH connections recycle cleanly between chunks below OpenSSH's 1 GiB rekey boundary to prevent mid-stream rekey stalls.
- **Embeddable library:** `rustftp-core` can be used directly as a Rust crate in other applications, or driven via the CLI with `--json` streaming output.

<img width="1241" height="815" alt="Screenshot 2026-12-08 155201" src="https://github.com/user-attachments/assets/8ed27916-1fc3-4f6e-952a-52b5e2ede4f0" />

### Desktop GUI (`rustftp-gui`)
- Clean two-pane local/remote file browser built with native Rust (`egui`/`eframe`)—single binary.
- Saved connection profiles with OS keyring password storage (Windows Credential Manager / Linux Secret Service), and TOFU host-key fingerprint verification.
- Live transfer queue with throughput metrics and transfer controls.
- Fully self-contained and portable single-file executable

### CLI (`rustftp`)
- Full command-line interface (`get`, `put`, `ls`, `stat`, `mkdir`, `mv`, `rm`, `probe`, `profile`).
- Shares saved profiles and OS keyring credentials with the GUI.
- Graceful `Ctrl+C` pause that preserves `.rustftp.part` / `.rustftp.state` for instant resume.
- Machine-readable `--json` output for scripts and sidecar integrations.

---

## Quickstart (Windows)

### Option 1: Prebuilt Release Binaries
1. Download the latest Windows release archive from the GitHub Releases page and extract it.
2. Double-click **`rustftp-gui.exe`** to launch the desktop client, or run **`rustftp.exe --help`** from PowerShell/Terminal.
3. Click **New / Edit** to add your SFTP server profile, select it, and click **Connect**.

### Option 2: Build from Source on Windows
Requires [Rust](https://rustup.rs/) (1.80+ recommended) and the MSVC Build Tools.

```powershell
git clone https://github.com/candre23/ruStFTP.git
cd ruStFTP
cargo build --release --workspace
```

Compiled binaries are placed at:
- `target\release\rustftp-gui.exe` (Desktop GUI)
- `target\release\rustftp.exe` (CLI)

---

## Compile from Source (Linux)

### 1. Install System Dependencies
The GUI (`eframe`/`rfd`) and OS keyring (`keyring`) require standard desktop/TLS development libraries:

**Ubuntu / Debian:**
```bash
sudo apt update
sudo apt install -y build-essential pkg-config libssl-dev libdbus-1-dev \
    libgtk-3-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
    libxkbcommon-dev libgl1-mesa-dev
```

**Fedora:**
```bash
sudo dnf install -y gcc pkg-config openssl-devel dbus-devel gtk3-devel \
    libxcb-devel libxkbcommon-devel mesa-libGL-devel
```

**Arch Linux:**
```bash
sudo pacman -S --needed base-devel pkgconf openssl dbus gtk3 libxcb libxkbcommon mesa
```

*(Building the CLI only with `cargo build --release -p rustftp-cli` does not require GTK/X11/OpenGL packages.)*

### 2. Build & Run
```bash
git clone https://github.com/candre23/ruStFTP.git
cd ruStFTP
cargo build --release --workspace

# Launch the desktop GUI:
./target/release/rustftp-gui

# Or run the CLI:
./target/release/rustftp --help
```

---

## Documentation

See **[manual.md](manual.md)** for comprehensive documentation covering:
- Desktop GUI walkthrough, shortcuts, and settings
- Full CLI reference, all flags, environment variables, and `--json` output
- How the work-stealing scheduler, SSH acceleration, and multi-part resume work
- Performance tuning and troubleshooting

---

## Workspace Layout

```text
ruStFTP/
├── Cargo.toml                  # Cargo workspace manifest
├── crates/
│   ├── rustftp-core/           # Reusable async SFTP/SSH transfer engine library
│   ├── rustftp-cli/            # `rustftp` CLI binary
│   └── rustftp-gui/            # `rustftp-gui` native egui desktop client
├── manual.md                   # Comprehensive user & CLI manual
└── LICENSE                     # The Unlicense (Public Domain)
```


## AI \& Safety Disclaimer

The code and documentation included in this project is primarily vibeslop. The human writing this sentence in particular can 
barely code and doesn't really understand how any of this works. It Works On My Machine and hasn't caused my genitals to explode, 
but your mileage may vary. I make absolutely no guarantee as to the safety or security of the contents of this project. Use at 
your own risk. Or don't.

## License

ruStFTP is released into the public domain under the [Unlicense](https://github.com/candre23/GenBrowser/blob/main/LICENSE).   

Copyleft 2026 ★ No Rights Reserved
