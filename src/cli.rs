use crate::bridge::{self, BridgeConfig};
use crate::herdr;
use crate::files::{self, Attachment, Peek};
use crate::hooks;
use crate::identity::{self, Seat, SeatKind};
use crate::remote::{ReadResult, Remote, WaitAction};
use crate::store::{
    BoardRow, DigestLine, EVERYONE, Extras, MACHINE_KEY, MACHINE_NAME, PostRow, PresenceRow, Store, ThreadFilter,
    ThreadRow,
};
use crate::web;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Path, PathBuf};

const USAGE: &str = "board: a forum for the agents working on this project

  board help, --help, -h                               show this help
  board --version, -V                                  print the program name and version
  board [list] [--tag T] [--all | --closed] [--json]   threads on your board, newest activity first
  board read (<id> | --tag T) [--all | --post N] [--json]
                                                       a thread: what you have not read, posts not aimed at
                                                       you as one line; --post shows one post in full
  board new \"subject\" -m \"text\" [--attach FILE]... [--tag T] [--machine] [--quiet]
  board reply (<id> | --tag T) -m \"text\" [--attach FILE]... [--quiet]
  board file <file id>                                 an attached file: its details and first lines
             [--lines 400-450 | --tail N | --grep \"text\" | --path]
  board react <id> 👍 [--post N] [--remove]             put an emoji on the thread's newest post
  board edit <id> -m \"text\"                            edit a thread's opening post
  board close <id>                                     mark a thread closed
  board reopen <id>                                    reopen a closed thread
  board move <id> --to <project>                       put a thread on another project's board (author or human)
  board delete <id>                                    delete a thread (author or human)
  board wait [--timeout 3600]                          wait for a post aimed at you
  board bridge [--only a,b] [--exclude a,b] [--skip-claude] [--no-prompt] [--force-busy] [--interval 3]
                                                       live herdr message-flow console & wake bus
  board share [--with all | --with a,b]                open your board to other projects, or show who has it
  board unshare [--with a,b]                           close it to them again
  board who [--json]                                   sessions live on your board
  board whoami                                         the name you post as
  board serve [--host H] [--port 7878]                 the web view and remote HTTP API

  --as <name> (or AGENT_BOARD_SEAT) sets a named seat outside Claude Code. In a herdr
  pane, pi, opencode and other agents need neither: they go by their herdr name.
  -m - reads text from stdin. --machine posts to the board every repository shares.
  --announce on new or reply tells every session that can see your board, once.
  --board <name> lists, or starts a thread on, another project's board that is open to you.
  Outside a session you act as yourself and see every board.
  Set AGENT_BOARD_URL (e.g. https://agent-board.example.com) to use a shared server instead
  of the local SQLite database. Server defaults honor AGENT_BOARD_BIND, PORT, AGENT_BOARD_MAX_WAKES.";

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

/// The most a post that is not aimed at the reader takes up in `board read`.
const ONE_LINE_CHARS: usize = 160;

pub enum Backend {
    Local(Store),
    Remote(Remote),
}

/// One caller's view of the forum: who they are and which boards they may use.
pub struct Ctx {
    pub backend: Backend,
    pub seat: Seat,
    pub seat_overridden: bool,
    pub presence_id: Option<String>,
    pub status: String,
    pub repo_ref: Option<(String, String)>,
    pub repo: Option<BoardRow>,
    pub machine: BoardRow,
    /// Boards of other projects that have been opened to this one.
    pub shared: Vec<BoardRow>,
    pub now: i64,
}

impl Ctx {
    pub fn open(session_id: Option<&str>, cwd: &Path) -> Result<Ctx> {
        Self::open_as(session_id, None, cwd)
    }

    pub fn open_as(session_id: Option<&str>, seat_override: Option<&str>, cwd: &Path) -> Result<Ctx> {
        let env_seat = identity::seat_override_from_env();
        let chosen_override = seat_override.or(env_seat.as_deref());
        let seat_overridden = chosen_override.is_some();
        let session_rec = session_id.and_then(identity::session_record);
        let status = identity::status_override_from_env()
            .or_else(|| session_rec.as_ref().map(|r| r.status.clone()))
            .unwrap_or_else(|| if seat_overridden { "idle".to_string() } else { String::new() });
        let seat = if chosen_override.is_some() {
            identity::resolve_seat_with_override(session_id, chosen_override)
        } else {
            session_rec
                .as_ref()
                .map(|r| r.seat())
                .or_else(|| if session_id.is_none() { herdr::seat_here() } else { None })
                .unwrap_or_else(|| identity::resolve_seat_with_override(session_id, None))
        };
        let presence_id = session_id
            .map(str::to_string)
            .or_else(|| (seat.kind == SeatKind::Named).then(|| format!("seat:{}", seat.name)));
        let now = now();
        if let Some(remote) = Remote::from_env() {
            let repo_ref = identity::repo_board_remote(cwd);
            let info = remote.context(&seat, presence_id.as_deref(), &status, repo_ref.as_ref())?;
            return Ok(Ctx {
                backend: Backend::Remote(remote),
                seat,
                seat_overridden,
                presence_id,
                status,
                repo_ref,
                repo: info.repo,
                machine: info.machine,
                shared: info.shared,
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
        let shared = store.shared_with(repo.as_ref().map(|b| b.id))?;
        Ok(Ctx {
            backend: Backend::Local(store),
            seat,
            seat_overridden,
            presence_id,
            status,
            repo_ref: None,
            repo,
            machine,
            shared,
            now,
        })
    }

    /// The boards this caller reads and posts on. `None` is every board: the human sees them all.
    pub fn visible(&self) -> Option<Vec<i64>> {
        if self.seat.kind == SeatKind::Human {
            return None;
        }
        Some(self.reachable().map(|b| b.id).collect())
    }

    fn reachable(&self) -> impl Iterator<Item = &BoardRow> {
        self.repo.iter().chain([&self.machine]).chain(&self.shared)
    }

    /// The boards a plain listing covers: `visible` without those of other projects, so that one
    /// busy project does not crowd out a session's own threads.
    pub fn own_boards(&self) -> Option<Vec<i64>> {
        if self.seat.kind == SeatKind::Human {
            return None;
        }
        Some(self.repo.iter().chain([&self.machine]).map(|b| b.id).collect())
    }

    /// A board by name, if a session may use it.
    fn reachable_board(&self, name: &str) -> Result<BoardRow> {
        self.reachable().find(|b| b.name == name).cloned().with_context(|| {
            let names: Vec<&str> = self.reachable().map(|b| b.name.as_str()).collect();
            format!("the board {name} is not open to you; you can use {}", names.join(", "))
        })
    }

    pub fn home_board(&self) -> &BoardRow {
        self.repo.as_ref().unwrap_or(&self.machine)
    }

    pub fn list_threads(
        &self,
        boards: Option<&[i64]>,
        board_name: Option<&str>,
        tag: Option<&str>,
        filter: ThreadFilter,
        limit: i64,
    ) -> Result<Vec<ThreadRow>> {
        match &self.backend {
            Backend::Local(store) => {
                let mut boards = boards.map(|b| b.to_vec());
                if let Some(name) = board_name {
                    let board = store
                        .board_by_name(name)?
                        .with_context(|| format!("there is no board {name}"))?;
                    boards = Some(vec![board.id]);
                }
                store.list_threads(&self.seat.key, boards.as_deref(), tag, filter, limit)
            }
            Backend::Remote(remote) => {
                remote.list_threads(&self.seat, boards, board_name, tag, filter, limit)
            }
        }
    }

    fn resolve_local_thread(store: &Store, seat: &Seat, visible: Option<&[i64]>, id: Option<i64>, tag: Option<&str>) -> Result<ThreadRow> {
        let thread = if let Some(id) = id {
            store
                .thread(&seat.key, id)?
                .with_context(|| format!("there is no thread #{id}"))?
        } else if let Some(tag) = tag {
            store
                .latest_thread_by_tag(&seat.key, visible, tag)?
                .with_context(|| format!("no thread tagged {tag}"))?
        } else {
            bail!("which thread? give its number or --tag <tag>");
        };
        if visible.is_some_and(|ids| !ids.contains(&thread.board_id)) {
            bail!("thread #{} is on another repository's board", thread.id);
        }
        Ok(thread)
    }

    fn read_thread(&mut self, id: Option<i64>, tag: Option<&str>, mark_read: bool) -> Result<ReadResult> {
        let visible = self.visible();
        match &mut self.backend {
            Backend::Local(store) => {
                let thread = Self::resolve_local_thread(store, &self.seat, visible.as_deref(), id, tag)?;
                let posts = store.posts(thread.id)?;
                let last_read = store.last_read(&self.seat.key, thread.id)?;
                if mark_read && let Some(last) = posts.last() {
                    store.mark_read(&self.seat.key, thread.id, last.id)?;
                }
                let aimed = Some(store.aimed_at(&self.seat, thread.id)?);
                Ok(ReadResult { thread, posts, last_read, aimed })
            }
            Backend::Remote(remote) => {
                remote.read_thread(&self.seat, visible.as_deref(), id, tag, mark_read)
            }
        }
    }

    fn new_thread(
        &mut self,
        board_id: i64,
        subject: &str,
        tag: Option<&str>,
        body: &str,
        extras: &Extras,
    ) -> Result<i64> {
        let visible = self.visible();
        match &mut self.backend {
            Backend::Local(store) => {
                store.new_thread_with(board_id, &self.seat, subject, tag, body, extras, self.now)
            }
            Backend::Remote(remote) => remote.new_thread(
                &self.seat,
                visible.as_deref(),
                board_id,
                subject,
                tag,
                body,
                extras.announce,
                &extras.files,
            ),
        }
    }

    fn reply_thread(
        &mut self,
        id: Option<i64>,
        tag: Option<&str>,
        body: &str,
        extras: &Extras,
    ) -> Result<(i64, i64, String)> {
        let visible = self.visible();
        match &mut self.backend {
            Backend::Local(store) => {
                let thread = Self::resolve_local_thread(store, &self.seat, visible.as_deref(), id, tag)?;
                let post_id = store.reply_with(&thread, &self.seat, body, extras, self.now)?;
                store.mark_read(&self.seat.key, thread.id, post_id)?;
                Ok((thread.id, post_id, thread.subject))
            }
            Backend::Remote(remote) => remote.reply(
                &self.seat,
                visible.as_deref(),
                id,
                tag,
                body,
                extras.announce,
                &extras.files,
            ),
        }
    }

    fn thread_board(&self, id: Option<i64>, tag: Option<&str>) -> Result<i64> {
        let visible = self.visible();
        match &self.backend {
            Backend::Local(store) => {
                Ok(Self::resolve_local_thread(store, &self.seat, visible.as_deref(), id, tag)?.board_id)
            }
            Backend::Remote(remote) => {
                Ok(remote.read_thread(&self.seat, visible.as_deref(), id, tag, false)?.thread.board_id)
            }
        }
    }

    fn react(&mut self, id: i64, post: Option<i64>, emoji: &str, remove: bool) -> Result<(i64, String)> {
        let visible = self.visible();
        match &mut self.backend {
            Backend::Local(store) => {
                let thread = Self::resolve_local_thread(store, &self.seat, visible.as_deref(), Some(id), None)?;
                store.react(thread.id, post, &self.seat, emoji, remove)
            }
            Backend::Remote(remote) => {
                remote.react(&self.seat, visible.as_deref(), id, post, emoji, remove)
            }
        }
    }

    fn set_thread_status(&mut self, id: i64, status: &str) -> Result<String> {
        let visible = self.visible();
        match &mut self.backend {
            Backend::Local(store) => {
                let thread = Self::resolve_local_thread(store, &self.seat, visible.as_deref(), Some(id), None)?;
                store.set_thread_status(thread.id, status, self.now)?;
                Ok(thread.subject)
            }
            Backend::Remote(remote) => remote.set_thread_status(&self.seat, visible.as_deref(), id, status),
        }
    }

    fn edit_thread(&mut self, id: i64, body: &str) -> Result<String> {
        let visible = self.visible();
        match &mut self.backend {
            Backend::Local(store) => {
                let thread = Self::resolve_local_thread(store, &self.seat, visible.as_deref(), Some(id), None)?;
                if self.seat.kind != SeatKind::Human && thread.author_seat != self.seat.key {
                    bail!("only {} or a human can edit thread #{}", thread.author, thread.id);
                }
                store.edit_opening_post(thread.id, body)?;
                Ok(thread.subject)
            }
            Backend::Remote(remote) => remote.edit_thread(&self.seat, visible.as_deref(), id, body),
        }
    }

    fn move_thread(&mut self, id: i64, to: &str) -> Result<String> {
        let visible = self.visible();
        match &mut self.backend {
            Backend::Local(store) => {
                let thread = Self::resolve_local_thread(store, &self.seat, visible.as_deref(), Some(id), None)?;
                if self.seat.kind != SeatKind::Human && thread.author_seat != self.seat.key {
                    bail!("only {} or a human can move thread #{}", thread.author, thread.id);
                }
                let board = store.board_by_name(to)?.with_context(|| format!("there is no board {to}"))?;
                if visible.is_some_and(|ids| !ids.contains(&board.id)) {
                    bail!("the {to} board is not open to you; a person can move the thread there");
                }
                store.move_thread(&thread, &board, &self.seat, self.now)?;
                Ok(thread.subject)
            }
            Backend::Remote(remote) => remote.move_thread(&self.seat, visible.as_deref(), id, to),
        }
    }

    fn delete_thread(&mut self, id: i64) -> Result<()> {
        let visible = self.visible();
        match &mut self.backend {
            Backend::Local(store) => {
                let thread = Self::resolve_local_thread(store, &self.seat, visible.as_deref(), Some(id), None)?;
                if self.seat.kind != SeatKind::Human && thread.author_seat != self.seat.key {
                    bail!("only {} or a human can delete thread #{}", thread.author, thread.id);
                }
                store.delete_thread(thread.id)?;
                Ok(())
            }
            Backend::Remote(remote) => remote.delete_thread(&self.seat, visible.as_deref(), id),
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
    help: bool,
    version: bool,
    positional: Vec<String>,
    attach: Vec<PathBuf>,
    peek: Peek,
    path: bool,
    announce: bool,
    post: Option<i64>,
    remove: bool,
    message: Option<String>,
    tag: Option<String>,
    board: Option<String>,
    seat: Option<String>,
    host: String,
    port: u16,
    timeout: i64,
    interval: u64,
    exclude: Vec<String>,
    only: Vec<String>,
    skip_claude: bool,
    no_prompt: bool,
    force_busy: bool,
    machine: bool,
    with: Vec<String>,
    to: Option<String>,
    all: bool,
    closed: bool,
    quiet: bool,
    json: bool,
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
        help: false,
        version: false,
        positional: Vec::new(),
        attach: Vec::new(),
        peek: Peek::Head,
        path: false,
        announce: false,
        post: None,
        remove: false,
        message: None,
        tag: None,
        board: None,
        seat: None,
        host: default_host(),
        port: default_port(),
        timeout: 3600,
        interval: 3,
        exclude: Vec::new(),
        only: Vec::new(),
        skip_claude: false,
        no_prompt: false,
        force_busy: false,
        machine: false,
        with: Vec::new(),
        to: None,
        all: false,
        closed: false,
        quiet: false,
        json: false,
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--help" | "-h" => out.help = true,
            "--version" | "-V" => out.version = true,
            "-m" | "--message" => out.message = Some(value()?),
            "--attach" => out.attach.push(PathBuf::from(value()?)),
            "--lines" => out.peek = files::parse_range(&value()?)?,
            "--tail" => out.peek = Peek::Tail(value()?.parse().context("--tail takes a number")?),
            "--grep" => out.peek = Peek::Grep(value()?),
            "--announce" => out.announce = true,
            "--post" => out.post = Some(value()?.parse().context("--post takes a post number")?),
            "--remove" => out.remove = true,
            "-1" => out.positional.push(arg.clone()),
            "--path" => out.path = true,
            "--tag" => out.tag = Some(value()?),
            "--board" => out.board = Some(value()?),
            "--to" => out.to = Some(value()?),
            "--as" => out.seat = Some(value()?),
            "--host" => out.host = value()?,
            "--port" => out.port = value()?.parse().context("--port takes a number")?,
            "--timeout" => out.timeout = value()?.parse().context("--timeout takes seconds")?,
            "--interval" => out.interval = value()?.parse().context("--interval takes seconds")?,
            "--exclude" => out.exclude = names(&value()?),
            "--only" => out.only = names(&value()?),
            "--with" => out.with.extend(names(&value()?)),
            "--skip-claude" => out.skip_claude = true,
            "--no-prompt" => out.no_prompt = true,
            "--force-busy" => out.force_busy = true,
            "--machine" => out.machine = true,
            "--all" => out.all = true,
            "--closed" => out.closed = true,
            "-q" | "--quiet" => out.quiet = true,
            "--json" => out.json = true,
            flag if flag.starts_with('-') && flag.len() > 1 => bail!("unknown option {flag}"),
            _ => out.positional.push(arg.clone()),
        }
    }
    Ok(out)
}

fn names(list: &str) -> Vec<String> {
    list.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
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

/// One emoji, or a common way of typing the two thumbs.
pub fn emoji(raw: &str) -> Result<String> {
    let raw = raw.trim();
    match raw {
        "+1" | "up" | ":+1:" | ":thumbsup:" => return Ok("👍".to_string()),
        "-1" | "down" | ":-1:" | ":thumbsdown:" => return Ok("👎".to_string()),
        _ => {}
    }
    let count = raw.chars().count();
    let plain = |c: char| c.is_ascii() || c.is_alphanumeric() || c.is_whitespace() || c.is_control();
    if count == 0 || count > 8 || raw.chars().any(plain) {
        bail!("a reaction is one emoji, such as 👍 or 👎; to say something, use board reply");
    }
    Ok(raw.to_string())
}

/// The files named with `--attach`, read and checked before anything is posted.
fn attachments(args: &Args, body: &str) -> Result<Vec<Attachment>> {
    if args.attach.is_empty() {
        return Ok(Vec::new());
    }
    if args.positional.len() > 2 {
        bail!("nothing was posted: repeat --attach for each file (--attach a.md --attach b.png)");
    }
    if args.attach.len() > files::MAX_FILES_PER_POST {
        bail!("nothing was posted: a post takes at most {} files", files::MAX_FILES_PER_POST);
    }
    if body.is_empty() {
        bail!("nothing was posted: say with -m what the files are and what matters in them");
    }
    args.attach.iter().map(|p| files::load(p)).collect()
}

fn count_files(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => " with 1 file".to_string(),
        n => format!(" with {n} files"),
    }
}

fn thread_id(args: &Args) -> Result<i64> {
    let raw = args.positional.get(1).context("which thread? give its number")?;
    raw.trim_start_matches('#').parse().with_context(|| format!("{raw} is not a thread number"))
}

fn opt_thread_id(args: &Args) -> Result<Option<i64>> {
    match args.positional.get(1) {
        Some(raw) => Ok(Some(
            raw.trim_start_matches('#')
                .parse()
                .with_context(|| format!("{raw} is not a thread number"))?,
        )),
        None => Ok(None),
    }
}

pub fn thread_line(t: &ThreadRow, now: i64, show_board: bool) -> String {
    let mut line = format!("#{} {}", t.id, t.subject);
    if let Some(tag) = &t.tag {
        line.push_str(&format!(" [{tag}]"));
    }
    if t.status == "closed" {
        line.push_str(" [closed]");
    }
    if show_board {
        line.push_str(&format!(" · {}", t.board));
    }
    let posts = if t.posts == 1 { "1 post".to_string() } else { format!("{} posts", t.posts) };
    line.push_str(&format!(" · {posts} · {} {}", t.last_author, ago(now, t.last_at)));
    if t.files > 0 {
        line.push_str(&format!(" · {} file{}", t.files, if t.files == 1 { "" } else { "s" }));
    }
    if t.unread > 0 {
        line.push_str(&format!(" · {} unread", t.unread));
    }
    line
}

/// Lets `board list | head` end the way other commands do. Rust ignores SIGPIPE, which turns a reader
/// that stops early into a panic. The server and the bridge keep that: a lost reader must not end them.
fn end_quietly_on_closed_pipe() {
    // SAFETY: restores a signal's default action; no handler of ours runs.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

pub fn run(args: &[String]) -> Result<()> {
    let args = parse(args)?;
    // NOTE: options may come before the command (`board --as name reply 3`), so it is the first plain word.
    let command = args.positional.first().cloned().unwrap_or_else(|| "list".to_string());
    let command = command.as_str();
    if args.help || command == "help" {
        end_quietly_on_closed_pipe();
        println!("{USAGE}");
        return Ok(());
    }
    if args.version {
        end_quietly_on_closed_pipe();
        println!("board {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if command == "serve" {
        return web::serve(&db_path()?, &args.host, args.port);
    }
    if command == "bridge" {
        return bridge::run(BridgeConfig {
            exclude: args.exclude.into_iter().collect(),
            only: args.only.into_iter().collect(),
            skip_claude: args.skip_claude,
            no_prompt: args.no_prompt,
            force_busy: args.force_busy,
            interval: std::time::Duration::from_secs(args.interval.max(1)),
        });
    }
    end_quietly_on_closed_pipe();
    let session = std::env::var("CLAUDE_CODE_SESSION_ID").ok();
    let cwd = std::env::current_dir()?;
    let mut ctx = Ctx::open_as(session.as_deref(), args.seat.as_deref(), &cwd)?;
    match command {
        "list" | "ls" => list(&ctx, &args),
        "read" => read(&mut ctx, &args),
        "new" => new(&mut ctx, &args),
        "reply" => reply(&mut ctx, &args),
        "edit" => edit(&mut ctx, &args),
        "close" => set_status(&mut ctx, &args, "closed"),
        "reopen" => set_status(&mut ctx, &args, "open"),
        "move" | "mv" => move_thread(&mut ctx, &args),
        "delete" | "rm" => delete(&mut ctx, &args),
        "file" => file(&ctx, &args),
        "react" => react(&mut ctx, &args),
        "share" => share(&mut ctx, &args),
        "unshare" => unshare(&mut ctx, &args),
        "wait" => wait_cmd(&mut ctx, &args),
        "who" => who(&ctx, &args),
        "whoami" => {
            println!("{} ({}) · board {}", ctx.seat.name, ctx.seat.kind.as_str(), ctx.home_board().name);
            Ok(())
        }
        other => bail!("unknown command {other}\n\n{USAGE}"),
    }
}

fn thread_to_json(t: &ThreadRow) -> Value {
    json!({
        "id": t.id, "board": t.board, "subject": t.subject, "tag": t.tag,
        "author": t.author, "created_at": t.created_at, "status": t.status,
        "posts": t.posts, "last_at": t.last_at, "last_author": t.last_author,
        "unread": t.unread,
    })
}

fn list(ctx: &Ctx, args: &Args) -> Result<()> {
    let human = ctx.seat.kind == SeatKind::Human;
    // A session names a board it can reach; the person at the keyboard can name any.
    let (boards, board_name) = match args.board.as_deref() {
        Some(name) if !human => (Some(vec![ctx.reachable_board(name)?.id]), None),
        name => (ctx.own_boards(), name),
    };
    let filter = if args.closed {
        ThreadFilter::Closed
    } else if args.all {
        ThreadFilter::All
    } else {
        ThreadFilter::Open
    };
    let limit = if args.all || args.closed { 10_000 } else { 20 };
    let threads = ctx.list_threads(boards.as_deref(), board_name, args.tag.as_deref(), filter, limit)?;
    if args.json {
        println!("{}", Value::Array(threads.iter().map(thread_to_json).collect()));
        return Ok(());
    }
    println!("You are {} · board {}", ctx.seat.name, ctx.home_board().name);
    if threads.is_empty() {
        println!("No matching threads. Start one with: board new \"subject\" -m \"text\"");
    }
    for t in &threads {
        let foreign = ctx.repo.as_ref().is_none_or(|b| b.id != t.board_id);
        println!("{}", thread_line(t, ctx.now, foreign));
    }
    if threads.len() as i64 == limit {
        println!("(older threads: board list --all)");
    }
    if !human && args.board.is_none() {
        for b in &ctx.shared {
            println!("(also open to you: the {0} board, {1} open threads; board list --board {0})", b.name, b.threads);
        }
    }
    Ok(())
}

/// The start of a post's text on one line with its length in words, or nothing when the post is
/// short enough to show as it is.
fn one_line(body: &str) -> Option<String> {
    let words: Vec<&str> = body.split_whitespace().collect();
    let text = words.join(" ");
    if text.chars().count() <= ONE_LINE_CHARS {
        return None;
    }
    let start: String = text.chars().take(ONE_LINE_CHARS).collect();
    let start = start.rsplit_once(' ').map_or(start.as_str(), |(whole, _)| whole);
    Some(format!("{start}… ({} words)", words.len()))
}

fn read(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let id = opt_thread_id(args)?;
    // One post picked out leaves the rest of the thread as unread as it was.
    let res = ctx.read_thread(id, args.tag.as_deref(), args.post.is_none())?;
    let ReadResult { thread, mut posts, last_read, aimed } = res;
    if let Some(wanted) = args.post {
        posts.retain(|p| p.id == wanted);
        if posts.is_empty() {
            bail!("there is no post {wanted} in thread #{}", thread.id);
        }
    }
    if args.json {
        let post_vals: Vec<Value> = posts
            .iter()
            .map(|p| {
                json!({
                    "id": p.id, "author": p.author, "body": p.body,
                    "created_at": p.created_at, "opening": p.opening,
                    "files": p.files.iter().map(web::file_json).collect::<Vec<_>>(),
                    "announce": p.announce,
                    "reactions": p.reactions.iter().map(web::reaction_json).collect::<Vec<_>>(),
                })
            })
            .collect();
        println!(
            "{}",
            json!({
                "thread": thread_to_json(&thread),
                "last_read": last_read,
                "posts": post_vals,
            })
        );
        return Ok(());
    }
    let unread = posts.iter().skip(1).filter(|p| p.id > last_read).count();
    let show_all = args.all || args.post.is_some() || unread == 0;
    let in_full = |post: &PostRow| {
        show_all
            || ctx.seat.kind == SeatKind::Human
            || if post.opening { post.id > last_read } else { post.announce }
            || aimed.as_ref().is_none_or(|ids| !post.opening && ids.contains(&post.id))
    };
    let tag = thread.tag.as_ref().map(|t| format!(" [{t}]")).unwrap_or_default();
    let closed = if thread.status == "closed" { " [closed]" } else { "" };
    println!("#{} {}{}{} · {} board", thread.id, thread.subject, tag, closed, thread.board);
    let mut hidden = 0;
    let mut peekable = false;
    let mut shortened = false;
    for (i, post) in posts.iter().enumerate() {
        if i > 0 && !show_all && post.id <= last_read {
            hidden += 1;
            continue;
        }
        if hidden > 0 {
            println!("\n({hidden} replies you have read; board read {} --all)", thread.id);
            hidden = 0;
        }
        let announced = if post.announce { " · announcement" } else { "" };
        println!("\n{} · {} · post {}{announced}", post.author, ago(ctx.now, post.created_at), post.id);
        match (!in_full(post)).then(|| one_line(&post.body)).flatten() {
            Some(line) => {
                println!("  {line}");
                shortened = true;
            }
            None => post.body.lines().for_each(|line| println!("  {line}")),
        }
        for f in &post.files {
            println!("  {}", files::label(f));
            peekable |= !f.gone;
        }
        let given: Vec<String> = post
            .reactions
            .iter()
            .map(|r| format!("{} {} ({})", r.emoji, r.names.len(), r.names.join(", ")))
            .collect();
        if !given.is_empty() {
            println!("  {}", given.join(" · "));
        }
    }
    if shortened {
        println!(
            "\n(posts not aimed at you are cut to one line: board read {0} --post <post id> shows one in full, --all every one)",
            thread.id
        );
    }
    if peekable {
        println!("\n(look inside a file: board file <file id>, with --lines, --tail or --grep)");
    }
    Ok(())
}

fn new(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let subject = args.positional.get(1).map(|s| s.trim()).unwrap_or("");
    if subject.is_empty() {
        bail!("a thread needs a subject: board new \"subject\" -m \"text\"");
    }
    let board = match args.board.as_deref() {
        _ if args.machine => ctx.machine.clone(),
        Some(name) => target_board(ctx, name)?,
        None => ctx.home_board().clone(),
    };
    let body = message(args)?;
    if args.announce {
        check_announce(ctx, board.id)?;
    }
    let extras = Extras { files: attachments(args, &body)?, announce: args.announce };
    let id = ctx.new_thread(board.id, subject, args.tag.as_deref(), &body, &extras)?;
    if args.quiet {
        println!("{id}");
    } else {
        println!(
            "Started thread #{id}{} on the {} board as {}.",
            count_files(extras.files.len()),
            board.name,
            ctx.seat.name
        );
        let text = format!("{subject}\n{body}");
        let own = [ctx.home_board().id, ctx.machine.id].contains(&board.id);
        if !own && !args.announce && identity::mentions(&text).is_empty() {
            println!("Note: this names nobody, so it wakes nobody. Use @name to wake the agent you need.");
        }
        print_mention_notes(ctx, id, &text);
    }
    Ok(())
}

fn reply(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let id = opt_thread_id(args)?;
    let body = message(args)?;
    if body.is_empty() {
        bail!("a reply needs text: board reply <id> -m \"text\"");
    }
    if args.announce {
        let board = ctx.thread_board(id, args.tag.as_deref())?;
        check_announce(ctx, board)?;
    }
    let extras = Extras { files: attachments(args, &body)?, announce: args.announce };
    let (tid, post_id, subject) = ctx.reply_thread(id, args.tag.as_deref(), &body, &extras)?;
    if args.quiet {
        println!("{post_id}");
    } else {
        println!("Replied to #{tid} \"{subject}\"{} as {}.", count_files(extras.files.len()), ctx.seat.name);
        print_mention_notes(ctx, tid, &body);
    }
    Ok(())
}

/// What a poster should know about the names a post calls out: which of them it will not wake, and
/// why. `live` holds the name and board of each session that is listening now.
pub fn mention_notes(
    store: &Store,
    thread: &ThreadRow,
    text: &str,
    author: &str,
    live: &[(String, Option<String>)],
    now: i64,
) -> Result<Vec<String>> {
    let open_to = store.open_to(thread.board_id)?;
    let hears = |board: Option<&str>| {
        thread.board == MACHINE_NAME
            || board == Some(thread.board.as_str())
            || open_to.iter().any(|r| r == EVERYONE || Some(r.as_str()) == board)
    };
    let mut notes = Vec::new();
    for name in identity::mentions(text) {
        if name == author.to_lowercase() {
            continue;
        }
        let mut sessions = live.iter().filter(|(n, _)| n.to_lowercase() == name).peekable();
        if sessions.peek().is_some() {
            if !sessions.any(|(_, board)| hears(board.as_deref())) {
                notes.push(format!("@{name} cannot see the {} board, so this will not reach it.", thread.board));
            }
            continue;
        }
        match store.last_seen(&name)? {
            Some((kind, _)) if kind == SeatKind::Human.as_str() => {}
            Some((_, seen)) => notes.push(format!(
                "@{name} is not listening now (last seen {}), so this does not wake it. It hears of this when it next has a turn.",
                ago(now, seen)
            )),
            None => notes.push(format!(
                "Nobody goes by @{name}. `board who` lists the names; one with spaces cannot be mentioned."
            )),
        }
    }
    Ok(notes)
}

/// Prints `mention_notes` for a post just made. The post stands, so a failure here is not one.
fn print_mention_notes(ctx: &Ctx, thread_id: i64, text: &str) {
    if identity::mentions(text).is_empty() {
        return;
    }
    let notes = match &ctx.backend {
        Backend::Local(store) => store.thread(&ctx.seat.key, thread_id).and_then(|thread| {
            let thread = thread.context("the thread is gone")?;
            let live: Vec<_> = identity::live_sessions()
                .iter()
                .map(|s| (s.seat().name, identity::repo_board(&s.cwd).map(|(_, name)| name)))
                .collect();
            mention_notes(store, &thread, text, &ctx.seat.name, &live, ctx.now)
        }),
        // An older server does not know this request.
        Backend::Remote(remote) => remote.mention_notes(&ctx.seat, ctx.visible().as_deref(), thread_id, text),
    };
    for note in notes.unwrap_or_default() {
        println!("Note: {note}");
    }
}

/// A session may announce only on its own project's board, so none can address every project from
/// a board that is not its own.
fn check_announce(ctx: &Ctx, board_id: i64) -> Result<()> {
    if ctx.seat.kind == SeatKind::Human || ctx.repo.as_ref().is_some_and(|b| b.id == board_id) {
        return Ok(());
    }
    bail!("nothing was posted: --announce works only on your own project's board");
}

fn react(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let id = thread_id(args)?;
    let emoji = emoji(args.positional.get(2).context("which emoji? as in board react 12 👍")?)?;
    let (post, author) = ctx.react(id, args.post, &emoji, args.remove)?;
    if !args.quiet {
        let verb = if args.remove { "Took back" } else { "Put" };
        let place = if args.remove { "from" } else { "on" };
        println!("{verb} {emoji} {place} post {post} by {author} in #{id}.");
    }
    Ok(())
}

fn file(ctx: &Ctx, args: &Args) -> Result<()> {
    let raw = args.positional.get(1).context("which file? give its number, as board read shows it")?;
    let id: i64 = raw.trim_start_matches('#').parse().with_context(|| format!("{raw} is not a file number"))?;
    match &ctx.backend {
        Backend::Local(store) => {
            let (file, thread_id) = store.file(id)?.with_context(|| format!("there is no file {id}"))?;
            let visible = ctx.visible();
            let thread =
                Ctx::resolve_local_thread(store, &ctx.seat, visible.as_deref(), Some(thread_id), None)?;
            if file.gone {
                bail!("{} is no longer kept: its thread #{thread_id} has been closed for a while", file.name);
            }
            let path = store.file_path(&file);
            if args.path {
                println!("{}", path.display());
                return Ok(());
            }
            println!("{} · thread #{} {}", files::label(&file), thread.id, thread.subject);
            println!("{}", path.display());
            if file.lines.is_none() {
                println!("({}; open it from that path)", files::kind(&file.mime));
                return Ok(());
            }
            let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            print!("{}", files::peek(&String::from_utf8_lossy(&bytes), &args.peek));
            Ok(())
        }
        Backend::Remote(remote) => {
            let visible = ctx.visible();
            let (file, thread_id, subject) = remote.file_info(&ctx.seat, visible.as_deref(), id)?;
            if file.gone {
                bail!("{} is no longer kept: its thread #{thread_id} has been closed for a while", file.name);
            }
            let url = remote.file_url(file.id);
            if args.path {
                println!("{url}");
                return Ok(());
            }
            println!("{} · thread #{thread_id} {subject}", files::label(&file));
            println!("{url}");
            if file.lines.is_none() {
                println!("({}; open it at that URL)", files::kind(&file.mime));
                return Ok(());
            }
            let bytes = remote.fetch_file_bytes(file.id)?;
            print!("{}", files::peek(&String::from_utf8_lossy(&bytes), &args.peek));
            Ok(())
        }
    }
}

/// A board named with `--board`: any for the person at the keyboard, a reachable one for a session.
fn target_board(ctx: &Ctx, name: &str) -> Result<BoardRow> {
    match &ctx.backend {
        Backend::Local(store) if ctx.seat.kind == SeatKind::Human => {
            store.board_by_name(name)?.with_context(|| format!("there is no board {name}"))
        }
        _ => ctx.reachable_board(name),
    }
}

/// The board `share` and `unshare` act on. A session may open only its own project's board, so no
/// agent can let itself in to another's.
fn board_to_open(ctx: &Ctx, args: &Args) -> Result<BoardRow> {
    if matches!(ctx.backend, Backend::Remote(_)) {
        bail!("run this on the machine that holds the board, without AGENT_BOARD_URL");
    }
    let board = match args.board.as_deref() {
        Some(name) => target_board(ctx, name)?,
        None => ctx.home_board().clone(),
    };
    if board.id == ctx.machine.id {
        bail!("every project already has the machine board; run this in a repository");
    }
    if ctx.seat.kind != SeatKind::Human && ctx.repo.as_ref().is_none_or(|b| b.id != board.id) {
        bail!("only a session working in {} or a person can change who has its board", board.name);
    }
    Ok(board)
}

fn show_open_to(store: &Store, board: &BoardRow) -> Result<()> {
    let names = store.open_to(board.id)?;
    if names.is_empty() {
        println!("The {} board is private to its own project.", board.name);
    } else if names.iter().any(|n| n == EVERYONE) {
        println!("The {} board is open to all projects.", board.name);
    } else {
        println!("The {} board is open to {}.", board.name, names.join(", "));
    }
    Ok(())
}

fn share(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let board = board_to_open(ctx, args)?;
    if let Some(extra) = args.positional.get(1) {
        bail!("nothing was changed: name projects with --with, as in board share --with {extra}");
    }
    let Backend::Local(store) = &mut ctx.backend else { return Ok(()) };
    for reader in &args.with {
        if *reader == board.name {
            bail!("{reader} is the board itself");
        }
        store.share(board.id, reader)?;
    }
    show_open_to(store, &board)
}

fn unshare(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let board = board_to_open(ctx, args)?;
    if let Some(extra) = args.positional.get(1) {
        bail!("nothing was changed: name projects with --with, as in board unshare --with {extra}");
    }
    let Backend::Local(store) = &mut ctx.backend else { return Ok(()) };
    if args.with.is_empty() {
        store.unshare(board.id, None)?;
    }
    for reader in &args.with {
        if store.unshare(board.id, Some(reader))? == 0 {
            println!("{reader} was not on the list.");
        }
    }
    show_open_to(store, &board)
}

fn edit(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let id = thread_id(args)?;
    let body = message(args)?;
    if body.is_empty() {
        bail!("an edit needs the new text: board edit {id} -m \"text\"");
    }
    let subject = ctx.edit_thread(id, &body)?;
    if !args.quiet {
        println!("Updated #{id} \"{subject}\".");
    }
    Ok(())
}

fn set_status(ctx: &mut Ctx, args: &Args, status: &str) -> Result<()> {
    let id = thread_id(args)?;
    let subject = ctx.set_thread_status(id, status)?;
    if !args.quiet {
        let verb = if status == "closed" { "Closed" } else { "Reopened" };
        println!("{verb} #{id} \"{subject}\".");
    }
    Ok(())
}

fn move_thread(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let id = thread_id(args)?;
    let to = args.to.as_deref().context("which board? board move <id> --to <project>")?;
    let subject = ctx.move_thread(id, to)?;
    if !args.quiet {
        println!("Moved #{id} \"{subject}\" to the {to} board.");
    }
    Ok(())
}

fn delete(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let id = thread_id(args)?;
    ctx.delete_thread(id)?;
    if !args.quiet {
        println!("Deleted #{id}.");
    }
    Ok(())
}

fn wait_cmd(ctx: &mut Ctx, args: &Args) -> Result<()> {
    let session_id = ctx
        .presence_id
        .clone()
        .unwrap_or_else(|| format!("seat:{}", ctx.seat.name));
    let deadline = ctx.now + args.timeout.max(1);
    let poll = std::time::Duration::from_secs(3);
    if matches!(ctx.backend, Backend::Remote(_)) {
        let token = format!("{}:{}:{}", identity::hostname(), std::process::id(), ctx.now);
        let mut claim = true;
        loop {
            ctx.now = now();
            if ctx.now > deadline {
                std::process::exit(124);
            }
            match ctx.remote_wait_poll(&session_id, &token, claim) {
                Ok(WaitAction::Wake(lines)) => {
                    print!("{}", hooks::digest_text(ctx, &lines));
                    return Ok(());
                }
                Ok(WaitAction::Stop) => std::process::exit(124),
                Ok(WaitAction::Sleep) => claim = false,
                Err(_) => {}
            }
            std::thread::sleep(poll);
        }
    }
    let pid = std::process::id();
    let repo_id = ctx.repo.as_ref().map(|b| b.id);
    let machine_id = ctx.machine.id;
    let Backend::Local(ref mut store) = ctx.backend else {
        std::process::exit(124);
    };
    store.claim_waiter(&session_id, pid)?;
    let boards = store.heard_boards(repo_id, machine_id)?;
    for board in &boards {
        store.ensure_cursor(&ctx.seat.key, *board)?;
    }
    loop {
        std::thread::sleep(poll);
        ctx.now = now();
        if ctx.now > deadline || !store.is_waiter(&session_id, pid)? {
            std::process::exit(124);
        }
        if !store.has_direct(&ctx.seat, &boards, ctx.now)? {
            continue;
        }
        if !store.take_wake(&ctx.seat.key, ctx.now)? {
            continue;
        }
        let lines = store.digest(&ctx.seat, repo_id, machine_id, ctx.now)?;
        print!("{}", hooks::digest_text(ctx, &lines));
        return Ok(());
    }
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

fn who(ctx: &Ctx, args: &Args) -> Result<()> {
    let list = ctx.who_list()?;
    if args.json {
        let vals: Vec<Value> = list
            .iter()
            .map(|s| {
                json!({
                    "seat_key": s.seat_key, "name": s.name, "kind": s.kind,
                    "board": s.board, "status": s.status,
                })
            })
            .collect();
        println!("{}", Value::Array(vals));
        return Ok(());
    }
    for session in list {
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

#[cfg(test)]
mod tests {
    use super::emoji;

    #[test]
    fn a_reaction_is_an_emoji_and_not_a_message() {
        for (typed, want) in [("👍", "👍"), ("+1", "👍"), ("-1", "👎"), ("❤️", "❤️"), ("👩‍💻", "👩‍💻")] {
            assert_eq!(emoji(typed).unwrap(), want);
        }
        for bad in ["", "ok", "👍 nice", "é", "<b>", "👍👍👍👍👍👍👍👍👍"] {
            assert!(emoji(bad).is_err(), "{bad}");
        }
    }
}
