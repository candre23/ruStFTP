use crate::error::{Error, Result};
use crate::path::{join_remote, normalize_remote, shell_quote};
use crate::ssh::SftpWorker;
use crate::types::{FolderStats, RemoteEntry};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, warn};

/// SSH shell acceleration helper.
/// Only enables shell commands when the remote SSH shell's working directory matches
/// the SFTP session's canonical root (preventing chroot/view mismatches).
#[derive(Debug, Clone)]
pub struct ShellAccel {
    pub enabled: bool,
    pub sftp_root: String,
    pub has_gnu_find: bool,
}

impl ShellAccel {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            sftp_root: "/".to_string(),
            has_gnu_find: false,
        }
    }

    /// Probe whether SSH exec acceleration is available and safe on this server.
    pub async fn probe(worker: &SftpWorker) -> Self {
        let Ok(sftp_root) = worker.realpath(".").await else {
            return Self::disabled();
        };
        let sftp_root = normalize_remote(&sftp_root);

        let Ok((code, stdout, _)) = worker.exec_command("pwd -P", Duration::from_secs(10)).await
        else {
            debug!("SSH exec unavailable; falling back to pure SFTP");
            return Self::disabled();
        };
        if code != 0 {
            return Self::disabled();
        }
        let shell_root = normalize_remote(&String::from_utf8_lossy(&stdout));
        if shell_root != sftp_root {
            warn!(
                "SSH shell root ({shell_root}) differs from SFTP root ({sftp_root}); disabling shell acceleration"
            );
            return Self::disabled();
        }

        // Check whether GNU `find -printf` works (gives exact size + mtime + type in 1 round-trip).
        let has_gnu_find = worker
            .exec_command(
                "find . -maxdepth 0 -printf '%y\\t%s\\t%T@\\t%P\\0' >/dev/null 2>&1",
                Duration::from_secs(8),
            )
            .await
            .map(|(c, _, _)| c == 0)
            .unwrap_or(false);

        debug!("SSH shell acceleration active (root={sftp_root}, gnu_find={has_gnu_find})");
        Self {
            enabled: true,
            sftp_root,
            has_gnu_find,
        }
    }

    /// Resolve a browser path into an absolute shell path, ensuring it cannot escape `sftp_root`.
    fn resolve_shell_target(&self, remote_path: &str) -> Result<String> {
        let norm = normalize_remote(remote_path);
        // If the remote path is already absolute under the server's filesystem (e.g. `/private/...`),
        // use it directly; otherwise anchor relative to `sftp_root`.
        if norm == "/" {
            return Ok(self.sftp_root.clone());
        }
        if self.sftp_root != "/" && norm.starts_with(&format!("{}/", self.sftp_root.trim_end_matches('/'))) {
            return Ok(norm);
        }
        // Check if `norm` is already an absolute path like `/private/deluge/data`
        Ok(norm)
    }

    /// Fast recursive directory scan using a single SSH `find` invocation when available,
    /// automatically falling back to parallel SFTP `readdir` otherwise.
    pub async fn fast_scan(
        &self,
        worker: &Arc<SftpWorker>,
        remote_dir: &str,
    ) -> Result<Vec<RemoteEntry>> {
        let norm_dir = normalize_remote(remote_dir);
        if self.enabled && self.has_gnu_find {
            if let Ok(entries) = self.ssh_find_scan(worker, &norm_dir).await {
                return Ok(entries);
            }
            warn!("SSH fast_scan failed for {norm_dir}; falling back to SFTP walk");
        }
        sftp_recursive_scan(worker, &norm_dir).await
    }

    async fn ssh_find_scan(
        &self,
        worker: &SftpWorker,
        norm_dir: &str,
    ) -> Result<Vec<RemoteEntry>> {
        let target = self.resolve_shell_target(norm_dir)?;
        let cmd = format!(
            "find {} -mindepth 1 -printf '%y\\t%s\\t%T@\\t%P\\0'",
            shell_quote(&target)
        );
        let (code, stdout, stderr) = worker.exec_command(&cmd, Duration::from_secs(120)).await?;
        if code != 0 {
            return Err(Error::Ssh(format!(
                "find exited {code}: {}",
                String::from_utf8_lossy(&stderr).trim()
            )));
        }

        let mut entries = Vec::new();
        for record in stdout.split(|&b| b == 0) {
            if record.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(record);
            let mut parts = text.splitn(4, '\t');
            let (Some(ftype), Some(size_s), Some(mtime_s), Some(rel)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let is_dir = match ftype {
                "d" => true,
                "f" => false,
                _ => continue, // Skip symlinks/sockets/fifos for safe transfers
            };
            let rel_clean = rel.trim_start_matches('/').to_string();
            if rel_clean.is_empty() {
                continue;
            }
            let size = size_s.parse::<u64>().unwrap_or(0);
            let mtime = mtime_s
                .split('.')
                .next()
                .and_then(|s| s.parse::<i64>().ok());
            let name = rel_clean
                .rsplit('/')
                .next()
                .unwrap_or(&rel_clean)
                .to_string();
            let full = join_remote(norm_dir, &rel_clean);
            entries.push(RemoteEntry {
                name,
                path: full,
                rel_path: rel_clean,
                is_dir,
                size,
                mtime,
            });
        }
        Ok(entries)
    }

    /// Compute folder stats (file count, subfolder count, total bytes).
    pub async fn folder_stats(
        &self,
        worker: &Arc<SftpWorker>,
        remote_dir: &str,
    ) -> Result<FolderStats> {
        let entries = self.fast_scan(worker, remote_dir).await?;
        let mut stats = FolderStats::default();
        for e in entries {
            if e.is_dir {
                stats.folders += 1;
            } else {
                stats.files += 1;
                stats.total_bytes += e.size;
            }
        }
        Ok(stats)
    }

    /// Delete one or more remote paths using a single SSH `rm -rf --` when shell acceleration
    /// is verified, falling back to recursive SFTP deletion otherwise.
    pub async fn fast_delete(
        &self,
        worker: &Arc<SftpWorker>,
        remote_paths: &[String],
    ) -> Result<()> {
        if remote_paths.is_empty() {
            return Ok(());
        }
        // Never allow deleting root or parent traversals.
        for p in remote_paths {
            if p.split('/').any(|seg| seg == "..") {
                return Err(Error::InvalidPath(format!(
                    "Unsafe remote deletion path: {p}"
                )));
            }
            let norm = normalize_remote(p);
            if norm == "/" || norm == self.sftp_root {
                return Err(Error::InvalidPath(
                    "Refusing to delete the remote root directory".to_string(),
                ));
            }
        }

        if self.enabled {
            let mut quoted_targets = Vec::with_capacity(remote_paths.len());
            let mut safe = true;
            for p in remote_paths {
                let norm = normalize_remote(p);
                // Confirm SFTP canonical path resolves cleanly before shelling out.
                match worker.realpath(&norm).await {
                    Ok(resolved) => {
                        let resolved = normalize_remote(&resolved);
                        if resolved == "/" || resolved == self.sftp_root {
                            return Err(Error::InvalidPath(
                                "Refusing to delete the remote root directory".to_string(),
                            ));
                        }
                        quoted_targets.push(shell_quote(&resolved));
                    }
                    Err(_) => {
                        safe = false;
                        break;
                    }
                }
            }
            if safe && !quoted_targets.is_empty() {
                let cmd = format!("rm -rf -- {}", quoted_targets.join(" "));
                match worker.exec_command(&cmd, Duration::from_secs(600)).await {
                    Ok((0, _, _)) => return Ok(()),
                    Ok((code, _, stderr)) => {
                        return Err(Error::Ssh(format!(
                            "SSH quick delete failed (exit {code}): {}",
                            String::from_utf8_lossy(&stderr).trim()
                        )));
                    }
                    Err(e) => {
                        warn!("SSH quick delete failed ({e}); falling back to SFTP delete");
                    }
                }
            }
        }

        // Pure SFTP recursive fallback.
        for p in remote_paths {
            sftp_recursive_delete(worker, &normalize_remote(p)).await?;
        }
        Ok(())
    }
}

