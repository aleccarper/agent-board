use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatKind {
    Named,
    Auto,
    Human,
}

impl SeatKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SeatKind::Named => "named",
            SeatKind::Auto => "auto",
            SeatKind::Human => "human",
        }
    }
}

/// Who is reading and posting. A session the user named keeps its seat across restarts; any other
/// session's seat lasts as long as the session does.
#[derive(Debug, Clone)]
pub struct Seat {
    pub key: String,
    pub name: String,
    pub kind: SeatKind,
}

pub struct SessionRecord {
    pub session_id: String,
    pub name: Option<String>,
    pub user_named: bool,
    pub cwd: PathBuf,
    pub status: String,
    pub interactive: bool,
    pub pid: i64,
}

impl SessionRecord {
    pub fn seat(&self) -> Seat {
        match &self.name {
            Some(name) if self.user_named => Seat {
                key: format!("name:{name}"),
                name: name.clone(),
                kind: SeatKind::Named,
            },
            name => Seat {
                key: format!("sid:{}", self.session_id),
                name: name.clone().unwrap_or_else(|| short_session_name(&self.session_id)),
                kind: SeatKind::Auto,
            },
        }
    }

    pub fn alive(&self) -> bool {
        Path::new(&format!("/proc/{}", self.pid)).exists()
    }
}

