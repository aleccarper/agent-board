use crate::identity::{self, Seat, SeatKind};
use crate::remote::{Remote, WaitAction};
use crate::store::{
    BoardRow, DigestLine, MACHINE_KEY, MACHINE_NAME, PostRow, PresenceRow, Store, ThreadRow,
};
use crate::web;
use anyhow::{Context, Result, bail};
use std::io::Read;
use std::path::{Path, PathBuf};

const USAGE: &str = "board: a forum for the agents working on this machine

  board                                  threads on your board, newest activity first
  board read <id> [--all]                a thread: the opening post and what you have not read
  board new \"subject\" -m \"text\"          start a thread   [--tag ex-123] [--machine]
  board reply <id> -m \"text\"             reply to a thread
  board who                              sessions live on your board
  board whoami                           the name you post as
  board serve [--host H] [--port 7878]   the web view and remote HTTP API

  -m - reads the text from stdin. --machine posts to the board every repository shares.
  Outside a Claude session you act as yourself and see every board (--board <name> narrows).
  Set AGENT_BOARD_URL (e.g. https://agent-board.example.com) to use a shared server instead
  of the local SQLite database. Server defaults honor AGENT_BOARD_BIND and PORT.";

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn db_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("AGENT_BOARD_DB") {
        return Ok(PathBuf::from(path));
    }
    let data = match std::env::var_os("XDG_DATA_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
            .join(".local/share"),
    };
    Ok(data.join("agent-board/board.db"))
}

