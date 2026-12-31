use anyhow::{bail, Context, Result};
use chrono::{DateTime, Local, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use rustftp_core::path::file_name_remote;
use rustftp_core::storage;
use rustftp_core::{
    fmt_bytes, format_eta, normalize_remote, probe_host_key, AuthCredentials,
    ConflictPolicy, ConnectionProfile, JobStatus, TransferDirection, TransferEngine,
    TransferRequest,
};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ConflictArg {
    Skip,
    Size,
    Overwrite,
}

impl From<ConflictArg> for ConflictPolicy {
    fn from(v: ConflictArg) -> Self {
        match v {
            ConflictArg::Skip => ConflictPolicy::SkipExisting,
            ConflictArg::Size => ConflictPolicy::OverwriteIfSizeDiffers,
            ConflictArg::Overwrite => ConflictPolicy::OverwriteAll,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "rustftp",
    version,
    about = "ruStFTP — High-throughput work-stealing SFTP/SSH transfer engine CLI"
)]
struct Cli {
    /// Saved connection profile name (loads host, user, key/password from OS keyring).
    #[arg(short = 'P', long, global = true)]
    profile: Option<String>,

    /// Remote hostname (if not using --profile).
    #[arg(short = 'H', long, global = true)]
    host: Option<String>,

    /// Remote SSH port.
    #[arg(short = 'p', long, default_value_t = 22, global = true)]
    port: u16,

    /// Remote username.
    #[arg(short = 'u', long, global = true)]
    user: Option<String>,

    /// Path to SSH private key file.
    #[arg(short = 'i', long, global = true)]
    key: Option<PathBuf>,

    /// Environment variable containing the SSH password.
    #[arg(long, global = true)]
    password_env: Option<String>,

    /// Path to OpenSSH known_hosts file.
    #[arg(long, global = true)]
    known_hosts: Option<PathBuf>,

    /// Accept unknown SSH host keys without prompting (use with caution).
    #[arg(long, global = true)]
    trust_host: bool,

    /// Number of unified transfer slots (shared across small files & multi-part chunks).
    #[arg(short = 's', long, global = true)]
    slots: Option<usize>,

    /// Multipart threshold in MiB.
    #[arg(long, global = true)]
    multipart_threshold_mb: Option<u64>,

    /// Chunk size in MiB for multi-part transfers.
    #[arg(long, global = true)]
    chunk_size_mb: Option<u64>,

    /// In-flight SFTP pipeline depth per slot.
    #[arg(long, global = true)]
    pipeline: Option<usize>,

    /// SFTP read/write packet size in KiB.
    #[arg(long, global = true)]
    packet_size_kb: Option<usize>,

    /// Disable SSH shell acceleration (force pure SFTP).
    #[arg(long, global = true)]
    no_ssh_accel: bool,

    /// Enable multi-part SFTP uploads.
    #[arg(long, global = true)]
    multipart_upload: bool,

    /// Emit newline-delimited JSON progress/output (for programmatic integration).
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Download a remote file or directory to a local path (resumes .rustftp.part automatically).
    Get {
        remote: String,
        local: PathBuf,
        #[arg(long, value_enum, default_value_t = ConflictArg::Size)]
        conflict: ConflictArg,
        /// Automatically rename files/folders containing characters illegal on the local OS.
        #[arg(long)]
        sanitize: bool,
    },
    /// Upload a local file or directory to a remote path.
    Put {
        local: PathBuf,
        remote: String,
        #[arg(long, value_enum, default_value_t = ConflictArg::Size)]
        conflict: ConflictArg,
        /// Automatically rename files/folders containing characters illegal on the remote OS.
        #[arg(long)]
        sanitize: bool,
    },
    /// List a remote directory.
    Ls {
        #[arg(default_value = "/")]
        remote: String,
    },
    /// Show file metadata or recursive folder statistics (SSH-accelerated when available).
    Stat { remote: String },
    /// Create a remote directory.
    Mkdir { remote: String },
    /// Rename or move a remote file or directory.
    Mv { old_path: String, new_path: String },
    /// Delete one or more remote files or directories (SSH quick-delete when available).
    Rm {
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Probe and print a server's SSH host key fingerprint without authenticating.
    Probe {
        host: String,
        #[arg(default_value_t = 22)]
        port: u16,
    },
    /// Manage saved connection profiles.
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
}

#[derive(Debug, Subcommand)]
enum ProfileAction {
    List,
    Show {
        name: String,
    },
    Delete {
        name: String,
    },
    /// Import profiles and saved OS keyring credentials from PySFTP.
    ImportPysftp {
        /// Optional custom path to PySFTP profiles.json.
        #[arg(long)]
        path: Option<PathBuf>,
        /// Overwrite existing ruStFTP profiles with the same name.
        #[arg(long)]
        overwrite: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(io::stderr)
        .init();

    let cli = Cli::parse();

    match &cli.command {
        Command::Probe { host, port } => {
            let probe = probe_host_key(host, *port).await?;
            if cli.json {
                println!("{}", serde_json::to_string(&probe)?);
            } else {
                println!("Host:        {}:{}", probe.host, probe.port);
                println!("Fingerprint: {}", probe.fingerprint);
                println!("Public key:  {}", probe.public_key);
            }
            return Ok(());
        }
        Command::Profile { action } => {
            handle_profile_cmd(action, cli.json)?;
            return Ok(());
        }
        _ => {}
    }

    let (profile, creds) = resolve_connection(&cli)?;
    let mut settings = storage::load_settings();
    if let Some(s) = cli.slots {
        settings.max_slots = s;
    }
    if let Some(t) = cli.multipart_threshold_mb {
        settings.multipart_threshold_mb = t;
    }
    if let Some(c) = cli.chunk_size_mb {
        settings.chunk_size_mb = c;
    }
    if let Some(p) = cli.pipeline {
        settings.pipeline_depth = p;
    }
    if let Some(k) = cli.packet_size_kb {
        settings.packet_size_kb = k;
    }
    if cli.no_ssh_accel {
        settings.ssh_acceleration = false;
    }
    if cli.multipart_upload {
        settings.multipart_upload = true;
    }
    settings.clamp();

    let engine = TransferEngine::connect(profile, creds, settings, cli.trust_host).await?;

    match cli.command {
        Command::Ls { remote } => {
            let mut entries = engine.list_dir(&remote).await?;
            entries.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else {
                for e in entries {
                    let kind = if e.is_dir { "DIR " } else { "FILE" };
                    let size = if e.is_dir {
                        "-".to_string()
                    } else {
                        fmt_bytes(e.size)
                    };
                    let mtime = e
                        .mtime
                        .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0))
                        .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string())
                        .unwrap_or_else(|| "-".to_string());
                    println!("{kind}  {size:>10}  {mtime}  {}", e.name);
                }
            }
        }
        Command::Stat { remote } => {
            let entry = engine.stat(&remote).await?;
            if entry.is_dir {
                let stats = engine.folder_stats(&remote).await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&stats)?);
                } else {
                    println!("Path:       {}", entry.path);
                    println!("Type:       Directory (SSH accel: {})", engine.ssh_accel_active());
                    println!("Files:      {}", stats.files);
                    println!("Subfolders: {}", stats.folders);
                    println!(
                        "Total size: {} ({} bytes)",
                        fmt_bytes(stats.total_bytes),
                        stats.total_bytes
                    );
                }
            } else if cli.json {
                println!("{}", serde_json::to_string_pretty(&entry)?);
            } else {
                println!("Path: {}", entry.path);
                println!("Type: File");
                println!("Size: {} ({} bytes)", fmt_bytes(entry.size), entry.size);
            }
        }
        Command::Mkdir { remote } => {
            engine.mkdir(&remote).await?;
            if !cli.json {
                println!("Created {}", normalize_remote(&remote));
            }
        }
        Command::Mv { old_path, new_path } => {
            engine.rename(&old_path, &new_path).await?;
            if !cli.json {
                println!(
                    "Moved {} -> {}",
                    normalize_remote(&old_path),
                    normalize_remote(&new_path)
                );
            }
        }
        Command::Rm { paths } => {
            engine.delete_paths(&paths).await?;
            if !cli.json {
                println!(
                    "Deleted {} item(s) (SSH accel: {})",
                    paths.len(),
                    engine.ssh_accel_active()
                );
            }
        }
        Command::Get {
            remote,
            local,
            conflict,
            sanitize,
        } => {
            let meta = engine.stat(&remote).await?;
            let local_target = if local.is_dir() {
                local.join(file_name_remote(&remote))
            } else {
                local
            };
            let req = TransferRequest {
                name: meta.name.clone(),
                is_dir: meta.is_dir,
                direction: TransferDirection::Download,
                remote_path: meta.path,
                local_path: local_target,
                policy: conflict.into(),
                sanitize_filenames: sanitize,
                prescanned_remote: None,
            };
            run_transfer_with_progress(&engine, req, cli.json).await?;
        }
        Command::Put {
            local,
            remote,
            conflict,
            sanitize,
        } => {
            if !local.exists() {
                bail!("Local path does not exist: {}", local.display());
            }
            let is_dir = local.is_dir();
            let name = local
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "upload".to_string());
            let req = TransferRequest {
                name,
                is_dir,
                direction: TransferDirection::Upload,
                remote_path: normalize_remote(&remote),
                local_path: local,
                policy: conflict.into(),
                sanitize_filenames: sanitize,
                prescanned_remote: None,
            };
            run_transfer_with_progress(&engine, req, cli.json).await?;
        }
        Command::Probe { .. } | Command::Profile { .. } => unreachable!(),
    }

    engine.shutdown();
    Ok(())
}

