use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ResolvedRoots {
    pub roots: Vec<PathBuf>,
    #[allow(dead_code)] // Retained for diagnostics — "was this user-supplied?"
    pub user_supplied: bool,
}

pub struct ResolveInput<'a> {
    pub flag: Option<&'a str>,
    pub tokctl_env: Option<&'a str>,
    pub tool_env: Option<&'a str>,
    /// Folders below each `tool_env` directory. Empty means the directory itself.
    pub tool_env_suffixes: &'a [&'a str],
    pub defaults: Vec<PathBuf>,
}

pub(crate) fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn expand(p: &str) -> PathBuf {
    let trimmed = p.trim();
    if trimmed == "~" {
        home_dir()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        PathBuf::from(trimmed)
    }
}

fn split_csv(value: &str) -> Vec<PathBuf> {
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand)
        .collect()
}

pub fn resolve_roots(input: ResolveInput<'_>) -> ResolvedRoots {
    if let Some(flag) = input.flag.filter(|s| !s.trim().is_empty()) {
        return ResolvedRoots {
            roots: split_csv(flag),
            user_supplied: true,
        };
    }
    if let Some(env) = input.tokctl_env.filter(|s| !s.trim().is_empty()) {
        return ResolvedRoots {
            roots: split_csv(env),
            user_supplied: true,
        };
    }
    if let Some(env) = input.tool_env.filter(|s| !s.trim().is_empty()) {
        let parts = split_csv(env);
        let roots = if input.tool_env_suffixes.is_empty() {
            parts
        } else {
            parts
                .iter()
                .flat_map(|part| input.tool_env_suffixes.iter().map(|dir| part.join(dir)))
                .collect()
        };
        return ResolvedRoots {
            roots,
            user_supplied: true,
        };
    }
    ResolvedRoots {
        roots: input.defaults,
        user_supplied: false,
    }
}

pub fn default_claude_roots() -> Vec<PathBuf> {
    let h = home_dir();
    vec![
        h.join(".claude").join("projects"),
        h.join(".config").join("claude").join("projects"),
    ]
}

const CODEX_SESSIONS: &str = "sessions";
const CODEX_ARCHIVED_SESSIONS: &str = "archived_sessions";
/// Folders below the Codex home that hold session logs. Archiving a session moves its log.
pub const CODEX_LOG_DIRS: &[&str] = &[CODEX_SESSIONS, CODEX_ARCHIVED_SESSIONS];

pub fn default_codex_roots() -> Vec<PathBuf> {
    let codex_home = home_dir().join(".codex");
    CODEX_LOG_DIRS
        .iter()
        .map(|dir| codex_home.join(dir))
        .collect()
}

/// Codex creates its archive folder on the first archive, so a missing one is normal
/// when the sessions folder beside it is also a root.
pub fn is_unused_codex_archive(root: &Path, roots: &[PathBuf]) -> bool {
    if root.file_name() != Some(CODEX_ARCHIVED_SESSIONS.as_ref())
        || !root
            .symlink_metadata()
            .is_err_and(|error| error.kind() == ErrorKind::NotFound)
    {
        return false;
    }
    let sessions = root.with_file_name(CODEX_SESSIONS);
    roots.contains(&sessions)
        || sessions
            .canonicalize()
            .is_ok_and(|sessions| roots.contains(&sessions))
}

pub fn default_cursor_roots() -> Vec<PathBuf> {
    vec![
        cursor_sync_cache_dir(),
        home_dir()
            .join(".config")
            .join("tokscale")
            .join("cursor-cache"),
    ]
}

pub fn tokctl_config_dir() -> PathBuf {
    home_dir().join(".config").join("tokctl")
}

pub fn cursor_sync_cache_dir() -> PathBuf {
    tokctl_config_dir().join("cursor-cache")
}

pub fn cursor_credentials_path() -> PathBuf {
    tokctl_config_dir().join("cursor-credentials.json")
}

pub fn tokscale_cursor_credentials_path() -> PathBuf {
    home_dir()
        .join(".config")
        .join("tokscale")
        .join("cursor-credentials.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_wins_over_env() {
        let r = resolve_roots(ResolveInput {
            flag: Some("/tmp/flag"),
            tokctl_env: Some("/tmp/env"),
            tool_env: Some("/tmp/tool"),
            tool_env_suffixes: &["x"],
            defaults: vec![PathBuf::from("/tmp/default")],
        });
        assert!(r.user_supplied);
        assert_eq!(r.roots, vec![PathBuf::from("/tmp/flag")]);
    }

    #[test]
    fn env_used_when_no_flag() {
        let r = resolve_roots(ResolveInput {
            flag: None,
            tokctl_env: Some("/tmp/env1,/tmp/env2"),
            tool_env: None,
            tool_env_suffixes: &[],
            defaults: vec![],
        });
        assert!(r.user_supplied);
        assert_eq!(r.roots.len(), 2);
    }

    #[test]
    fn tool_env_appends_suffix() {
        let r = resolve_roots(ResolveInput {
            flag: None,
            tokctl_env: None,
            tool_env: Some("/tmp/claude"),
            tool_env_suffixes: &["projects"],
            defaults: vec![],
        });
        assert_eq!(r.roots, vec![PathBuf::from("/tmp/claude/projects")]);
    }

    #[test]
    fn defaults_used_when_nothing_supplied() {
        let r = resolve_roots(ResolveInput {
            flag: None,
            tokctl_env: None,
            tool_env: None,
            tool_env_suffixes: &[],
            defaults: vec![PathBuf::from("/tmp/d")],
        });
        assert!(!r.user_supplied);
        assert_eq!(r.roots, vec![PathBuf::from("/tmp/d")]);
    }
}