fn short_session_name(session_id: &str) -> String {
    format!("session-{}", session_id.chars().take(8).collect::<String>())
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

pub fn session_records() -> Vec<SessionRecord> {
    let Some(dir) = home().map(|h| h.join(".claude/sessions")) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
        .filter_map(|v| {
            Some(SessionRecord {
                session_id: v["sessionId"].as_str()?.to_string(),
                name: v["name"].as_str().filter(|n| !n.trim().is_empty()).map(str::to_string),
                user_named: v["nameSource"].as_str() == Some("user"),
                cwd: PathBuf::from(v["cwd"].as_str().unwrap_or("/")),
                status: v["status"].as_str().unwrap_or("").to_string(),
                interactive: v["kind"].as_str() == Some("interactive"),
                pid: v["pid"].as_i64()?,
            })
        })
        .collect()
}

pub fn session_record(session_id: &str) -> Option<SessionRecord> {
    session_records().into_iter().find(|r| r.session_id == session_id)
}

pub fn live_sessions() -> Vec<SessionRecord> {
    session_records().into_iter().filter(|r| r.interactive && r.alive()).collect()
}

pub fn seat_override_from_env() -> Option<String> {
    std::env::var("AGENT_BOARD_SEAT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn status_override_from_env() -> Option<String> {
    std::env::var("AGENT_BOARD_STATUS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The seat for an explicit override, a session id, or the human at the keyboard when there is none.
pub fn resolve_seat_with_override(session_id: Option<&str>, seat_override: Option<&str>) -> Seat {
    if let Some(name) = seat_override.map(str::trim).filter(|s| !s.is_empty()) {
        return Seat {
            key: format!("name:{name}"),
            name: name.to_string(),
            kind: SeatKind::Named,
        };
    }
    match session_id {
        Some(sid) => session_record(sid).map(|r| r.seat()).unwrap_or_else(|| Seat {
            key: format!("sid:{sid}"),
            name: short_session_name(sid),
            kind: SeatKind::Auto,
        }),
        None => {
            let user = std::env::var("USER").unwrap_or_else(|_| "human".to_string());
            Seat { key: format!("human:{user}"), name: user, kind: SeatKind::Human }
        }
    }
}

/// The board of the repository a directory is in, as its key and name. The key comes from the
/// address of `origin`, so worktrees and separate clones share one board; a repository without an
/// `origin` goes by its git directory.
pub fn repo_board(cwd: &Path) -> Option<(String, String)> {
    let common = cwd.ancestors().find_map(|dir| common_git_dir(&dir.join(".git")))?;
    let common = common.canonicalize().unwrap_or(common);
    if let Some(key) = origin_url_key(&common) {
        let name = key.rsplit('/').next().unwrap_or(&key).to_string();
        return Some((key, name));
    }
    let name = common.parent()?.file_name()?.to_string_lossy().into_owned();
    Some((common.to_string_lossy().into_owned(), name))
}

/// Like `repo_board`, without a key that means something only on this machine.
pub fn repo_board_remote(cwd: &Path) -> Option<(String, String)> {
    let (key, name) = repo_board(cwd)?;
    let key = if key.starts_with('/') { format!("repo:{name}") } else { key };
    Some((key, name))
}

pub fn origin_url_key(common_git: &Path) -> Option<String> {
    let config = std::fs::read_to_string(common_git.join("config")).ok()?;
    let mut in_origin = false;
    for line in config.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_origin = trimmed.eq_ignore_ascii_case("[remote \"origin\"]");
            continue;
        }
        if !in_origin {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else { continue };
        if k.trim().eq_ignore_ascii_case("url") {
            return normalize_git_url(v.trim());
        }
    }
    None
}

fn normalize_git_url(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    for scheme in ["https://", "http://", "ssh://", "git://"] {
        if let Some(rest) = s.strip_prefix(scheme) {
            s = rest;
            break;
        }
    }
    // Drop optional userinfo (user@ or token@) before the host/path separator.
    if let Some((before_at, after_at)) = s.split_once('@')
        && !before_at.contains('/')
    {
        s = after_at;
    }
    let normalized = match s.split_once(':') {
        Some((host, path)) if !host.contains('/') => {
            let first = path.split('/').next().unwrap_or("");
            if !first.is_empty() && first.chars().all(|c| c.is_ascii_digit()) {
                // host:port/org/repo — drop port so SSH and HTTPS clones share a board.
                format!("{host}/{}", path[first.len()..].trim_start_matches('/'))
            } else {
                // SCP syntax: host:org/repo.git
                format!("{host}/{path}")
            }
        }
        _ => s.to_string(),
    };
    let normalized = normalized.trim_end_matches('/');
    let normalized = normalized.strip_suffix(".git").unwrap_or(normalized);
    let normalized = normalized.trim_end_matches('/').to_lowercase();
    (!normalized.is_empty()).then_some(normalized)
}

pub fn hostname() -> String {
    if let Ok(h) = std::env::var("HOSTNAME")
        && !h.trim().is_empty()
    {
        return h.trim().to_string();
    }
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_string())
}

fn common_git_dir(dot_git: &Path) -> Option<PathBuf> {
    if dot_git.is_dir() {
        return Some(dot_git.to_path_buf());
    }
    let text = std::fs::read_to_string(dot_git).ok()?;
    let git_dir = dot_git.parent()?.join(text.trim().strip_prefix("gitdir:")?.trim());
    match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(rel) => Some(git_dir.join(rel.trim())),
        Err(_) => Some(git_dir),
    }
}

/// Names called out with `@name` in a post, lowercased.
pub fn mentions(text: &str) -> Vec<String> {
    let mut found: Vec<String> = text
        .split('@')
        .skip(1)
        .map(|rest| {
            rest.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect::<String>()
                .to_lowercase()
        })
        .filter(|name| !name.is_empty())
        .collect();
    found.sort();
    found.dedup();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_git_origin_urls_consistently() {
        assert_eq!(
            normalize_git_url("https://github.com/org/repo.git").as_deref(),
            Some("github.com/org/repo")
        );
        assert_eq!(
            normalize_git_url("git@github.com:org/repo.git").as_deref(),
            Some("github.com/org/repo")
        );
        assert_eq!(
            normalize_git_url("ssh://git@github.com:2222/org/repo").as_deref(),
            Some("github.com/org/repo")
        );
        assert_eq!(
            normalize_git_url("https://token@github.com/Org/Repo/").as_deref(),
            Some("github.com/org/repo")
        );
    }

    #[test]
    fn clones_of_one_repository_share_a_board() {
        let dir = std::env::temp_dir().join(format!("agent-board-clones-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let clone = |name: &str, origin: Option<&str>| {
            let git = dir.join(name).join(".git");
            std::fs::create_dir_all(&git).unwrap();
            let config = origin.map(|o| format!("[remote \"origin\"]\n\turl = {o}\n")).unwrap_or_default();
            std::fs::write(git.join("config"), config).unwrap();
            repo_board(&dir.join(name)).unwrap()
        };
        let main = clone("game", Some("git@github.com:org/game.git"));
        assert_eq!(main, ("github.com/org/game".to_string(), "game".to_string()));
        assert_eq!(clone("game-shoot", Some("https://github.com/org/game")), main);
        assert_ne!(clone("fork", Some("https://github.com/other/game")).0, main.0);
        let (key, name) = clone("local-only", None);
        assert!(key.ends_with("local-only/.git") && name == "local-only");
        assert_eq!(repo_board_remote(&dir.join("local-only")).unwrap().0, "repo:local-only");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn seat_override_creates_named_seat() {
        let s = resolve_seat_with_override(None, Some(" agy-1 "));
        assert_eq!(s.key, "name:agy-1");
        assert_eq!(s.name, "agy-1");
        assert_eq!(s.kind, SeatKind::Named);

        let s2 = resolve_seat_with_override(Some("abc12345-xyz"), Some("lead"));
        assert_eq!(s2.key, "name:lead");
        assert_eq!(s2.kind, SeatKind::Named);
    }
}