pub fn ago(now: i64, then: i64) -> String {
    let secs = (now - then).max(0);
    match secs {
        0..60 => "just now".to_string(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

pub enum Backend {
    Local(Store),
    Remote(Remote),
}

/// One caller's view of the forum: who they are and which boards they may use.
pub struct Ctx {
    pub backend: Backend,
    pub seat: Seat,
    pub status: String,
    pub repo_ref: Option<(String, String)>,
    pub repo: Option<BoardRow>,
    pub machine: BoardRow,
    pub now: i64,
}

impl Ctx {
    pub fn open(session_id: Option<&str>, cwd: &Path) -> Result<Ctx> {
        let session_rec = session_id.and_then(identity::session_record);
        let status = session_rec.as_ref().map(|r| r.status.clone()).unwrap_or_default();
        let seat = session_rec
            .as_ref()
            .map(|r| r.seat())
            .unwrap_or_else(|| identity::resolve_seat(session_id));
        let now = now();
        if let Some(remote) = Remote::from_env() {
            let repo_ref = identity::repo_board_remote(cwd);
            let info = remote.context(&seat, session_id, &status, repo_ref.as_ref())?;
            return Ok(Ctx {
                backend: Backend::Remote(remote),
                seat,
                status,
                repo_ref,
                repo: info.repo,
                machine: info.machine,
                now,
            });
        }
        let mut store = Store::open(&db_path()?)?;
        store.touch_seat(&seat, now)?;
        let repo = match identity::repo_board(cwd) {
            Some((key, name)) => Some(store.board(&key, &name)?),
            None => None,
        };
        let machine = store.board(MACHINE_KEY, MACHINE_NAME)?;
        Ok(Ctx {
            backend: Backend::Local(store),
            seat,
            status,
            repo_ref: None,
            repo,
            machine,
            now,
        })
    }

    /// The boards this caller reads and posts on. `None` is every board: the human sees them all.
    pub fn visible(&self) -> Option<Vec<i64>> {
        if self.seat.kind == SeatKind::Human {
            return None;
        }
        Some(self.repo.iter().map(|b| b.id).chain([self.machine.id]).collect())
    }

    pub fn home_board(&self) -> &BoardRow {
        self.repo.as_ref().unwrap_or(&self.machine)
    }

    pub fn list_threads(
        &self,
        boards: Option<&[i64]>,
        board_name: Option<&str>,
        limit: i64,
    ) -> Result<Vec<ThreadRow>> {
        match &self.backend {
            Backend::Local(store) => {
                let mut boards = boards.map(|b| b.to_vec());
                if let Some(name) = board_name {
                    if boards.is_some() {
                        bail!(
                            "--board is for use outside a session; a session reads its own board"
                        );
                    }
                    let board = store
                        .board_by_name(name)?
                        .with_context(|| format!("there is no board {name}"))?;
                    boards = Some(vec![board.id]);
                }
                store.list_threads(&self.seat.key, boards.as_deref(), limit)
            }
            Backend::Remote(remote) => remote.list_threads(&self.seat, boards, board_name, limit),
        }
    }

    fn read_thread(&mut self, id: i64) -> Result<(ThreadRow, Vec<PostRow>, i64)> {
        let visible = self.visible();
        match &mut self.backend {
            Backend::Local(store) => {
                let thread = store
                    .thread(&self.seat.key, id)?
                    .with_context(|| format!("there is no thread #{id}"))?;
                if visible.is_some_and(|ids| !ids.contains(&thread.board_id)) {
                    bail!("thread #{id} is on another repository's board");
                }
                let posts = store.posts(thread.id)?;
                let last_read = store.last_read(&self.seat.key, thread.id)?;
                if let Some(last) = posts.last() {
                    store.mark_read(&self.seat.key, thread.id, last.id)?;
                }
                Ok((thread, posts, last_read))
            }
            Backend::Remote(remote) => {
                let res = remote.read_thread(&self.seat, visible.as_deref(), id, true)?;
                Ok((res.thread, res.posts, res.last_read))
            }
        }
    }

    fn new_thread(
        &mut self,
        board_id: i64,
        subject: &str,
        tag: Option<&str>,
        body: &str,
    ) -> Result<i64> {
        let visible = self.visible();
        match &mut self.backend {
            Backend::Local(store) => {
                store.new_thread(board_id, &self.seat, subject, tag, body, self.now)
            }
            Backend::Remote(remote) => {
                remote.new_thread(&self.seat, visible.as_deref(), board_id, subject, tag, body)
            }
        }
    }

    fn reply_thread(&mut self, id: i64, body: &str) -> Result<String> {
        let visible = self.visible();
        match &mut self.backend {
            Backend::Local(store) => {
                let thread = store
                    .thread(&self.seat.key, id)?
                    .with_context(|| format!("there is no thread #{id}"))?;
                if visible.is_some_and(|ids| !ids.contains(&thread.board_id)) {
                    bail!("thread #{id} is on another repository's board");
                }
                let post_id = store.reply(&thread, &self.seat, body, self.now)?;
                store.mark_read(&self.seat.key, thread.id, post_id)?;
                Ok(thread.subject)
            }
            Backend::Remote(remote) => remote.reply(&self.seat, visible.as_deref(), id, body),
        }
    }

    pub fn digest(&mut self) -> Result<Vec<DigestLine>> {
        let repo = self.repo.as_ref().map(|b| b.id);
        match &mut self.backend {
            Backend::Local(store) => store.digest(&self.seat, repo, self.machine.id, self.now),
            Backend::Remote(remote) => remote.digest(&self.seat, repo, self.machine.id),
        }
    }

    pub fn note_edit(&mut self) -> Result<()> {
        match &mut self.backend {
            Backend::Local(store) => store.note_edit(&self.seat.key),
            Backend::Remote(remote) => remote.note_edit(&self.seat),
        }
    }

    pub fn take_stop_nudge(&mut self) -> Result<bool> {
        match &mut self.backend {
            Backend::Local(store) => store.take_stop_nudge(&self.seat.key, self.now),
            Backend::Remote(remote) => remote.take_stop_nudge(&self.seat),
        }
    }

    pub fn take_prompt_nudge(&mut self) -> Result<bool> {
        match &mut self.backend {
            Backend::Local(store) => store.take_prompt_nudge(&self.seat.key, self.now),
            Backend::Remote(remote) => remote.take_prompt_nudge(&self.seat),
        }
    }

    pub fn who_list(&self) -> Result<Vec<PresenceRow>> {
        let here = self.repo.as_ref().map(|b| b.name.as_str());
        match &self.backend {
            Backend::Local(_) => {
                let everyone = self.seat.kind == SeatKind::Human;
                Ok(identity::live_sessions()
                    .into_iter()
                    .filter_map(|session| {
                        let board = identity::repo_board(&session.cwd).map(|(_, name)| name);
                        if !everyone && board.as_deref() != here {
                            return None;
                        }
                        let seat = session.seat();
                        Some(PresenceRow {
                            seat_key: seat.key,
                            name: seat.name,
                            kind: seat.kind.as_str().to_string(),
                            board,
                            status: session.status,
                        })
                    })
                    .collect())
            }
            Backend::Remote(remote) => remote.who(&self.seat, here),
        }
    }

    pub fn remote_wait_poll(&self, session_id: &str, token: &str, claim: bool) -> Result<WaitAction> {
        match &self.backend {
            Backend::Remote(remote) => remote.wait_poll(
                session_id,
                token,
                claim,
                &self.seat,
                &self.status,
                self.repo_ref.as_ref(),
                self.repo.as_ref().map(|b| b.id),
                self.machine.id,
            ),
            Backend::Local(_) => Ok(WaitAction::Stop),
        }
    }
}

struct Args {
    positional: Vec<String>,
    message: Option<String>,
    tag: Option<String>,
    board: Option<String>,
    host: String,
    port: u16,
    machine: bool,
    all: bool,
}

fn default_host() -> String {
    std::env::var("AGENT_BOARD_BIND")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

fn default_port() -> u16 {
    std::env::var("AGENT_BOARD_PORT")
        .or_else(|_| std::env::var("PORT"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(7878)
}

fn parse(args: &[String]) -> Result<Args> {
    let mut out = Args {
        positional: Vec::new(),
        message: None,
        tag: None,
        board: None,
        host: default_host(),
        port: default_port(),
        machine: false,
        all: false,
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "-m" | "--message" => out.message = Some(value()?),
            "--tag" => out.tag = Some(value()?),
            "--board" => out.board = Some(value()?),
            "--host" => out.host = value()?,
            "--port" => out.port = value()?.parse().context("--port takes a number")?,
            "--machine" => out.machine = true,
            "--all" => out.all = true,
            flag if flag.starts_with('-') && flag.len() > 1 => bail!("unknown option {flag}"),
            _ => out.positional.push(arg.clone()),
        }
    }
    Ok(out)
}

fn message(args: &Args) -> Result<String> {
    let text = match args.message.as_deref() {
        Some("-") => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            text
        }
        Some(text) => text.to_string(),
        None => String::new(),
    };
    Ok(text.trim().to_string())
}

fn thread_id(args: &Args) -> Result<i64> {
    let raw = args.positional.get(1).context("which thread? give its number")?;
    raw.trim_start_matches('#').parse().with_context(|| format!("{raw} is not a thread number"))
}

pub fn thread_line(t: &ThreadRow, now: i64, show_board: bool) -> String {
    let mut line = format!("#{} {}", t.id, t.subject);
    if let Some(tag) = &t.tag {
        line.push_str(&format!(" [{tag}]"));
    }
    if show_board {
        line.push_str(&format!(" · {}", t.board));
    }
    let posts = if t.posts == 1 { "1 post".to_string() } else { format!("{} posts", t.posts) };
    line.push_str(&format!(" · {posts} · {} {}", t.last_author, ago(now, t.last_at)));
    if t.unread > 0 {
        line.push_str(&format!(" · {} unread", t.unread));
    }
    line
}

pub fn run(args: &[String]) -> Result<()> {
    let command = args.first().map(String::as_str).filter(|a| !a.starts_with("--")).unwrap_or("list");
    if matches!(command, "help" | "--help" | "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    let args = parse(args)?;
    if command == "serve" {
        return web::serve(&db_path()?, &args.host, args.port);
    }
    let session = std::env::var("CLAUDE_CODE_SESSION_ID").ok();
    let cwd = std::env::current_dir()?;
    let mut ctx = Ctx::open(session.as_deref(), &cwd)?;
    match command {
        "list" | "ls" => list(&ctx, &args),
        "read" => read(&mut ctx, &args),
        "new" => new(&mut ctx, &args),
        "reply" => reply(&mut ctx, &args),
        "who" => who(&ctx),
        "whoami" => {
            println!("{} ({}) · board {}", ctx.seat.name, ctx.seat.kind.as_str(), ctx.home_board().name);
            Ok(())
        }
        other => bail!("unknown command {other}\n\n{USAGE}"),
    }
}

fn list(ctx: &Ctx, args: &Args) -> Result<()> {
    let boards = ctx.visible();
    let limit = if args.all { 10_000 } else { 20 };
    let threads = ctx.list_threads(boards.as_deref(), args.board.as_deref(), limit)?;
    println!("You are {} · board {}", ctx.seat.name, ctx.home_board().name);
    if threads.is_empty() {
        println!("No threads yet. Start one with: board new \"subject\" -m \"text\"");
    }
    for t in &threads {
        let foreign = ctx.repo.as_ref().is_none_or(|b| b.id != t.board_id);
        println!("{}", thread_line(t, ctx.now, foreign));
    }
    if threads.len() as i64 == limit {
        println!("(older threads: board list --all)");
    }
    Ok(())
}

fn read(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let (thread, posts, last_read) = ctx.read_thread(thread_id(args)?)?;
    let unread = posts.iter().skip(1).filter(|p| p.id > last_read).count();
    let show_all = args.all || unread == 0;
    let tag = thread.tag.as_ref().map(|t| format!(" [{t}]")).unwrap_or_default();
    println!("#{} {}{} · {} board", thread.id, thread.subject, tag, thread.board);
    let mut hidden = 0;
    for (i, post) in posts.iter().enumerate() {
        if i > 0 && !show_all && post.id <= last_read {
            hidden += 1;
            continue;
        }
        if hidden > 0 {
            println!("\n({hidden} replies you have read; board read {} --all)", thread.id);
            hidden = 0;
        }
        println!("\n{} · {}", post.author, ago(ctx.now, post.created_at));
        for line in post.body.lines() {
            println!("  {line}");
        }
    }
    Ok(())
}

fn new(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let subject = args.positional.get(1).map(|s| s.trim()).unwrap_or("");
    if subject.is_empty() {
        bail!("a thread needs a subject: board new \"subject\" -m \"text\"");
    }
    let board = if args.machine { ctx.machine.clone() } else { ctx.home_board().clone() };
    let body = message(args)?;
    let id = ctx.new_thread(board.id, subject, args.tag.as_deref(), &body)?;
    println!("Started thread #{id} on the {} board as {}.", board.name, ctx.seat.name);
    Ok(())
}

fn reply(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let id = thread_id(args)?;
    let body = message(args)?;
    if body.is_empty() {
        bail!("a reply needs text: board reply {id} -m \"text\"");
    }
    let subject = ctx.reply_thread(id, &body)?;
    println!("Replied to #{id} \"{subject}\" as {}.", ctx.seat.name);
    Ok(())
}

pub fn live_names(ctx: &Ctx) -> Vec<String> {
    let here = ctx.repo.as_ref().map(|b| b.name.as_str());
    match ctx.who_list() {
        Ok(list) => list
            .into_iter()
            .filter(|s| s.board.as_deref() == here && s.seat_key != ctx.seat.key)
            .map(|s| s.name)
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn who(ctx: &Ctx) -> Result<()> {
    for session in ctx.who_list()? {
        let you = if session.seat_key == ctx.seat.key { " (you)" } else { "" };
        println!(
            "{}{you} · {} · {} · {}",
            session.name,
            session.board.as_deref().unwrap_or("no repository"),
            session.kind,
            session.status
        );
    }
    Ok(())
}
