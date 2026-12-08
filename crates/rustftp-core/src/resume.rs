use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

/// Sidecar state stored alongside `.rustftp.part` files to support crash-safe,
/// multi-part chunk resume on both Windows and Linux.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeManifest {
    pub remote_path: String,
    pub total_size: u64,
    pub remote_mtime: Option<i64>,
    pub chunk_size: u64,
    pub total_chunks: usize,
    /// Bitvec stored as `Vec<u64>` (1 bit per chunk: 1 = completed, 0 = pending).
    pub completed_bits: Vec<u64>,
}

impl ResumeManifest {
    pub fn new(
        remote_path: String,
        total_size: u64,
        remote_mtime: Option<i64>,
        chunk_size: u64,
    ) -> Self {
        let cs = chunk_size.max(1);
        let total_chunks = if total_size == 0 {
            1
        } else {
            total_size.div_ceil(cs) as usize
        };
        let words = total_chunks.div_ceil(64);
        Self {
            remote_path,
            total_size,
            remote_mtime,
            chunk_size: cs,
            total_chunks,
            completed_bits: vec![0u64; words],
        }
    }

    pub fn is_chunk_done(&self, idx: usize) -> bool {
        if idx >= self.total_chunks {
            return false;
        }
        let word = idx / 64;
        let bit = idx % 64;
        self.completed_bits
            .get(word)
            .map(|w| (w & (1u64 << bit)) != 0)
            .unwrap_or(false)
    }

    pub fn mark_chunk_done(&mut self, idx: usize) {
        if idx >= self.total_chunks {
            return;
        }
        let word = idx / 64;
        let bit = idx % 64;
        if let Some(w) = self.completed_bits.get_mut(word) {
            *w |= 1u64 << bit;
        }
    }

    pub fn is_complete(&self) -> bool {
        (0..self.total_chunks).all(|i| self.is_chunk_done(i))
    }

    pub fn chunk_range(&self, idx: usize) -> (u64, u64) {
        let start = (idx as u64) * self.chunk_size;
        let end = (start + self.chunk_size).min(self.total_size);
        (start, end.saturating_sub(start))
    }

    pub fn completed_bytes(&self) -> u64 {
        let mut sum = 0u64;
        for idx in 0..self.total_chunks {
            if self.is_chunk_done(idx) {
                sum += self.chunk_range(idx).1;
            }
        }
        sum
    }

    pub fn pending_chunks(&self) -> Vec<(usize, u64, u64)> {
        let mut out = Vec::new();
        for idx in 0..self.total_chunks {
            if !self.is_chunk_done(idx) {
                let (offset, len) = self.chunk_range(idx);
                out.push((idx, offset, len));
            }
        }
        out
    }

    /// Verify that an existing manifest still matches the current remote file.
    pub fn matches_remote(&self, remote_path: &str, total_size: u64, remote_mtime: Option<i64>) -> bool {
        if self.remote_path != remote_path || self.total_size != total_size {
            return false;
        }
        match (self.remote_mtime, remote_mtime) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }
}

pub fn part_path_for(final_path: &Path) -> PathBuf {
    let mut name = final_path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".rustftp.part");
    final_path.with_file_name(name)
}

pub fn state_path_for(final_path: &Path) -> PathBuf {
    let mut name = final_path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".rustftp.state");
    final_path.with_file_name(name)
}

/// Inspect disk (read-only) for a matching `.rustftp.part` + `.rustftp.state` pair.
/// Returns `(part_path, state_path, manifest, already_initialized_on_disk)` without creating
/// any directories or files yet (lazy initialization happens when a worker actually starts).
pub fn inspect_or_plan_resume(
    final_path: &Path,
    remote_path: &str,
    total_size: u64,
    remote_mtime: Option<i64>,
    chunk_size: u64,
) -> (PathBuf, PathBuf, ResumeManifest, bool) {
    let part = part_path_for(final_path);
    let state = state_path_for(final_path);

    if part.is_file() && state.is_file() {
        if let Ok(text) = fs::read_to_string(&state) {
            if let Ok(manifest) = serde_json::from_str::<ResumeManifest>(&text) {
                if manifest.matches_remote(remote_path, total_size, remote_mtime) {
                    if let Ok(meta) = fs::metadata(&part) {
                        if meta.len() == total_size {
                            return (part, state, manifest, true);
                        }
                    }
                }
            }
        }
    }

    let manifest = ResumeManifest::new(
        remote_path.to_string(),
        total_size,
        remote_mtime,
        chunk_size,
    );
    (part, state, manifest, false)
}