async fn run_transfer_with_progress(
    engine: &Arc<TransferEngine>,
    req: TransferRequest,
    json_mode: bool,
) -> Result<()> {
    let job_id = engine.enqueue(req);

    // On Ctrl+C, gracefully pause the job so `.rustftp.part` + `.rustftp.state` are preserved for resume!
    let eng_ctrl = engine.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\nPausing transfer cleanly (progress saved for resume)...");
            eng_ctrl.pause_job(job_id);
        }
    });

    loop {
        let snap = engine.snapshot();
        if let Some(job) = snap.jobs.iter().find(|j| j.id == job_id) {
            if json_mode {
                println!("{}", serde_json::to_string(job)?);
            } else {
                eprint!(
                    "\r[{}] {:5.1}%  {}/{}  {}/s  ETA {}  slots:{}/{}   ",
                    job.status.label(),
                    job.percent,
                    fmt_bytes(job.completed_bytes),
                    fmt_bytes(job.total_bytes),
                    fmt_bytes(job.speed_bps as u64),
                    format_eta(job.eta_seconds),
                    job.active_slots,
                    snap.max_slots
                );
                let _ = io::stderr().flush();
            }

            match &job.status {
                JobStatus::Complete => {
                    if !json_mode {
                        eprintln!("\nComplete: {} ({} files)", job.name, job.completed_files);
                    }
                    return Ok(());
                }
                JobStatus::Paused => {
                    if !json_mode {
                        eprintln!("\nPaused. Re-run the same command to resume from saved chunks.");
                    }
                    return Ok(());
                }
                JobStatus::Cancelled => {
                    bail!("Transfer cancelled");
                }
                JobStatus::Failed(err) => {
                    bail!("Transfer failed: {err}");
                }
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(350)).await;
    }
}

