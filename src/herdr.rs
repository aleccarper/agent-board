use crate::identity::{self, Seat, SeatKind};
use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;

/// An agent in a herdr pane, as herdr reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub name: Option<String>,
    pub kind: String,
    pub pane_id: String,
    pub cwd: PathBuf,
    pub status: String,
    /// The Claude Code session in the pane, when there is one.
    pub claude_session: Option<String>,
}

impl Agent {
    /// The seat the agent's own `board` commands use, so that it is woken under the name it reads
    /// and posts as. Nothing when that cannot be told yet.
    pub fn seat(&self) -> Option<Seat> {
        if self.kind == "claude" {
            return identity::session_record(self.claude_session.as_deref()?).map(|r| r.seat());
        }
        Some(match &self.name {
            Some(name) => Seat { key: format!("name:{name}"), name: name.clone(), kind: SeatKind::Named },
            None => {
                let pane = self.pane_id.replace(':', "-");
                Seat {
                    key: format!("pane:{}:{}", identity::hostname(), self.pane_id),
                    name: format!("{}-{pane}", self.kind),
                    kind: SeatKind::Auto,
                }
            }
        })
    }

    /// What stays the same while this is one and the same agent, whatever it is called.
    pub fn id(&self) -> String {
        self.claude_session
            .clone()
            .or_else(|| self.name.clone())
            .unwrap_or_else(|| format!("{}:{}", self.kind, self.pane_id))
    }
}

fn parse_agent(item: &Value) -> Option<Agent> {
    let text = |v: &Value| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    // An agent that is still starting has no kind yet, and so no lasting seat.
    let kind = text(&item["agent"])?;
    let session = &item["agent_session"];
    Some(Agent {
        name: text(&item["name"]),
        pane_id: text(&item["pane_id"])?,
        cwd: PathBuf::from(item["cwd"].as_str().unwrap_or(".")),
        status: text(&item["agent_status"]).unwrap_or_else(|| "unknown".to_string()),
        claude_session: (kind == "claude" && session["kind"] == "id").then(|| text(&session["value"])).flatten(),
        kind,
    })
}

fn parse_list(json_text: &str) -> Result<Vec<Agent>> {
    let val: Value = serde_json::from_str(json_text).context("parsing herdr agent list JSON")?;
    let agents = val["result"]["agents"].as_array().context("herdr agent list missing result.agents")?;
    Ok(agents.iter().filter_map(parse_agent).collect())
}

fn herdr(args: &[&str]) -> Result<String> {
    let what = || format!("herdr {}", args.iter().take(2).copied().collect::<Vec<_>>().join(" "));
    let out = Command::new("herdr").args(args).output().with_context(|| format!("running `{}`", what()))?;
    if !out.status.success() {
        return Err(anyhow!("{} failed: {}", what(), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn agents() -> Result<Vec<Agent>> {
    parse_list(&herdr(&["agent", "list"])?)
}

pub fn prompt(pane_id: &str, text: &str) -> Result<()> {
    herdr(&["agent", "prompt", pane_id, text]).map(drop)
}

/// What the pane shows now, as plain text.
pub fn screen(pane_id: &str) -> Result<String> {
    herdr(&["agent", "read", pane_id, "--source", "visible"])
}

/// Whether the agent's input box holds text that was typed and not sent. Claude Code and pi draw the
/// box between the last two ruled lines; on a screen without them nothing can be told, so this says no.
pub fn has_draft(screen: &str) -> bool {
    let lines: Vec<&str> = screen.lines().collect();
    let mut rules = (0..lines.len()).rev().filter(|i| lines[*i].trim_start().starts_with("───"));
    let (Some(bottom), Some(top)) = (rules.next(), rules.next()) else { return false };
    lines[top + 1..bottom].iter().any(|l| !l.trim().trim_start_matches(['❯', '>']).trim().is_empty())
}

pub fn send_keys(pane_id: &str, keys: &str) -> Result<()> {
    herdr(&["agent", "send-keys", pane_id, keys]).map(drop)
}

/// The seat of the agent in the herdr pane this command runs in. Nothing outside herdr, in a pane
/// with no agent, and for Claude Code, which passes on its own session.
pub fn seat_here() -> Option<Seat> {
    let pane = std::env::var("HERDR_PANE_ID").ok().filter(|p| !p.trim().is_empty())?;
    let val: Value = serde_json::from_str(&herdr(&["agent", "get", &pane]).ok()?).ok()?;
    parse_agent(&val["result"]["agent"]).filter(|a| a.kind != "claude")?.seat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_waiting_in_the_input_box_is_a_draft() {
        let rule = "─".repeat(40);
        let pi = |typed: &str| format!(" an answer\n{rule}\n{typed}  \n{rule}\n/home/u\n");
        assert!(!has_draft(&pi("")));
        assert!(has_draft(&pi("delete the")));
        assert!(has_draft(&pi("\n second line")));
        assert!(!has_draft(&pi("❯\u{a0}")));
        assert!(has_draft(&pi("❯\u{a0}delete the")));
        assert!(!has_draft("no box here\n> "));
    }

    #[test]
    fn every_agent_has_a_seat_named_or_not_but_an_unknown_claude_session_has_none() {
        let raw = r#"{"id": "cli:agent:list", "result": {"agents": [
            {"agent": "pi", "agent_status": "idle", "cwd": "/home/u/src", "pane_id": "w1:p1"},
            {"agent": "agy", "name": "agy-1", "agent_status": "working", "cwd": "/home/u/src/bog", "pane_id": "w1:p2"},
            {"agent": "claude", "name": "ds-1", "agent_status": "done", "cwd": "/home/u", "pane_id": "w1:p3",
             "agent_session": {"agent": "claude", "kind": "id", "value": "no-such-session"}}
        ]}}"#;
        let agents = parse_list(raw).unwrap();
        assert_eq!(agents.len(), 3);
        let seats: Vec<_> = agents.iter().map(|a| a.seat().map(|s| (s.name, s.kind))).collect();
        assert_eq!(seats[0], Some(("pi-w1-p1".to_string(), SeatKind::Auto)));
        assert_eq!(seats[1], Some(("agy-1".to_string(), SeatKind::Named)));
        assert_eq!(seats[2], None);
        assert_eq!(agents[1].status, "working");
        assert_eq!(agents[2].id(), "no-such-session");
    }
}
