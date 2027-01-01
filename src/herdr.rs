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

/// What the pane shows now, with its colour codes.
pub fn screen(pane_id: &str) -> Result<String> {
    herdr(&["agent", "read", pane_id, "--source", "visible", "--format", "ansi"])
}

/// How a run of text is drawn, as far as it matters for telling typed text from a hint.
#[derive(Default, Clone, Copy)]
struct Style {
    faint: bool,
    grey: bool,
    inverse: bool,
}

impl Style {
    fn apply(&mut self, codes: &str) {
        let codes: Vec<u32> = codes.split([';', ':']).map(|c| c.parse().unwrap_or(0)).collect();
        let mut rest = codes.as_slice();
        while let [code, tail @ ..] = rest {
            rest = tail;
            match (*code, tail) {
                (0, _) => *self = Style::default(),
                (2, _) => self.faint = true,
                (22, _) => self.faint = false,
                (7, _) => self.inverse = true,
                (27, _) => self.inverse = false,
                (90, _) => self.grey = true,
                (30..=37 | 39 | 91..=97, _) => self.grey = false,
                (38, [2, r, g, b, tail @ ..]) => {
                    // Black and white are ordinary text colours; what lies between is grey.
                    self.grey = r == g && g == b && (40..=215).contains(r);
                    rest = tail;
                }
                (38, [5, n, tail @ ..]) => {
                    self.grey = matches!(n, 8 | 236..=251);
                    rest = tail;
                }
                (48, [2, _, _, _, tail @ ..]) | (48, [5, _, tail @ ..]) => rest = tail,
                _ => {}
            }
        }
    }
}

/// A screen's lines without colour codes: all their text, and the text that is not a hint. A hint is
/// drawn grey or faint. The cursor is drawn inverse, and may stand on a hint's first letter.
fn lines_and_typed(screen: &str) -> Vec<(String, String)> {
    let mut style = Style::default();
    let mut lines = Vec::new();
    for line in screen.lines() {
        let (mut all, mut typed) = (String::new(), String::new());
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                if chars.next() == Some('[') {
                    let mut codes = String::new();
                    let end = chars.by_ref().find(|c| {
                        let ends = ('@'..='~').contains(c);
                        if !ends {
                            codes.push(*c);
                        }
                        ends
                    });
                    if end == Some('m') {
                        style.apply(&codes);
                    }
                }
                continue;
            }
            all.push(c);
            if !(style.faint || style.grey || style.inverse) {
                typed.push(c);
            }
        }
        lines.push((all, typed));
    }
    lines
}

/// A screen's text without colour codes.
pub fn plain(screen: &str) -> String {
    lines_and_typed(screen).into_iter().map(|(all, _)| all + "\n").collect()
}

/// Whether the agent's input box holds text that was typed and not sent. Claude Code and pi draw the
/// box between the last two ruled lines; on a screen without them nothing can be told, so this says no.
/// Claude Code fills an empty box with a grey example or a suggested prompt, which is no draft.
pub fn has_draft(screen: &str) -> bool {
    let lines = lines_and_typed(screen);
    let mut rules = (0..lines.len()).rev().filter(|i| lines[*i].0.trim_start().starts_with("───"));
    let (Some(bottom), Some(top)) = (rules.next(), rules.next()) else { return false };
    lines[top + 1..bottom].iter().any(|(_, l)| !l.trim().trim_start_matches(['❯', '>']).trim().is_empty())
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
        // As Claude Code draws them: an example in an empty box, without and with the cursor on it.
        let grey = "\u{1b}[0m\u{1b}[38;2;95;95;95m";
        assert!(!has_draft(&pi(&format!("❯\u{a0}{grey}Try \"fix typecheck errors\"\u{1b}[0m"))));
        assert!(!has_draft(&pi("❯\u{a0}\u{1b}[7mT\u{1b}[0m\u{1b}[2mry this\u{1b}[0m")));
        assert!(has_draft(&pi("\u{1b}[0m❯\u{a0}delete the\u{1b}[7m \u{1b}[0m")));
        assert!(has_draft(&pi("❯\u{a0}\u{1b}[38;2;76;76;238m/review\u{1b}[0m")));
        let ruled = format!("\u{1b}[38;2;138;138;138m{rule}\u{1b}[0m");
        assert!(has_draft(&format!("{ruled}\n❯\u{a0}delete the\n{ruled}\n")));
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
