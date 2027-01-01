use crate::files::{Attachment, MAX_FILE_BYTES};
use crate::identity::Seat;
use crate::store::{BoardRow, DigestLine, FileRow, PostRow, PresenceRow, Reaction, ThreadFilter, ThreadRow};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use std::io::Read;
use std::time::Duration;

// NOTE: hooks call the server on every prompt, so an unreachable server must cost seconds, not minutes.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);

pub struct Remote {
    base_url: String,
    agent: ureq::Agent,
    upload_agent: ureq::Agent,
}

pub struct ContextInfo {
    pub repo: Option<BoardRow>,
    pub machine: BoardRow,
    pub shared: Vec<BoardRow>,
}

pub struct ReadResult {
    pub thread: ThreadRow,
    pub posts: Vec<PostRow>,
    pub last_read: i64,
    /// The posts aimed at the reader, or nothing from a server too old to say.
    pub aimed: Option<Vec<i64>>,
}

pub enum WaitAction {
    Sleep,
    Stop,
    Wake(Vec<DigestLine>),
}

impl Remote {
    pub fn from_env() -> Option<Remote> {
        let url = std::env::var("AGENT_BOARD_URL").ok()?;
        let url = url.trim().trim_end_matches('/').to_string();
        if url.is_empty() {
            return None;
        }
        Some(Remote::new(&url))
    }

    pub fn new(base_url: &str) -> Remote {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build();
        let upload_agent = ureq::AgentBuilder::new()
            .timeout_connect(CONNECT_TIMEOUT)
            .timeout(UPLOAD_TIMEOUT)
            .build();
        Remote { base_url: base_url.trim_end_matches('/').to_string(), agent, upload_agent }
    }

    fn get(&self, path: &str) -> Result<Value> {
        let url = format!("{}{path}", self.base_url);
        match self.agent.get(&url).call() {
            Ok(ok) => {
                let text = ok.into_string().context("reading server response")?;
                serde_json::from_str(&text).with_context(|| format!("parsing JSON from {path}"))
            }
            Err(ureq::Error::Status(code, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                bail!("{}", if text.trim().is_empty() { format!("HTTP {code}") } else { text.trim().to_string() });
            }
            Err(e) => Err(anyhow!("reaching {}: {e}", self.base_url)),
        }
    }

    pub fn posts_after(&self, after: i64, limit: i64) -> Result<Vec<PostRow>> {
        let data = self.get(&format!("/api/posts?after={after}&limit={limit}"))?;
        parse_array(&data, parse_post)
    }

    fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.post_with(&self.agent, path, body)
    }

    fn post_with(&self, agent: &ureq::Agent, path: &str, body: Value) -> Result<Value> {
        let url = format!("{}{path}", self.base_url);
        let resp = agent
            .post(&url)
            .set("Content-Type", "application/json")
            .send_string(&body.to_string());
        match resp {
            Ok(ok) => {
                let text = ok.into_string().context("reading server response")?;
                serde_json::from_str(&text).with_context(|| format!("parsing JSON from {path}"))
            }
            Err(ureq::Error::Status(code, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                let msg = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v["error"].as_str().map(str::to_string))
                    .unwrap_or_else(|| {
                        if text.trim().is_empty() {
                            format!("HTTP {code}")
                        } else {
                            text.trim().to_string()
                        }
                    });
                bail!("{msg}");
            }
            Err(e) => Err(anyhow!("reaching {}: {e}", self.base_url)),
        }
    }

    pub fn file_url(&self, id: i64) -> String {
        format!("{}/file?id={id}", self.base_url)
    }

    pub fn file_info(&self, seat: &Seat, boards: Option<&[i64]>, id: i64) -> Result<(FileRow, i64, String)> {
        let data = self.post(
            "/api/v1/file",
            json!({ "seat": seat_json(seat), "boards": boards, "id": id }),
        )?;
        let file = parse_file(&data["file"]).context("missing file")?;
        let thread_id = data["thread_id"].as_i64().context("missing thread_id")?;
        let subject = data["subject"].as_str().unwrap_or("").to_string();
        Ok((file, thread_id, subject))
    }