fn resolve_connection(cli: &Cli) -> Result<(ConnectionProfile, AuthCredentials)> {
    let mut profile = if let Some(ref name) = cli.profile {
        let profiles = storage::load_profiles()?;
        profiles
            .into_iter()
            .find(|p| p.name == *name)
            .with_context(|| format!("Saved profile not found: {name}"))?
    } else {
        let host = cli
            .host
            .clone()
            .context("Provide either --profile <name> or --host <hostname>")?;
        let user = cli
            .user
            .clone()
            .context("Provide --user <username> when using --host")?;
        ConnectionProfile {
            name: format!("{user}@{host}"),
            host,
            port: cli.port,
            user,
            ..Default::default()
        }
    };

    if let Some(ref kh) = cli.known_hosts {
        profile.known_hosts = kh.to_string_lossy().to_string();
    }
    if let Some(ref key) = cli.key {
        profile.key_file = key.to_string_lossy().to_string();
    }

    let password = if let Some(ref env_var) = cli.password_env {
        Some(
            std::env::var(env_var)
                .with_context(|| format!("Environment variable {env_var} is not set"))?,
        )
    } else if let Some(ref name) = cli.profile {
        storage::get_saved_password(name).ok().flatten()
    } else {
        None
    };

    let key_file = if profile.key_file.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(profile.key_file.trim()))
    };

    Ok((
        profile,
        AuthCredentials {
            password,
            key_file,
            key_passphrase: None,
        },
    ))
}

fn handle_profile_cmd(action: &ProfileAction, json: bool) -> Result<()> {
    let mut profiles = storage::load_profiles()?;
    match action {
        ProfileAction::List => {
            if json {
                println!("{}", serde_json::to_string_pretty(&profiles)?);
            } else if profiles.is_empty() {
                println!("No saved profiles.");
            } else {
                for p in &profiles {
                    println!("{}  ({}@{}:{})", p.name, p.user, p.host, p.port);
                }
            }
        }
        ProfileAction::Show { name } => {
            let p = profiles
                .iter()
                .find(|p| p.name == *name)
                .with_context(|| format!("Profile not found: {name}"))?;
            println!("{}", serde_json::to_string_pretty(p)?);
        }
        ProfileAction::Delete { name } => {
            let before = profiles.len();
            profiles.retain(|p| p.name != *name);
            if profiles.len() == before {
                bail!("Profile not found: {name}");
            }
            storage::save_profiles(&profiles)?;
            let _ = storage::delete_saved_password(name);
            println!("Deleted profile '{name}'.");
        }
        ProfileAction::ImportPysftp { path, overwrite } => {
            let report = storage::import_pysftp_profiles(path.as_deref(), *overwrite)?;
            println!(
                "Imported from {}:\n  New profiles:          {}\n  Updated profiles:      {}\n  Skipped (existing):    {}\n  Credentials migrated:  {}",
                report.source_path.display(),
                report.imported,
                report.updated,
                report.skipped,
                report.credentials_migrated
            );
        }
    }
    Ok(())
}