/// Materialize parent directory, pre-allocated `.rustftp.part` file, and initial `.rustftp.state`
/// on disk when a worker actually begins transferring this file.
pub fn init_part_file_on_disk(
    final_path: &Path,
    part_path: &Path,
    state_path: &Path,
    manifest: &ResumeManifest,
) -> Result<File> {
    if let Some(parent) = final_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(part_path)?;
    file.set_len(manifest.total_size)?;
    save_manifest(state_path, manifest)?;
    Ok(file)
}

pub fn save_manifest(state_path: &Path, manifest: &ResumeManifest) -> Result<()> {
    let tmp = state_path.with_extension("state.tmp");
    let json = serde_json::to_string(manifest)?;
    fs::write(&tmp, json)?;
    if fs::rename(&tmp, state_path).is_err() {
        // On Windows, rename fails if target exists; remove then rename.
        let _ = fs::remove_file(state_path);
        fs::rename(&tmp, state_path)?;
    }
    Ok(())
}

/// Atomically finalize a completed `.rustftp.part` file into `final_path` and remove `.rustftp.state`.
pub fn finalize_part_file(part_path: &Path, state_path: &Path, final_path: &Path) -> Result<()> {
    if fs::rename(part_path, final_path).is_err() {
        let _ = fs::remove_file(final_path);
        fs::rename(part_path, final_path)?;
    }
    let _ = fs::remove_file(state_path);
    Ok(())
}

/// Remove `.rustftp.part` and `.rustftp.state` on cancellation.
pub fn cleanup_part_files(final_path: &Path) {
    let _ = fs::remove_file(part_path_for(final_path));
    let _ = fs::remove_file(state_path_for(final_path));
}

/// Cross-platform thread-safe positioned write (`seek_write` on Windows, `write_at` on Unix).
/// Multiple worker threads can write non-overlapping chunk ranges concurrently to the same `File`!
pub fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> Result<()> {
    while !buf.is_empty() {
        let written = platform_write_at(file, buf, offset)?;
        if written == 0 {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole buffer at offset",
            )));
        }
        buf = &buf[written..];
        offset += written as u64;
    }
    Ok(())
}

/// Cross-platform thread-safe positioned read (`seek_read` on Windows, `read_at` on Unix).
pub fn read_at_exact(file: &File, mut buf: &mut [u8], mut offset: u64) -> Result<usize> {
    let mut total = 0usize;
    while !buf.is_empty() {
        let n = platform_read_at(file, buf, offset)?;
        if n == 0 {
            break;
        }
        total += n;
        offset += n as u64;
        let tmp = buf;
        buf = &mut tmp[n..];
    }
    Ok(total)
}

#[cfg(unix)]
fn platform_write_at(file: &File, buf: &[u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.write_at(buf, offset)
}

#[cfg(windows)]
fn platform_write_at(file: &File, buf: &[u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_write(buf, offset)
}

#[cfg(unix)]
fn platform_read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(windows)]
fn platform_read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_manifest_bitmap_and_ranges() {
        let mut m = ResumeManifest::new("/big.mkv".into(), 100, Some(12345), 32);
        assert_eq!(m.total_chunks, 4);
        assert_eq!(m.chunk_range(0), (0, 32));
        assert_eq!(m.chunk_range(1), (32, 32));
        assert_eq!(m.chunk_range(2), (64, 32));
        assert_eq!(m.chunk_range(3), (96, 4));
        assert!(!m.is_complete());
        m.mark_chunk_done(0);
        m.mark_chunk_done(2);
        assert_eq!(m.completed_bytes(), 64);
        assert_eq!(m.pending_chunks(), vec![(1, 32, 32), (3, 96, 4)]);
        m.mark_chunk_done(1);
        m.mark_chunk_done(3);
        assert!(m.is_complete());
        assert_eq!(m.completed_bytes(), 100);
    }
}
