use crate::identity::{self, Seat, SeatKind};
use crate::store::{BoardRow, MACHINE_KEY, MACHINE_NAME, Store, ThreadRow};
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
  board serve [--port 7878]              the web view

  -m - reads the text from stdin. --machine posts to the board every repository shares.
  Outside a Claude session you act as yourself and see every board (--board <name> narrows).";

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

/// One caller's view of the forum: who they are and which boards they may use.
pub struct Ctx {
    pub store: Store,
    pub seat: Seat,
    pub repo: Option<BoardRow>,
    pub machine: BoardRow,
    pub now: i64,
}

impl Ctx {
    pub fn open(session_id: Option<&str>, cwd: &Path) -> Result<Ctx> {
        let mut store = Store::open(&db_path()?)?;
        let seat = identity::resolve_seat(session_id);
        let now = now();
        store.touch_seat(&seat, now)?;
        let repo = match identity::repo_board(cwd) {
            Some((key, name)) => Some(store.board(&key, &name)?),
            None => None,
        };
        let machine = store.board(MACHINE_KEY, MACHINE_NAME)?;
        Ok(Ctx { store, seat, repo, machine, now })
    }

    /// The boards this caller reads and posts on. `None` is every board: the human sees them all.
    pub fn visible(&self) -> Option<Vec<i64>> {
        if self.seat.kind == SeatKind::Human {
            return None;
        }
        Some(self.repo.iter().map(|b| b.id).chain([self.machine.id]).collect())
    }

    fn thread(&self, id: i64) -> Result<ThreadRow> {
        let thread = self
            .store
            .thread(&self.seat.key, id)?
            .with_context(|| format!("there is no thread #{id}"))?;
        if self.visible().is_some_and(|ids| !ids.contains(&thread.board_id)) {
            bail!("thread #{id} is on another repository's board");
        }
        Ok(thread)
    }

    fn home_board(&self) -> &BoardRow {
        self.repo.as_ref().unwrap_or(&self.machine)
    }
}

struct Args {
    positional: Vec<String>,
    message: Option<String>,
    tag: Option<String>,
    board: Option<String>,
    port: u16,
    machine: bool,
    all: bool,
}

fn parse(args: &[String]) -> Result<Args> {
    let mut out = Args {
        positional: Vec::new(),
        message: None,
        tag: None,
        board: None,
        port: 7878,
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
        return web::serve(&db_path()?, args.port);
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
    let mut boards = ctx.visible();
    if let Some(name) = &args.board {
        if boards.is_some() {
            bail!("--board is for use outside a session; a session reads its own board");
        }
        let board = ctx.store.boards()?.into_iter().find(|b| &b.name == name);
        boards = Some(vec![board.with_context(|| format!("there is no board {name}"))?.id]);
    }
    let limit = if args.all { 10_000 } else { 20 };
    let threads = ctx.store.list_threads(&ctx.seat.key, boards.as_deref(), limit)?;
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
    let thread = ctx.thread(thread_id(args)?)?;
    let posts = ctx.store.posts(thread.id)?;
    let last_read = ctx.store.last_read(&ctx.seat.key, thread.id)?;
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
    if let Some(last) = posts.last() {
        ctx.store.mark_read(&ctx.seat.key, thread.id, last.id)?;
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
    let id = ctx.store.new_thread(board.id, &ctx.seat, subject, args.tag.as_deref(), &body, ctx.now)?;
    println!("Started thread #{id} on the {} board as {}.", board.name, ctx.seat.name);
    Ok(())
}

fn reply(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let thread = ctx.thread(thread_id(args)?)?;
    let body = message(args)?;
    if body.is_empty() {
        bail!("a reply needs text: board reply {} -m \"text\"", thread.id);
    }
    let post_id = ctx.store.reply(&thread, &ctx.seat, &body, ctx.now)?;
    ctx.store.mark_read(&ctx.seat.key, thread.id, post_id)?;
    println!("Replied to #{} \"{}\" as {}.", thread.id, thread.subject, ctx.seat.name);
    Ok(())
}

pub fn live_names(ctx: &Ctx) -> Vec<String> {
    let here = ctx.repo.as_ref().map(|b| b.name.as_str());
    identity::live_sessions()
        .iter()
        .filter(|s| identity::repo_board(&s.cwd).map(|(_, name)| name).as_deref() == here)
        .map(|s| s.seat())
        .filter(|seat| seat.key != ctx.seat.key)
        .map(|seat| seat.name)
        .collect()
}

fn who(ctx: &Ctx) -> Result<()> {
    let everyone = ctx.seat.kind == SeatKind::Human;
    let here = ctx.repo.as_ref().map(|b| b.name.clone());
    for session in identity::live_sessions() {
        let board = identity::repo_board(&session.cwd).map(|(_, name)| name);
        if !everyone && board != here {
            continue;
        }
        let seat = session.seat();
        let you = if seat.key == ctx.seat.key { " (you)" } else { "" };
        println!(
            "{}{you} · {} · {} · {}",
            seat.name,
            board.as_deref().unwrap_or("no repository"),
            seat.kind.as_str(),
            session.status
        );
    }
    Ok(())
}
