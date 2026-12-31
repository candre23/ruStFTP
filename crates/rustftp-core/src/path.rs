/// Normalize a remote POSIX path, collapsing `.`, `..`, and duplicate slashes.
/// Preserves leading `/` if present; returns `/` for empty or root paths.
pub fn normalize_remote(path: &str) -> String {
    let cleaned = path.trim().replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for segment in cleaned.split('/') {
        match segment {
            "" | "." => continue,
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// Join a remote POSIX directory and child name safely.
pub fn join_remote(dir: &str, name: &str) -> String {
    let base = normalize_remote(dir);
    let child = name.trim().replace('\\', "/");
    let child = child.trim_start_matches('/');
    if child.is_empty() {
        return base;
    }
    if base == "/" {
        normalize_remote(&format!("/{child}"))
    } else {
        normalize_remote(&format!("{base}/{child}"))
    }
}

/// Return the parent directory of a remote POSIX path.
pub fn parent_remote(path: &str) -> String {
    let norm = normalize_remote(path);
    if norm == "/" {
        return "/".to_string();
    }
    match norm.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => norm[..idx].to_string(),
    }
}

/// Extract the final path component (file or directory name) from a remote POSIX path.
pub fn file_name_remote(path: &str) -> String {
    let norm = normalize_remote(path);
    if norm == "/" {
        return "/".to_string();
    }
    norm.rsplit('/').next().unwrap_or("").to_string()
}

/// Safely POSIX single-quote a string for remote shell execution.
pub fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\"'\"'");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Format a byte count into human-readable units (B, KB, MB, GB, TB).
pub fn fmt_bytes(size: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut n = size as f64;
    for unit in UNITS {
        if n < 1024.0 || unit == "TB" {
            return if unit == "B" {
                format!("{:.0} {}", n, unit)
            } else {
                format!("{:.1} {}", n, unit)
            };
        }
        n /= 1024.0;
    }
    format!("{size} B")
}

/// Format an ETA in seconds into compact human-readable form.
pub fn format_eta(seconds: Option<f64>) -> String {
    let Some(secs) = seconds else {
        return "-".to_string();
    };
    if !secs.is_finite() || secs < 0.0 {
        return "-".to_string();
    }
    let s = secs as u64;
    if s >= 3600 {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

/// Target filesystem OS rules for validating and sanitizing filenames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetOs {
    Windows,
    Posix,
}

impl TargetOs {
    /// Returns the OS rules for the local machine running ruStFTP.
    pub fn local() -> Self {
        #[cfg(windows)]
        {
            Self::Windows
        }
        #[cfg(not(windows))]
        {
            Self::Posix
        }
    }
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Sanitize a single filename or directory component for `target`.
/// Returns `(sanitized_name, was_changed)`.
pub fn sanitize_component(name: &str, target: TargetOs) -> (String, bool) {
    match target {
        TargetOs::Windows => {
            let mut out = String::with_capacity(name.len());
            for ch in name.chars() {
                if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                    || (ch as u32) < 0x20
                {
                    out.push('_');
                } else {
                    out.push(ch);
                }
            }
            // Windows disallows trailing dots or spaces on path components.
            let trimmed = out.trim_end_matches(['.', ' ']);
            let mut cleaned = if trimmed.is_empty() {
                "_".to_string()
            } else {
                trimmed.to_string()
            };
            if is_windows_reserved_name(&cleaned) {
                cleaned.insert(0, '_');
            }
            let changed = cleaned != name;
            (cleaned, changed)
        }
        TargetOs::Posix => {
            let mut out = String::with_capacity(name.len());
            for ch in name.chars() {
                if ch == '\0' || ch == '/' {
                    out.push('_');
                } else {
                    out.push(ch);
                }
            }
            if out.is_empty() || out == "." || out == ".." {
                out = "_".to_string();
            }
            let changed = out != name;
            (out, changed)
        }
    }
}

/// Sanitize every component of a `/` or `\` separated relative path for `target`.
/// Returns `(sanitized_posix_rel_path, was_changed)`.
pub fn sanitize_rel_path(rel_path: &str, target: TargetOs) -> (String, bool) {
    let mut changed = false;
    let mut parts = Vec::new();
    for seg in rel_path.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        let (clean, seg_changed) = sanitize_component(seg, target);
        if seg_changed {
            changed = true;
        }
        parts.push(clean);
    }
    (parts.join("/"), changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_and_join() {
        assert_eq!(normalize_remote(""), "/");
        assert_eq!(normalize_remote("/"), "/");
        assert_eq!(normalize_remote("/a/b/../c//d/"), "/a/c/d");
        assert_eq!(normalize_remote("../../etc/passwd"), "/etc/passwd");
        assert_eq!(join_remote("/", "foo"), "/foo");
        assert_eq!(join_remote("/data/", "sub/file.mkv"), "/data/sub/file.mkv");
        assert_eq!(parent_remote("/data/sub"), "/data");
        assert_eq!(parent_remote("/data"), "/");
        assert_eq!(parent_remote("/"), "/");
    }

    #[test]
    fn test_shell_quote() {
        assert_eq!(shell_quote("simple"), "'simple'");
        assert_eq!(shell_quote("it's a test"), "'it'\"'\"'s a test'");
    }

    #[test]
    fn test_sanitize_windows_and_posix() {
        assert_eq!(
            sanitize_component("Movie: Part 2?.mkv", TargetOs::Windows),
            ("Movie_ Part 2_.mkv".to_string(), true)
        );
        assert_eq!(
            sanitize_component("trailing. ", TargetOs::Windows),
            ("trailing".to_string(), true)
        );
        assert_eq!(
            sanitize_component("CON.txt", TargetOs::Windows),
            ("_CON.txt".to_string(), true)
        );
        assert_eq!(
            sanitize_component("Normal File (2026).mkv", TargetOs::Windows),
            ("Normal File (2026).mkv".to_string(), false)
        );
        assert_eq!(
            sanitize_rel_path("Show: S01/Ep 1: Pilot?.mkv", TargetOs::Windows),
            ("Show_ S01/Ep 1_ Pilot_.mkv".to_string(), true)
        );
        assert_eq!(
            sanitize_component("Movie: Part 2.mkv", TargetOs::Posix),
            ("Movie: Part 2.mkv".to_string(), false)
        );
    }
}