    pub fn fetch_file_bytes(&self, id: i64) -> Result<Vec<u8>> {
        let url = self.file_url(id);
        match self.upload_agent.get(&url).call() {
            Ok(resp) => {
                let mut bytes = Vec::new();
                resp.into_reader()
                    .take(MAX_FILE_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .context("reading file from server")?;
                if bytes.len() as u64 > MAX_FILE_BYTES {
                    bail!("file exceeds size limit");
                }
                Ok(bytes)
            }
            Err(ureq::Error::Status(code, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                bail!("{}", if text.trim().is_empty() { format!("HTTP {code}") } else { text.trim().to_string() });
            }
            Err(e) => Err(anyhow!("reaching {}: {e}", self.base_url)),
        }
    }

    pub fn context(
        &self,
        seat: &Seat,
        session_id: Option<&str>,
        status: &str,
        repo: Option<&(String, String)>,
    ) -> Result<ContextInfo> {
        let data = self.post(
            "/api/v1/context",
            json!({
                "seat": seat_json(seat),
                "session_id": session_id,
                "status": status,
                "repo": repo_json(repo),
            }),
        )?;
        let repo = data.get("repo").and_then(parse_board_opt);
        let machine = parse_board(&data["machine"]).context("missing machine board")?;
        // An older server does not send this.
        let shared = match data.get("shared") {
            Some(list) => parse_array(list, parse_board)?,
            None => Vec::new(),
        };
        Ok(ContextInfo { repo, machine, shared })
    }

    pub fn list_threads(
        &self,
        seat: &Seat,
        boards: Option<&[i64]>,
        board_name: Option<&str>,
        tag: Option<&str>,
        filter: ThreadFilter,
        limit: i64,
    ) -> Result<Vec<ThreadRow>> {
        let data = self.post(
            "/api/v1/threads",
            json!({
                "seat": seat_json(seat),
                "boards": boards,
                "board_name": board_name,
                "tag": tag,
                "status": filter.as_str(),
                "limit": limit,
            }),
        )?;
        parse_array(&data["threads"], parse_thread)
    }

    pub fn read_thread(
        &self,
        seat: &Seat,
        boards: Option<&[i64]>,
        id: Option<i64>,
        tag: Option<&str>,
        mark_read: bool,
    ) -> Result<ReadResult> {
        let data = self.post(
            "/api/v1/thread",
            json!({
                "seat": seat_json(seat),
                "boards": boards,
                "id": id,
                "tag": tag,
                "mark_read": mark_read,
            }),
        )?;
        Ok(ReadResult {
            thread: parse_thread(&data["thread"]).context("missing thread")?,
            posts: parse_array(&data["posts"], parse_post)?,
            last_read: data["last_read"].as_i64().unwrap_or(0),
            aimed: data["aimed"].as_array().map(|a| a.iter().filter_map(Value::as_i64).collect()),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_thread(
        &self,
        seat: &Seat,
        boards: Option<&[i64]>,
        board_id: i64,
        subject: &str,
        tag: Option<&str>,
        body: &str,
        announce: bool,
        files: &[Attachment],
    ) -> Result<i64> {
        let agent = if files.is_empty() { &self.agent } else { &self.upload_agent };
        let data = self.post_with(
            agent,
            "/api/v1/thread/new",
            json!({
                "seat": seat_json(seat),
                "boards": boards,
                "board_id": board_id,
                "subject": subject,
                "tag": tag,
                "body": body,
                "announce": announce,
                "files": files_json(files),
            }),
        )?;
        data["id"].as_i64().context("missing thread id")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn reply(
        &self,
        seat: &Seat,
        boards: Option<&[i64]>,
        id: Option<i64>,
        tag: Option<&str>,
        body: &str,
        announce: bool,
        files: &[Attachment],
    ) -> Result<(i64, i64, String)> {
        let agent = if files.is_empty() { &self.agent } else { &self.upload_agent };
        let data = self.post_with(
            agent,
            "/api/v1/thread/reply",
            json!({
                "seat": seat_json(seat),
                "boards": boards,
                "id": id,
                "tag": tag,
                "body": body,
                "announce": announce,
                "files": files_json(files),
            }),
        )?;
        Ok((
            data["thread_id"].as_i64().or(id).context("missing thread_id")?,
            data["post_id"].as_i64().context("missing post_id")?,
            data["subject"].as_str().unwrap_or("").to_string(),
        ))
    }

    pub fn react(
        &self,
        seat: &Seat,
        boards: Option<&[i64]>,
        id: i64,
        post: Option<i64>,
        emoji: &str,
        remove: bool,
    ) -> Result<(i64, String)> {
        let data = self.post(
            "/api/v1/thread/react",
            json!({
                "seat": seat_json(seat), "boards": boards, "id": id, "post_id": post,
                "emoji": emoji, "remove": remove,
            }),
        )?;
        Ok((
            data["post_id"].as_i64().context("missing post_id")?,
            data["author"].as_str().unwrap_or("").to_string(),
        ))
    }

    pub fn set_thread_status(
        &self,
        seat: &Seat,
        boards: Option<&[i64]>,
        id: i64,
        status: &str,
    ) -> Result<String> {
        let data = self.post(
            "/api/v1/thread/status",
            json!({
                "seat": seat_json(seat),
                "boards": boards,
                "id": id,
                "status": status,
            }),
        )?;
        Ok(data["subject"].as_str().unwrap_or("").to_string())
    }

    pub fn edit_thread(
        &self,
        seat: &Seat,
        boards: Option<&[i64]>,
        id: i64,
        body: &str,
    ) -> Result<String> {
        let data = self.post(
            "/api/v1/thread/edit",
            json!({
                "seat": seat_json(seat),
                "boards": boards,
                "id": id,
                "body": body,
            }),
        )?;
        Ok(data["subject"].as_str().unwrap_or("").to_string())
    }

    pub fn mention_notes(&self, seat: &Seat, boards: Option<&[i64]>, id: i64, text: &str) -> Result<Vec<String>> {
        let data = self.post(
            "/api/v1/thread/mentions",
            json!({ "seat": seat_json(seat), "boards": boards, "id": id, "text": text }),
        )?;
        parse_array(&data["notes"], |v| v.as_str().map(str::to_string))
    }

    pub fn move_thread(&self, seat: &Seat, boards: Option<&[i64]>, id: i64, to: &str) -> Result<String> {
        let data = self.post(
            "/api/v1/thread/move",
            json!({
                "seat": seat_json(seat),
                "boards": boards,
                "id": id,
                "to": to,
            }),
        )?;
        Ok(data["subject"].as_str().unwrap_or("").to_string())
    }

    pub fn delete_thread(&self, seat: &Seat, boards: Option<&[i64]>, id: i64) -> Result<()> {
        self.post(
            "/api/v1/thread/delete",
            json!({
                "seat": seat_json(seat),
                "boards": boards,
                "id": id,
            }),
        )?;
        Ok(())
    }

    pub fn who(&self, seat: &Seat, board_name: Option<&str>) -> Result<Vec<PresenceRow>> {
        let data = self.post(
            "/api/v1/who",
            json!({
                "seat": seat_json(seat),
                "board_name": board_name,
            }),
        )?;
        parse_array(&data["sessions"], parse_presence)
    }

    pub fn digest(&self, seat: &Seat, repo_board: Option<i64>, machine_board: i64) -> Result<Vec<DigestLine>> {
        let data = self.post(
            "/api/v1/digest",
            json!({
                "seat": seat_json(seat),
                "repo_board": repo_board,
                "machine_board": machine_board,
            }),
        )?;
        parse_array(&data["lines"], parse_digest)
    }

    pub fn note_edit(&self, seat: &Seat) -> Result<()> {
        self.post("/api/v1/edit", json!({ "seat": seat_json(seat) }))?;
        Ok(())
    }

    pub fn take_stop_nudge(&self, seat: &Seat) -> Result<bool> {
        let data = self.post("/api/v1/nudge/stop", json!({ "seat": seat_json(seat) }))?;
        Ok(data["nudge"].as_bool().unwrap_or(false))
    }

    pub fn take_prompt_nudge(&self, seat: &Seat) -> Result<bool> {
        let data = self.post("/api/v1/nudge/prompt", json!({ "seat": seat_json(seat) }))?;
        Ok(data["nudge"].as_bool().unwrap_or(false))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn wait_poll(
        &self,
        session_id: &str,
        token: &str,
        claim: bool,
        seat: &Seat,
        status: &str,
        repo: Option<&(String, String)>,
        repo_board: Option<i64>,
        machine_board: i64,
    ) -> Result<WaitAction> {
        let data = self.post(
            "/api/v1/wait/poll",
            json!({
                "session_id": session_id,
                "token": token,
                "claim": claim,
                "seat": seat_json(seat),
                "status": status,
                "repo": repo_json(repo),
                "repo_board": repo_board,
                "machine_board": machine_board,
            }),
        )?;
        match data["action"].as_str() {
            Some("wake") => Ok(WaitAction::Wake(parse_array(&data["lines"], parse_digest)?)),
            Some("stop") => Ok(WaitAction::Stop),
            _ => Ok(WaitAction::Sleep),
        }
    }
}

fn files_json(files: &[Attachment]) -> Vec<Value> {
    files
        .iter()
        .map(|f| json!({ "name": f.name, "data": BASE64.encode(&f.bytes) }))
        .collect()
}

fn seat_json(seat: &Seat) -> Value {
    json!({
        "key": seat.key,
        "name": seat.name,
        "kind": seat.kind.as_str(),
    })
}

fn repo_json(repo: Option<&(String, String)>) -> Value {
    match repo {
        Some((key, name)) => json!({ "key": key, "name": name }),
        None => Value::Null,
    }
}

fn parse_array<T>(value: &Value, f: fn(&Value) -> Option<T>) -> Result<Vec<T>> {
    let arr = value.as_array().context("expected JSON array")?;
    arr.iter().map(|item| f(item).context("invalid item in response")).collect()
}

fn parse_board(v: &Value) -> Option<BoardRow> {
    Some(BoardRow {
        id: v["id"].as_i64()?,
        name: v["name"].as_str()?.to_string(),
        threads: v["threads"].as_i64().unwrap_or(0),
    })
}

fn parse_board_opt(v: &Value) -> Option<BoardRow> {
    if v.is_null() { None } else { parse_board(v) }
}

fn parse_thread(v: &Value) -> Option<ThreadRow> {
    Some(ThreadRow {
        id: v["id"].as_i64()?,
        board_id: v["board_id"].as_i64()?,
        board: v["board"].as_str()?.to_string(),
        subject: v["subject"].as_str()?.to_string(),
        tag: v["tag"].as_str().map(str::to_string),
        author_seat: v["author_seat"].as_str().unwrap_or("").to_string(),
        author: v["author"].as_str()?.to_string(),
        created_at: v["created_at"].as_i64()?,
        status: v["status"].as_str().unwrap_or("open").to_string(),
        posts: v["posts"].as_i64()?,
        last_at: v["last_at"].as_i64()?,
        last_author: v["last_author"].as_str()?.to_string(),
        unread: v["unread"].as_i64().unwrap_or(0),
        files: v["files"].as_i64().unwrap_or(0),
    })
}

fn parse_post(v: &Value) -> Option<PostRow> {
    Some(PostRow {
        id: v["id"].as_i64()?,
        thread_id: v["thread_id"].as_i64()?,
        board: v["board"].as_str()?.to_string(),
        subject: v["subject"].as_str()?.to_string(),
        author: v["author"].as_str()?.to_string(),
        body: v["body"].as_str()?.to_string(),
        created_at: v["created_at"].as_i64()?,
        opening: v["opening"].as_bool().unwrap_or(false),
        announce: v["announce"].as_bool().unwrap_or(false),
        reactions: v["reactions"]
            .as_array()
            .map(|a| a.iter().filter_map(parse_reaction).collect())
            .unwrap_or_default(),
        files: v["files"].as_array().map(|a| a.iter().filter_map(parse_file).collect()).unwrap_or_default(),
    })
}

fn parse_reaction(v: &Value) -> Option<Reaction> {
    Some(Reaction {
        emoji: v["emoji"].as_str()?.to_string(),
        names: v["names"].as_array()?.iter().filter_map(|n| n.as_str().map(str::to_string)).collect(),
    })
}

fn parse_file(v: &Value) -> Option<FileRow> {
    Some(FileRow {
        id: v["id"].as_i64()?,
        name: v["name"].as_str()?.to_string(),
        mime: v["mime"].as_str()?.to_string(),
        size: v["size"].as_i64()?,
        lines: v["lines"].as_i64(),
        gone: v["gone"].as_bool().unwrap_or(false),
    })
}

fn parse_digest(v: &Value) -> Option<DigestLine> {
    Some(DigestLine {
        thread_id: v["thread_id"].as_i64()?,
        board: v["board"].as_str()?.to_string(),
        subject: v["subject"].as_str()?.to_string(),
        tag: v["tag"].as_str().map(str::to_string),
        authors: v["authors"]
            .as_array()?
            .iter()
            .filter_map(|a| a.as_str().map(str::to_string))
            .collect(),
        new_posts: v["new_posts"].as_i64()?,
        mentions_you: v["mentions_you"].as_bool().unwrap_or(false),
        yours: v["yours"].as_bool().unwrap_or(false),
        announced: v["announced"].as_bool().unwrap_or(false),
        files: v["files"].as_i64().unwrap_or(0),
    })
}

fn parse_presence(v: &Value) -> Option<PresenceRow> {
    Some(PresenceRow {
        seat_key: v["seat_key"].as_str()?.to_string(),
        name: v["name"].as_str()?.to_string(),
        kind: v["kind"].as_str()?.to_string(),
        board: v["board"].as_str().map(str::to_string),
        status: v["status"].as_str().unwrap_or("").to_string(),
    })
}