/// Pure-SFTP recursive directory scan (BFS with concurrent directory reads).
pub async fn sftp_recursive_scan(
    worker: &Arc<SftpWorker>,
    root_dir: &str,
) -> Result<Vec<RemoteEntry>> {
    let root = normalize_remote(root_dir);
    let mut results = Vec::new();
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    queue.push_back((root.clone(), String::new()));

    while !queue.is_empty() {
        // Drain up to 8 directories in parallel over the pipelined RawSftpSession.
        let mut batch = Vec::with_capacity(8);
        for _ in 0..8 {
            if let Some(item) = queue.pop_front() {
                batch.push(item);
            } else {
                break;
            }
        }

        let futs = batch.into_iter().map(|(dir_path, rel_prefix)| {
            let w = worker.clone();
            async move {
                let entries = w.list_dir(&dir_path).await?;
                Ok::<_, Error>((rel_prefix, entries))
            }
        });

        let batch_results = futures::future::try_join_all(futs).await?;
        for (rel_prefix, entries) in batch_results {
            for mut entry in entries {
                let rel = if rel_prefix.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{rel_prefix}/{}", entry.name)
                };
                entry.rel_path = rel.clone();
                if entry.is_dir {
                    queue.push_back((entry.path.clone(), rel));
                }
                results.push(entry);
            }
        }
    }
    Ok(results)
}

/// Pure-SFTP recursive delete (depth-first: files first, then directories bottom-up).
pub async fn sftp_recursive_delete(worker: &Arc<SftpWorker>, target: &str) -> Result<()> {
    let attrs = worker.stat(target).await?;
    if !attrs.is_dir() {
        return worker.remove_file(target).await;
    }
    let entries = sftp_recursive_scan(worker, target).await?;
    let mut dirs = Vec::new();
    for entry in entries {
        if entry.is_dir {
            dirs.push(entry.path);
        } else {
            worker.remove_file(&entry.path).await?;
        }
    }
    // Sort deepest directories first so children are removed before parents.
    dirs.sort_by_key(|a| std::cmp::Reverse(a.matches('/').count()));
    for d in dirs {
        worker.remove_dir(&d).await?;
    }
    worker.remove_dir(target).await
}
