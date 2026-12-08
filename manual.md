# ruStFTP User & Reference Manual

This manual covers the architecture, desktop GUI, CLI reference, configuration files, and performance tuning for **ruStFTP**.

---

## Table of Contents

1. [How ruStFTP Works](#1-how-rustftp-works)
2. [Desktop GUI Guide (`rustftp-gui`)](#2-desktop-gui-guide-rustftp-gui)
3. [CLI Reference (`rustftp`)](#3-cli-reference-rustftp)
4. [Embedding `rustftp-core` as a Library](#4-embedding-rustftp-core-as-a-library)
5. [Configuration, Profiles & Security](#5-configuration-profiles--security)
6. [Performance Tuning & Troubleshooting](#6-performance-tuning--troubleshooting)

---

## 1. How ruStFTP Works

### Unified N-Slot Work-Stealing Scheduler
Traditional SFTP clients either transfer one file per connection (leaving slots idle when a single large file remains) or spawn separate processes per folder. `ruStFTP` maintains a **single persistent pool** of up to `max_slots` authenticated SSH/SFTP connections plus one dedicated control connection for browsing and metadata.

- Any file at or above `multipart_threshold_mb` is split into dynamic chunks of `chunk_size_mb` (default: 32 MB threshold, 16 MB chunks).
- Smaller files are scheduled as single-chunk work items.
- All chunks across all queued jobs enter a shared work queue. Worker slots prioritize the earliest queued job (preserving alphabetical folder/file order) and spill over seamlessly into the next job as soon as slots become free—keeping all slots continuously saturated.

### Pipelined SFTP I/O & Connection Recycling
Each worker slot pipelines up to `pipeline_depth` (default: 32) concurrent `SSH_FXP_READ` or `SSH_FXP_WRITE` packets of `packet_size_kb` (default: 128 KiB) over a 16 MiB SSH receive window.

To avoid mid-stream SSH rekey stalls on high-volume transfers, each pooled transfer connection tracks its byte volume and recycles cleanly between chunks at 768 MiB—safely below OpenSSH's 1 GiB rekey threshold.

### SSH Shell Acceleration (with Automatic SFTP Fallback)
When connecting (unless disabled in settings or via `--no-ssh-accel`), `ruStFTP` probes whether the server permits SSH `exec` channels and verifies that `pwd -P` matches the SFTP session's canonical root (`realpath(".")`).

- **When verified:**
  - Recursive directory scans (conflict pre-checks and **Folder properties**) run a single NUL-delimited `find -printf` command over SSH—enumerating thousands of files in seconds instead of minutes of SFTP `readdir` round-trips.
  - Remote folder deletion runs a single `rm -rf --` command after verifying every target resolves safely inside the session root (root and `..` traversal paths are always rejected).
- **When unavailable** (e.g., SFTP-only/chrooted accounts or non-GNU `find`):
  - `ruStFTP` transparently falls back to parallel pipelined SFTP `readdir` and bottom-up SFTP deletion.

### Crash-Safe Multi-Part Pause & Resume
Downloads write to a temporary `<filename>.rustftp.part` file using thread-safe positioned writes (`seek_write` on Windows, `write_at` on Unix) alongside a compact JSON `<filename>.rustftp.state` chunk-bitmap manifest.

- Local folders and `.part` files are created **lazily** when a worker actually starts downloading that job—cancelling queued items leaves zero empty folders behind.
- When a chunk finishes, its bit is persisted to `.rustftp.state`.
- When all chunks complete, `.rustftp.part` is atomically renamed to `<filename>` and `.rustftp.state` is deleted.
- On pause, `Ctrl+C`, or crash recovery, resuming verifies that the remote path, size, and modification time still match and downloads **only the missing chunks**.

---

## 2. Desktop GUI Guide (`rustftp-gui`)

### Main Window Layout

1. **Top Connection Bar:**
   - **Connection dropdown:** Select from saved server profiles.
   - **New / Edit:** Create a new profile, edit the selected profile, or delete a profile.
   - **Connect / Disconnect:** Open or close the SSH/SFTP connection pool.
   - **Settings:** Configure slots, chunking, pipelining, SSH acceleration, and theme.

2. **Dual-Pane File Browsers (Local on Left, Remote on Right):**
   - **Navigation bar:** `Back`, `Up`, local drive selector (Windows), editable path bar (press `Enter` to navigate), and `Browse...` (local folder picker).
   - **Active pane indicator:** The currently focused pane is highlighted with an accent border; toolbar actions (`New folder`, `Rename / Move`, `Delete`) and the `Delete` key operate on the active pane.
   - **Selection:** Click to select a row, `Ctrl+Click` to toggle individual rows, `Shift+Click` for range selection, double-click folders to enter.
   - **Local folder sizes:** Calculated automatically in the background without blocking the UI.
   - **Live updates:** The local pane refreshes automatically as downloads start and complete while preserving your current selection.
   - **Context menu (right-click):** `Open folder`, `Download <` / `Upload >`, `Properties...` (for a single folder), `New folder`, `Rename / Move`, `Delete`.

3. **Action Bar:**
   - `Refresh`, `Download <`, `Upload >`, `New folder`, `Rename / Move`, `Delete`, `Cancel transfer`.

4. **Transfer Queue Panel (Resizable):**
   - Header controls: `Clear completed`, `Clear cancelled`, `Clear paused`, `Clear all`.
   - Columns: `Transfer`, `State` (painted progress bar + active slot count), `Transferred`, `Total`, `Speed` (5-second moving average), `ETA`.
   - Context menu (right-click on selected queue rows): `Pause selected`, `Resume / Retry selected`, `Cancel selected`, `Clear selected`.

5. **Status Bar:**
   - Left: Connection status (including `SSH accel active` or `SFTP mode`) and operation messages.
   - Right: Overall queue tally & ETA (`Queue: <done> / <total> (ETA ...)`), 5-second smoothed aggregate `Download` / `Upload` speeds, and `Slots: <active>/<max>`.

### Keyboard Shortcuts
| Key | Action |
|---|---|
| `Enter` (in path bar) | Navigate to the entered local or remote path |
| `Delete` (in file pane) | Open deletion confirmation for selected items in the active pane |
| `Ctrl+Click` / `Shift+Click` | Multi-select files, folders, or transfer queue rows |

### Settings Dialog Options
| Setting | Default | Range | Description |
|---|---|---|---|
| **Maximum transfer slots** | `8` | `1–32` | Total concurrent SSH/SFTP worker slots shared across all transfers |
| **Multipart threshold** | `32 MB` | `1–102400 MB` | Files at or above this size are split into chunks |
| **Multipart chunk size** | `16 MB` | `1–512 MB` | Size of each dynamic chunk |
| **SFTP pipeline depth** | `32` | `1–128` | Concurrent SFTP read/write requests in flight per slot |
| **Enable multipart SFTP uploads** | Off | On/Off | Splits large uploads across multiple slots (requires server random-write support) |
| **Enable SSH shell acceleration** | On | On/Off | Enables fast SSH `find` scans and `rm -rf` quick delete when verified |
| **Appearance** | `Light` | `Light` / `Dark` | Switches the UI color theme immediately |

---

## 3. CLI Reference (`rustftp`)

### Synopsis
```text
rustftp [GLOBAL OPTIONS] <COMMAND> [ARGS...]
```

### Global Options

#### Connection & Authentication
| Flag | Description |
|---|---|
| `-P, --profile <NAME>` | Use a saved connection profile (loads host, port, user, key/host-key, and OS keyring password) |
| `-H, --host <HOST>` | Remote hostname (when not using `--profile`) |
| `-p, --port <PORT>` | Remote SSH port (default: `22`) |
| `-u, --user <USER>` | Remote SSH username |
| `-i, --key <PATH>` | Path to SSH private key file |
| `--password-env <VAR>` | Name of environment variable containing the SSH password |
| `--known-hosts <PATH>` | Path to an OpenSSH `known_hosts` file |
| `--trust-host` | Accept unknown SSH host keys without prompting (for automated/trusted environments only) |

#### Engine Tuning & Output
| Flag | Description |
|---|---|
| `-s, --slots <N>` | Override maximum unified transfer slots (`1–32`) |
| `--multipart-threshold-mb <MB>` | Override multipart file threshold in MiB |
| `--chunk-size-mb <MB>` | Override dynamic chunk size in MiB |
| `--pipeline <N>` | Override in-flight SFTP pipeline depth per slot (`1–128`) |
| `--packet-size-kb <KB>` | Override SFTP packet size in KiB (`16–256`) |
| `--no-ssh-accel` | Disable SSH shell acceleration and force pure SFTP |
| `--multipart-upload` | Enable multi-part SFTP uploads |
| `--json` | Emit newline-delimited JSON output (ideal for scripts and parent applications) |
| `-h, --help` | Print help information |
| `-V, --version` | Print version |

### Commands

#### `get` — Download a remote file or directory
```bash
rustftp --profile myserver get /remote/folder ./local/folder [--conflict skip|size|overwrite]
```
- `--conflict`:
  - `size` *(default)* — Overwrite only when destination file size differs
  - `skip` — Skip existing files
  - `overwrite` — Overwrite all existing files
- Pressing `Ctrl+C` gracefully pauses the download and preserves `.rustftp.part` / `.rustftp.state`. Running the same command again automatically resumes from the saved chunk bitmap.

#### `put` — Upload a local file or directory
```bash
rustftp --profile myserver put ./local/folder /remote/folder [--conflict skip|size|overwrite]
```

#### `ls` — List a remote directory
```bash
rustftp --profile myserver ls /remote/path
```

#### `stat` — File metadata or recursive folder statistics
```bash
rustftp --profile myserver stat /remote/folder
```
Uses SSH shell acceleration when available to report total file count, subfolder count, and byte size.

#### `mkdir` — Create a remote directory
```bash
rustftp --profile myserver mkdir /remote/new_folder
```

#### `mv` — Rename or move a remote file or directory
```bash
rustftp --profile myserver mv /remote/old /remote/new
```

#### `rm` — Delete remote files or directories
```bash
rustftp --profile myserver rm /remote/folder1 /remote/file2
```
Uses SSH quick delete (`rm -rf --`) when verified, or recursive SFTP deletion otherwise.

#### `probe` — Inspect a server's SSH host key without authenticating
```bash
rustftp probe example.com 22
```

#### `profile` — Manage saved profiles
```bash
rustftp profile list
rustftp profile show <name>
rustftp profile delete <name>
rustftp profile import-pysftp [--path <profiles.json>] [--overwrite]
```

### Automation & `--json` Output Examples
```bash
# Headless transfer with password from environment variable and JSON progress stream:
export SFTP_PASS="secret"
rustftp -H files.example.com -u alice --password-env SFTP_PASS \
  --known-hosts ~/.ssh/known_hosts --slots 8 --json \
  get /data/archive.tar.zst ./archive.tar.zst
```
Each line emitted during `get` / `put` is a serialized `JobSnapshot` JSON object containing `id`, `name`, `status`, `completed_bytes`, `total_bytes`, `speed_bps`, `eta_seconds`, `percent`, and `active_slots`.

---

## 4. Embedding `rustftp-core` as a Library

`rustftp-core` has no GUI dependencies and can be embedded directly into any Tokio-based Rust application:

```rust
use rustftp_core::{
    AppSettings, AuthCredentials, ConflictPolicy, ConnectionProfile,
    TransferDirection, TransferEngine, TransferRequest,
};
use std::path::PathBuf;

let engine = TransferEngine::connect(profile, creds, AppSettings::default(), false).await?;

let job_id = engine.enqueue(TransferRequest {
    name: "big-file.mkv".into(),
    is_dir: false,
    direction: TransferDirection::Download,
    remote_path: "/data/big-file.mkv".into(),
    local_path: PathBuf::from("./big-file.mkv"),
    policy: ConflictPolicy::OverwriteIfSizeDiffers,
    prescanned_remote: None,
});

engine.wait_all().await;
engine.shutdown();
```

---

## 5. Configuration, Profiles & Security

### Data Locations
| Platform | Directory |
|---|---|
| **Windows** | `%LOCALAPPDATA%\ruStFTP\` |
| **Linux** | `~/.config/ruStFTP/` |

Files stored in this directory:
- `profiles.json` — Saved connection profiles (host, port, user, starting local/remote folders, optional key path, optional `known_hosts` path, pinned SSH host key). **Passwords are never written to disk.**
- `settings.json` — Persisted engine and UI settings.
- `crash.log` — Panic log if `rustftp-gui` encounters an unexpected crash.

### Credential & Host Key Security
- **Passwords:** Stored exclusively in the OS keyring (`ruStFTP-v1` service) via Windows Credential Manager on Windows or Secret Service (`libsecret`) on Linux.
- **Host Key Verification:** On first connection to a profile without a `known_hosts` file or pinned key, `ruStFTP` probes the server's public key before sending credentials, displays its `SHA256:...` fingerprint, and pins the approved key in `profiles.json`. Subsequent connections reject any mismatched host key.

---

## 6. Performance Tuning & Troubleshooting

- **Saturating 1 Gbit/s+ links:** Defaults (`max_slots = 8`, `chunk_size_mb = 16`, `pipeline_depth = 32`, `packet_size_kb = 128`) are tuned for 10–50 ms latency gigabit links. On higher-latency links (80–150 ms), increasing `pipeline_depth` to `48–64` or `max_slots` to `12–16` can further improve throughput.
- **Server connection limits:** Some shared SFTP servers enforce a maximum concurrent SSH session limit (e.g., `MaxSessions` / `MaxStartups`). If you see connection errors when ramping up slots, lower `max_slots` (e.g., to `4` or `6`).
- **SSH shell acceleration disabled:** The status bar displays `(SSH accel active)` or `(SFTP mode)` after connecting. If it shows `SFTP mode` despite acceleration being enabled, the server either restricts SSH shell `exec` or chroots SFTP to a different root than the login shell—in both cases, `ruStFTP` safely stays in pure SFTP mode.
- **Verbose logging:** Set `RUST_LOG=rustftp_core=debug` before launching `rustftp` or `rustftp-gui` to inspect connection pool, rekey recycling, and shell acceleration diagnostics.

---

## 7. License & Source

**ruStFTP** is free and unencumbered software released into the public domain under **[The Unlicense](https://unlicense.org)** (see [LICENSE](LICENSE)).

Source code and releases: https://github.com/candre23/ruStFTP
