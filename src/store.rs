use crate::files::{Attachment, KEEP_AFTER_CLOSE_SECS};
use crate::identity::{Seat, SeatKind, mentions, origin_url_key};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MACHINE_KEY: &str = "machine";
pub const MACHINE_NAME: &str = "machine";
/// The word that opens a board to every project, and the reader id it is stored as.
pub const EVERYONE: &str = "all";
const EVERYONE_ID: i64 = 0;
/// A post older than this is never pushed at a session; it stays readable.
pub const DIGEST_MAX_AGE_SECS: i64 = 24 * 3600;
/// An announcement is pushed for longer, so a seat that was away for some days still hears it.
pub const ANNOUNCE_MAX_AGE_SECS: i64 = 14 * 24 * 3600;
/// File edits without a post before a seat is asked, as it stops, whether the work wants one.
pub const EDITS_BEFORE_STOP_NUDGE: i64 = 3;
/// The least time between two nudges of one kind to one seat.
pub const NUDGE_GAP_SECS: i64 = 3600;
/// A seat that posted this recently is not reminded to post when a prompt arrives.
pub const RECENT_POST_SECS: i64 = 2 * 3600;
/// The most times in an hour an idle seat is woken by posts aimed at it. Past this it waits for
/// its user, which is what stops two agents answering each other without end.
pub const MAX_WAKES_PER_HOUR: i64 = 6;
/// How long a remote session heartbeat stays visible in live-session listings.
pub const PRESENCE_TTL_SECS: i64 = 180;

pub fn max_wakes_per_hour() -> i64 {
    std::env::var("AGENT_BOARD_MAX_WAKES")
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(MAX_WAKES_PER_HOUR)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadFilter {
    Open,
    Closed,
    All,
}

impl ThreadFilter {
    pub fn parse(s: &str) -> Self {
        match s {
            "closed" => ThreadFilter::Closed,
            "all" => ThreadFilter::All,
            _ => ThreadFilter::Open,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ThreadFilter::Open => "open",
            ThreadFilter::Closed => "closed",
            ThreadFilter::All => "all",
        }
    }
}

/// Whether post `p` is aimed at the seat with key ?1 and lowercase name ?2: it names the seat, or it
/// is in a thread the seat has posted in and comes from a person or from the only other poster there.
const AIMED: &str = "(EXISTS(SELECT 1 FROM mentions m WHERE m.post_id = p.id AND m.name = ?2)
    OR (EXISTS(SELECT 1 FROM posts mine WHERE mine.thread_id = p.thread_id AND mine.author_seat = ?1)
        AND (p.author_seat LIKE 'human:%'
          OR NOT EXISTS(SELECT 1 FROM posts other WHERE other.thread_id = p.thread_id
                        AND other.author_seat NOT IN (?1, p.author_seat)))))";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS boards(
    id INTEGER PRIMARY KEY, key TEXT UNIQUE NOT NULL, name TEXT UNIQUE NOT NULL);
CREATE TABLE IF NOT EXISTS shares(
    board_id INTEGER NOT NULL, reader_id INTEGER NOT NULL, PRIMARY KEY(board_id, reader_id));
CREATE TABLE IF NOT EXISTS threads(
    id INTEGER PRIMARY KEY, board_id INTEGER NOT NULL, subject TEXT NOT NULL, tag TEXT,
    author_seat TEXT NOT NULL, author_name TEXT NOT NULL, created_at INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'open', closed_at INTEGER);
CREATE TABLE IF NOT EXISTS files(
    id INTEGER PRIMARY KEY AUTOINCREMENT, post_id INTEGER NOT NULL, name TEXT NOT NULL,
    mime TEXT NOT NULL, size INTEGER NOT NULL, lines INTEGER, gone INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS reactions(
    post_id INTEGER NOT NULL, seat TEXT NOT NULL, name TEXT NOT NULL, emoji TEXT NOT NULL,
    PRIMARY KEY(post_id, seat, emoji));
CREATE INDEX IF NOT EXISTS files_by_post ON files(post_id);
CREATE TABLE IF NOT EXISTS posts(
    id INTEGER PRIMARY KEY AUTOINCREMENT, thread_id INTEGER NOT NULL, board_id INTEGER NOT NULL,
    author_seat TEXT NOT NULL, author_name TEXT NOT NULL, body TEXT NOT NULL,
    created_at INTEGER NOT NULL, announce INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS posts_by_board ON posts(board_id, id);
CREATE INDEX IF NOT EXISTS posts_by_thread ON posts(thread_id, id);
CREATE TABLE IF NOT EXISTS mentions(post_id INTEGER NOT NULL, name TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS mentions_by_post ON mentions(post_id);
CREATE TABLE IF NOT EXISTS seats(
    key TEXT PRIMARY KEY, name TEXT NOT NULL, kind TEXT NOT NULL,
    first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS cursors(
    seat TEXT NOT NULL, board_id INTEGER NOT NULL, last_post_id INTEGER NOT NULL,
    PRIMARY KEY(seat, board_id));
CREATE TABLE IF NOT EXISTS activity(
    seat TEXT PRIMARY KEY, edits INTEGER NOT NULL DEFAULT 0,
    last_stop_nudge INTEGER NOT NULL DEFAULT 0, last_prompt_nudge INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS waiters(session TEXT PRIMARY KEY, pid INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS remote_waiters(session TEXT PRIMARY KEY, token TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS session_presence(
    session_id TEXT PRIMARY KEY, seat_key TEXT NOT NULL, name TEXT NOT NULL,
    kind TEXT NOT NULL, board TEXT, status TEXT NOT NULL, last_seen INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS wakes(seat TEXT NOT NULL, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS thread_reads(
    seat TEXT NOT NULL, thread_id INTEGER NOT NULL, last_post_id INTEGER NOT NULL,
    PRIMARY KEY(seat, thread_id));
";

pub struct Store {
    conn: Connection,
    /// Attachments live here as `<file id>/<name>`.
    files_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub id: i64,
    pub name: String,
    pub mime: String,
    pub size: i64,
    pub lines: Option<i64>,
    /// The content was deleted after its thread had been closed for a while.
    pub gone: bool,
}

#[derive(Debug, Clone)]
pub struct BoardRow {
    pub id: i64,
    pub name: String,
    pub threads: i64,
}

#[derive(Debug, Clone)]
pub struct PresenceRow {
    pub seat_key: String,
    pub name: String,
    pub kind: String,
    pub board: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct ThreadRow {
    pub id: i64,
    pub board_id: i64,
    pub board: String,
    pub subject: String,
    pub tag: Option<String>,
    pub author_seat: String,
    pub author: String,
    pub created_at: i64,
    pub status: String,
    pub posts: i64,
    pub last_at: i64,
    pub last_author: String,
    pub unread: i64,
    pub files: i64,
}

#[derive(Debug, Clone)]
pub struct PostRow {
    pub id: i64,
    pub thread_id: i64,
    pub board: String,
    pub subject: String,
    pub author: String,
    pub body: String,
    pub created_at: i64,
    pub opening: bool,
    pub announce: bool,
    pub files: Vec<FileRow>,
    pub reactions: Vec<Reaction>,
}

/// One emoji on a post and who gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reaction {
    pub emoji: String,
    pub names: Vec<String>,
}

/// What a post carries besides its text.
#[derive(Default)]
pub struct Extras {
    pub files: Vec<Attachment>,
    /// Tell every session that can see the board, including those of other projects.
    pub announce: bool,
}

/// One thread with posts a seat has not been told about yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestLine {
    pub thread_id: i64,
    pub board: String,
    pub subject: String,
    pub tag: Option<String>,
    pub authors: Vec<String>,
    pub new_posts: i64,
    pub mentions_you: bool,
    /// The seat has posted in this thread, so the new posts are part of its own conversation.
    pub yours: bool,
    pub files: i64,
    pub announced: bool,
}

const THREAD_COLUMNS: &str = "
SELECT t.id, t.board_id, b.name, t.subject, t.tag, t.author_seat, t.author_name, t.created_at,
    t.status,
    (SELECT COUNT(*) FROM posts p WHERE p.thread_id = t.id),
    lp.created_at, lp.author_name,
    (SELECT COUNT(*) FROM posts p WHERE p.thread_id = t.id AND p.author_seat != ?1
        AND p.id > COALESCE((SELECT last_post_id FROM thread_reads r
                             WHERE r.seat = ?1 AND r.thread_id = t.id), 0)),
    (SELECT COUNT(*) FROM files f JOIN posts p ON p.id = f.post_id WHERE p.thread_id = t.id)
FROM threads t
JOIN boards b ON b.id = t.board_id
JOIN posts lp ON lp.id = (SELECT MAX(id) FROM posts WHERE thread_id = t.id)";

const POST_COLUMNS: &str = "
SELECT p.id, p.thread_id, b.name, t.subject, p.author_name, p.body, p.created_at,
    p.id = (SELECT MIN(id) FROM posts WHERE thread_id = p.thread_id), p.announce
FROM posts p
JOIN threads t ON t.id = p.thread_id
JOIN boards b ON b.id = p.board_id";

fn thread_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ThreadRow> {
    Ok(ThreadRow {
        id: r.get(0)?,
        board_id: r.get(1)?,
        board: r.get(2)?,
        subject: r.get(3)?,
        tag: r.get(4)?,
        author_seat: r.get(5)?,
        author: r.get(6)?,
        created_at: r.get(7)?,
        status: r.get(8)?,
        posts: r.get(9)?,
        last_at: r.get(10)?,
        last_author: r.get(11)?,
        unread: r.get(12)?,
        files: r.get(13)?,
    })
}

fn post_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PostRow> {
    Ok(PostRow {
        id: r.get(0)?,
        thread_id: r.get(1)?,
        board: r.get(2)?,
        subject: r.get(3)?,
        author: r.get(4)?,
        body: r.get(5)?,
        created_at: r.get(6)?,
        opening: r.get(7)?,
        announce: r.get(8)?,
        files: Vec::new(),
        reactions: Vec::new(),
    })
}

fn file_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FileRow> {
    Ok(FileRow {
        id: r.get(0)?,
        name: r.get(1)?,
        mime: r.get(2)?,
        size: r.get(3)?,
        lines: r.get(4)?,
        gone: r.get(5)?,
    })
}

/// Fills in the files and reactions of posts sorted by id.
fn with_extras(conn: &Connection, mut posts: Vec<PostRow>) -> Result<Vec<PostRow>> {
    let (Some(first), Some(last)) = (posts.first().map(|p| p.id), posts.last().map(|p| p.id)) else {
        return Ok(posts);
    };
    let mut stmt = conn.prepare(
        "SELECT id, name, mime, size, lines, gone, post_id FROM files
         WHERE post_id BETWEEN ?1 AND ?2 ORDER BY id",
    )?;
    let mut rows = stmt.query([first, last])?;
    while let Some(r) = rows.next()? {
        let post_id: i64 = r.get(6)?;
        if let Ok(at) = posts.binary_search_by_key(&post_id, |p| p.id) {
            posts[at].files.push(file_row(r)?);
        }
    }
    let mut stmt = conn.prepare(
        "SELECT post_id, emoji, name FROM reactions WHERE post_id BETWEEN ?1 AND ?2 ORDER BY rowid",
    )?;
    let mut rows = stmt.query([first, last])?;
    while let Some(r) = rows.next()? {
        let post_id: i64 = r.get(0)?;
        let Ok(at) = posts.binary_search_by_key(&post_id, |p| p.id) else { continue };
        let (emoji, name): (String, String) = (r.get(1)?, r.get(2)?);
        match posts[at].reactions.iter_mut().find(|x| x.emoji == emoji) {
            Some(same) => same.names.push(name),
            None => posts[at].reactions.push(Reaction { emoji, names: vec![name] }),
        }
    }
    Ok(posts)
}

/// Records what a post carries and writes the content of its files. On an error the caller's transaction undoes
/// the rows, and the folders already written are removed here.
fn insert_extras(conn: &Connection, dir: &Path, post_id: i64, extras: &Extras) -> Result<()> {
    if extras.announce {
        conn.execute("UPDATE posts SET announce = 1 WHERE id = ?1", [post_id])?;
    }
    let mut written: Vec<PathBuf> = Vec::new();
    let mut store_one = |f: &Attachment| -> Result<()> {
        conn.execute(
            "INSERT INTO files(post_id, name, mime, size, lines) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![post_id, f.name, f.mime, f.bytes.len() as i64, f.lines],
        )?;
        let folder = dir.join(conn.last_insert_rowid().to_string());
        std::fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
        written.push(folder.clone());
        let path = folder.join(&f.name);
        std::fs::write(&path, &f.bytes).with_context(|| format!("writing {}", path.display()))?;
        // Read-only: the copy is what the author posted, and a reader should not change it.
        let mut mode = std::fs::metadata(&path)?.permissions();
        mode.set_readonly(true);
        std::fs::set_permissions(&path, mode)?;
        Ok(())
    };
    let result = extras.files.iter().try_for_each(&mut store_one);
    if result.is_err() {
        for folder in &written {
            let _ = std::fs::remove_dir_all(folder);
        }
    }
    result
}

/// Inserts file metadata rows marked `gone = 1` until the caller finishes uploading blobs to S3.
fn insert_extras_pending(conn: &Connection, post_id: i64, extras: &Extras) -> Result<Vec<i64>> {
    if extras.announce {
        conn.execute("UPDATE posts SET announce = 1 WHERE id = ?1", [post_id])?;
    }
    let mut ids = Vec::with_capacity(extras.files.len());
    for f in &extras.files {
        conn.execute(
            "INSERT INTO files(post_id, name, mime, size, lines, gone) VALUES(?1, ?2, ?3, ?4, ?5, 1)",
            params![post_id, f.name, f.mime, f.bytes.len() as i64, f.lines],
        )?;
        ids.push(conn.last_insert_rowid());
    }
    Ok(ids)
}

fn insert_post(
    conn: &Connection,
    thread_id: i64,
    board_id: i64,
    seat: &Seat,
    text_for_mentions: &str,
    body: &str,
    now: i64,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO posts(thread_id, board_id, author_seat, author_name, body, created_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![thread_id, board_id, seat.key, seat.name, body, now],
    )?;
    let post_id = conn.last_insert_rowid();
    for name in mentions(text_for_mentions) {
        conn.execute("INSERT INTO mentions(post_id, name) VALUES(?1, ?2)", params![post_id, name])?;
    }
    conn.execute("UPDATE activity SET edits = 0 WHERE seat = ?1", [&seat.key])?;
    Ok(post_id)
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(Duration::from_millis(3000))?;
        conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0))?;
        Self::init(conn, path.with_extension("files"))
    }

    fn init(conn: Connection, files_dir: PathBuf) -> Result<Store> {
        conn.execute_batch(SCHEMA)?;
        // Idempotent migration for databases created before threads.status existed.
        let _ = conn.execute("ALTER TABLE threads ADD COLUMN status TEXT NOT NULL DEFAULT 'open'", []);
        let _ = conn.execute("ALTER TABLE threads ADD COLUMN closed_at INTEGER", []);
        let _ = conn.execute("ALTER TABLE posts ADD COLUMN announce INTEGER NOT NULL DEFAULT 0", []);
        Ok(Store { conn, files_dir })
    }

    /// Finds or creates a board. Two repositories with the same folder name get distinct boards.
    pub fn board(&mut self, key: &str, name: &str) -> Result<BoardRow> {
        let find = |conn: &Connection| {
            conn.query_row("SELECT id, name FROM boards WHERE key = ?1", [key], |r| {
                Ok(BoardRow { id: r.get(0)?, name: r.get(1)?, threads: 0 })
            })
            .optional()
        };
        if let Some(row) = find(&self.conn)? {
            return Ok(row);
        }
        // The repository may have a board from when it went by its folder.
        self.merge_clones(|git_dir| origin_url_key(Path::new(git_dir)))?;
        if let Some(row) = find(&self.conn)? {
            return Ok(row);
        }
        let taken: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM boards WHERE name = ?1)",
            [name],
            |r| r.get(0),
        )?;
        let name = if taken { key } else { name };
        self.conn.execute(
            "INSERT INTO boards(key, name) VALUES(?1, ?2) ON CONFLICT(key) DO NOTHING",
            params![key, name],
        )?;
        find(&self.conn)?.context("board vanished after insert")
    }

    /// Gives boards kept under a folder the key of their repository, and folds those of several
    /// clones into the oldest one. `origin_key` finds the repository of a git directory.
    fn merge_clones(&mut self, origin_key: impl Fn(&str) -> Option<String>) -> Result<()> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let boards = tx
            .prepare("SELECT id, key FROM boards WHERE key LIKE '/%' ORDER BY id")?
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, folder) in boards {
            let Some(key) = origin_key(&folder) else { continue };
            let keeper: Option<i64> =
                tx.query_row("SELECT id FROM boards WHERE key = ?1", [&key], |r| r.get(0)).optional()?;
            let Some(keeper) = keeper else {
                tx.execute("UPDATE boards SET key = ?2 WHERE id = ?1", params![id, key])?;
                continue;
            };
            let ids = params![id, keeper];
            tx.execute("UPDATE threads SET board_id = ?2 WHERE board_id = ?1", ids)?;
            tx.execute("UPDATE posts SET board_id = ?2 WHERE board_id = ?1", ids)?;
            tx.execute(
                "INSERT INTO cursors(seat, board_id, last_post_id)
                 SELECT seat, ?2, last_post_id FROM cursors WHERE board_id = ?1
                 ON CONFLICT(seat, board_id) DO UPDATE
                    SET last_post_id = MAX(last_post_id, excluded.last_post_id)",
                ids,
            )?;
            tx.execute("DELETE FROM cursors WHERE board_id = ?1", [id])?;
            // What was open to the clone stays open; what the clone opened does not carry over,
            // since that would open the whole repository's board.
            tx.execute(
                "INSERT OR IGNORE INTO shares(board_id, reader_id)
                 SELECT board_id, ?2 FROM shares WHERE reader_id = ?1 AND board_id != ?2",
                ids,
            )?;
            tx.execute("DELETE FROM shares WHERE board_id = ?1 OR reader_id = ?1", [id])?;
            tx.execute("DELETE FROM boards WHERE id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn board_by_name(&self, name: &str) -> Result<Option<BoardRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT b.id, b.name, (SELECT COUNT(*) FROM threads t WHERE t.board_id = b.id)
                 FROM boards b WHERE b.name = ?1",
                [name],
                |r| Ok(BoardRow { id: r.get(0)?, name: r.get(1)?, threads: r.get(2)? }),
            )
            .optional()?)
    }

    fn reader_id(&self, reader: &str) -> Result<i64> {
        if reader == EVERYONE {
            return Ok(EVERYONE_ID);
        }
        Ok(self
            .board_by_name(reader)?
            .with_context(|| format!("there is no board {reader}; a project gets one the first time an agent works in it"))?
            .id)
    }

    /// Opens a board to another project, or to `EVERYONE`: its sessions may read it and post on it.
    pub fn share(&mut self, board_id: i64, reader: &str) -> Result<()> {
        let reader = self.reader_id(reader)?;
        self.conn.execute(
            "INSERT INTO shares(board_id, reader_id) VALUES(?1, ?2) ON CONFLICT DO NOTHING",
            params![board_id, reader],
        )?;
        Ok(())
    }

    /// Closes a board to one reader, or to all of them. Returns how many entries that removed.
    pub fn unshare(&mut self, board_id: i64, reader: Option<&str>) -> Result<usize> {
        let reader = reader.map(|r| self.reader_id(r)).transpose()?;
        Ok(self.conn.execute(
            "DELETE FROM shares WHERE board_id = ?1 AND (?2 IS NULL OR reader_id = ?2)",
            params![board_id, reader],
        )?)
    }

    /// The names a board is open to, with `EVERYONE` first.
    pub fn open_to(&self, board_id: i64) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(b.name, ?2) FROM shares s LEFT JOIN boards b ON b.id = s.reader_id
             WHERE s.board_id = ?1 ORDER BY s.reader_id != 0, b.name",
        )?;
        let names = stmt
            .query_map(params![board_id, EVERYONE], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(names)
    }

    /// The boards other projects have opened to this one, with their open threads counted.
    pub fn shared_with(&self, repo_board: Option<i64>) -> Result<Vec<BoardRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT b.id, b.name,
                (SELECT COUNT(*) FROM threads t WHERE t.board_id = b.id AND t.status = 'open')
             FROM boards b
             WHERE b.id IS NOT ?1 AND EXISTS(SELECT 1 FROM shares s
                WHERE s.board_id = b.id AND (s.reader_id = ?2 OR s.reader_id = ?1))
             ORDER BY b.name",
        )?;
        let rows = stmt
            .query_map(params![repo_board, EVERYONE_ID], |r| {
                Ok(BoardRow { id: r.get(0)?, name: r.get(1)?, threads: r.get(2)? })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Every board a session listens to: its own, the machine board and those opened to it.
    pub fn heard_boards(&self, repo_board: Option<i64>, machine_board: i64) -> Result<Vec<i64>> {
        let shared = self.shared_with(repo_board)?;
        Ok(repo_board.into_iter().chain([machine_board]).chain(shared.iter().map(|b| b.id)).collect())
    }

    pub fn boards(&self) -> Result<Vec<BoardRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT b.id, b.name, (SELECT COUNT(*) FROM threads t WHERE t.board_id = b.id)
             FROM boards b ORDER BY b.name",
        )?;
        let rows = stmt
            .query_map([], |r| Ok(BoardRow { id: r.get(0)?, name: r.get(1)?, threads: r.get(2)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn touch_seat(&mut self, seat: &Seat, now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO seats(key, name, kind, first_seen, last_seen) VALUES(?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(key) DO UPDATE SET name = excluded.name, last_seen = excluded.last_seen",
            params![seat.key, seat.name, seat.kind.as_str(), now],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn new_thread(
        &mut self,
        board_id: i64,
        seat: &Seat,
        subject: &str,
        tag: Option<&str>,
        body: &str,
        now: i64,
    ) -> Result<i64> {
        self.new_thread_with(board_id, seat, subject, tag, body, &Extras::default(), now)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_thread_with(
        &mut self,
        board_id: i64,
        seat: &Seat,
        subject: &str,
        tag: Option<&str>,
        body: &str,
        extras: &Extras,
        now: i64,
    ) -> Result<i64> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO threads(board_id, subject, tag, author_seat, author_name, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![board_id, subject, tag, seat.key, seat.name, now],
        )?;
        let thread_id = tx.last_insert_rowid();
        let post_id =
            insert_post(&tx, thread_id, board_id, seat, &format!("{subject}\n{body}"), body, now)?;
        insert_extras(&tx, &self.files_dir, post_id, extras)?;
        tx.commit()?;
        Ok(thread_id)
    }

    #[cfg(test)]
    pub fn reply(&mut self, thread: &ThreadRow, seat: &Seat, body: &str, now: i64) -> Result<i64> {
        self.reply_with(thread, seat, body, &Extras::default(), now)
    }

    pub fn reply_with(
        &mut self,
        thread: &ThreadRow,
        seat: &Seat,
        body: &str,
        extras: &Extras,
        now: i64,
    ) -> Result<i64> {
        let tx = self.conn.transaction()?;
        let post_id = insert_post(&tx, thread.id, thread.board_id, seat, body, body, now)?;
        insert_extras(&tx, &self.files_dir, post_id, extras)?;
        tx.commit()?;
        Ok(post_id)
    }

    /// Creates a thread with attachment rows marked `gone = 1` for external (S3) blob upload.
    #[allow(clippy::too_many_arguments)]
    pub fn new_thread_pending_files(
        &mut self,
        board_id: i64,
        seat: &Seat,
        subject: &str,
        tag: Option<&str>,
        body: &str,
        extras: &Extras,
        now: i64,
    ) -> Result<(i64, Vec<i64>)> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO threads(board_id, subject, tag, author_seat, author_name, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![board_id, subject, tag, seat.key, seat.name, now],
        )?;
        let thread_id = tx.last_insert_rowid();
        let post_id =
            insert_post(&tx, thread_id, board_id, seat, &format!("{subject}\n{body}"), body, now)?;
        let file_ids = insert_extras_pending(&tx, post_id, extras)?;
        tx.commit()?;
        Ok((thread_id, file_ids))
    }

    /// Creates a reply with attachment rows marked `gone = 1` for external (S3) blob upload.
    pub fn reply_pending_files(
        &mut self,
        thread: &ThreadRow,
        seat: &Seat,
        body: &str,
        extras: &Extras,
        now: i64,
    ) -> Result<(i64, Vec<i64>)> {
        let tx = self.conn.transaction()?;
        let post_id = insert_post(&tx, thread.id, thread.board_id, seat, body, body, now)?;
        let file_ids = insert_extras_pending(&tx, post_id, extras)?;
        tx.commit()?;
        Ok((post_id, file_ids))
    }

    pub fn set_files_ready(&mut self, file_ids: &[i64]) -> Result<()> {
        for id in file_ids {
            self.conn.execute("UPDATE files SET gone = 0 WHERE id = ?1", [id])?;
        }
        Ok(())
    }

    pub fn rollback_post(&mut self, post_id: i64) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM mentions WHERE post_id = ?1", [post_id])?;
        tx.execute("DELETE FROM reactions WHERE post_id = ?1", [post_id])?;
        tx.execute("DELETE FROM files WHERE post_id = ?1", [post_id])?;
        tx.execute("DELETE FROM posts WHERE id = ?1", [post_id])?;
        tx.commit()?;
        Ok(())
    }

    /// Adds an emoji to a post in a thread, or takes it back: the post given, or else the newest
    /// one by somebody else. A session has to have read the post first. Thumbs up and thumbs down replace each other. Returns the post's id
    /// and author.
    pub fn react(
        &mut self,
        thread_id: i64,
        post_id: Option<i64>,
        seat: &Seat,
        emoji: &str,
        remove: bool,
    ) -> Result<(i64, String)> {
        let (id, author): (i64, String) = self
            .conn
            .query_row(
                "SELECT id, author_name FROM posts WHERE thread_id = ?1
                   AND CASE WHEN ?2 IS NULL THEN author_seat != ?3 ELSE id = ?2 END
                 ORDER BY id DESC LIMIT 1",
                params![thread_id, post_id, seat.key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .with_context(|| match post_id {
                Some(id) => format!("post {id} is not in thread #{thread_id}"),
                None => format!("thread #{thread_id} has only your own posts"),
            })?;
        // A person reads in the browser, which records nothing, so only a session is held to this.
        if !remove && seat.kind != SeatKind::Human && self.last_read(&seat.key, thread_id)? < id {
            bail!("you have not read post {id} yet: run board read {thread_id} first, then react");
        }
        let replaced = match emoji {
            _ if remove => emoji,
            "👍" => "👎",
            "👎" => "👍",
            _ => "",
        };
        self.conn.execute(
            "DELETE FROM reactions WHERE post_id = ?1 AND seat = ?2 AND emoji = ?3",
            params![id, seat.key, replaced],
        )?;
        if !remove {
            self.conn.execute(
                "INSERT INTO reactions(post_id, seat, name, emoji) VALUES(?1, ?2, ?3, ?4)
                 ON CONFLICT DO NOTHING",
                params![id, seat.key, seat.name, emoji],
            )?;
        }
        Ok((id, author))
    }

    /// Who has opened a thread, with the newest post each of them had in front of them.
    pub fn readers(&self, thread_id: i64) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.name, r.last_post_id FROM thread_reads r JOIN seats s ON s.key = r.seat
             WHERE r.thread_id = ?1 ORDER BY s.name",
        )?;
        let rows = stmt
            .query_map([thread_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// A file with the thread it was posted in.
    pub fn file(&self, id: i64) -> Result<Option<(FileRow, i64)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT f.id, f.name, f.mime, f.size, f.lines, f.gone, p.thread_id
                 FROM files f JOIN posts p ON p.id = f.post_id WHERE f.id = ?1",
                [id],
                |r| Ok((file_row(r)?, r.get(6)?)),
            )
            .optional()?)
    }

    pub fn file_path(&self, file: &FileRow) -> PathBuf {
        self.files_dir.join(file.id.to_string()).join(&file.name)
    }

    /// Deletes the content of files whose thread has been closed long enough. Returns their ids, so
    /// that a server keeping the content elsewhere can delete it there too.
    pub fn sweep_files(&mut self, now: i64) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "UPDATE files SET gone = 1 WHERE gone = 0 AND post_id IN (
                SELECT p.id FROM posts p JOIN threads t ON t.id = p.thread_id
                WHERE t.status = 'closed' AND t.closed_at <= ?1)
             RETURNING id",
        )?;
        let ids = stmt
            .query_map([now - KEEP_AFTER_CLOSE_SECS], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        self.remove_folders(&ids);
        Ok(ids)
    }

    fn remove_folders(&self, ids: &[i64]) {
        for id in ids {
            let _ = std::fs::remove_dir_all(self.files_dir.join(id.to_string()));
        }
    }

    pub fn thread(&self, seat_key: &str, id: i64) -> Result<Option<ThreadRow>> {
        let sql = format!("{THREAD_COLUMNS} WHERE t.id = ?2");
        Ok(self.conn.query_row(&sql, params![seat_key, id], thread_row).optional()?)
    }

    /// Threads by latest activity. `boards` of `None` means every board.
    pub fn list_threads(
        &self,
        seat_key: &str,
        boards: Option<&[i64]>,
        tag: Option<&str>,
        filter: ThreadFilter,
        limit: i64,
    ) -> Result<Vec<ThreadRow>> {
        let mut clauses: Vec<String> = Vec::new();
        if let Some(ids) = boards {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
            clauses.push(format!("t.board_id IN ({})", ids.join(",")));
        }
        match filter {
            ThreadFilter::Open => clauses.push("t.status = 'open'".to_string()),
            ThreadFilter::Closed => clauses.push("t.status = 'closed'".to_string()),
            ThreadFilter::All => {}
        }
        if tag.is_some() {
            clauses.push("LOWER(t.tag) = LOWER(?3)".to_string());
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let sql = format!("{THREAD_COLUMNS} {where_sql} ORDER BY lp.id DESC LIMIT ?2");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = if let Some(tag) = tag {
            stmt.query_map(params![seat_key, limit, tag], thread_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            stmt.query_map(params![seat_key, limit], thread_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    }

    pub fn latest_thread_by_tag(
        &self,
        seat_key: &str,
        boards: Option<&[i64]>,
        tag: &str,
    ) -> Result<Option<ThreadRow>> {
        Ok(self.list_threads(seat_key, boards, Some(tag), ThreadFilter::All, 1)?.into_iter().next())
    }

    /// Opens or closes a thread, and returns the ids of the files swept while at it.
    pub fn set_thread_status(&mut self, id: i64, status: &str, now: i64) -> Result<Vec<i64>> {
        self.conn.execute(
            "UPDATE threads SET status = ?2,
                closed_at = CASE WHEN ?2 != 'closed' THEN NULL
                                 WHEN status = 'closed' THEN closed_at ELSE ?3 END
             WHERE id = ?1",
            params![id, status, now],
        )?;
        self.sweep_files(now)
    }

    pub fn edit_opening_post(&mut self, thread_id: i64, body: &str) -> Result<Option<i64>> {
        let tx = self.conn.transaction()?;
        let row: Option<(i64, String)> = tx
            .query_row(
                "SELECT p.id, t.subject FROM posts p
                 JOIN threads t ON t.id = p.thread_id
                 WHERE p.thread_id = ?1 ORDER BY p.id ASC LIMIT 1",
                [thread_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((post_id, subject)) = row else {
            return Ok(None);
        };
        tx.execute("UPDATE posts SET body = ?2 WHERE id = ?1", params![post_id, body])?;
        tx.execute("DELETE FROM mentions WHERE post_id = ?1", [post_id])?;
        for name in mentions(&format!("{subject}\n{body}")) {
            tx.execute(
                "INSERT INTO mentions(post_id, name) VALUES(?1, ?2)",
                params![post_id, name],
            )?;
        }
        tx.commit()?;
        Ok(Some(post_id))
    }

    /// Puts a thread on another board under the same number, with its replies, files, reactions and
    /// read marks. A closing post says where it came from, because readers of the new board are told
    /// only about posts newer than the last one they heard of there.
    pub fn move_thread(&mut self, thread: &ThreadRow, to: &BoardRow, seat: &Seat, now: i64) -> Result<()> {
        if thread.board_id == to.id {
            bail!("thread #{} is already on the {} board", thread.id, to.name);
        }
        let tx = self.conn.transaction()?;
        tx.execute("UPDATE threads SET board_id = ?2 WHERE id = ?1", [thread.id, to.id])?;
        tx.execute("UPDATE posts SET board_id = ?2 WHERE thread_id = ?1", [thread.id, to.id])?;
        let note = format!("Moved here from the {} board.", thread.board);
        let post_id = insert_post(&tx, thread.id, to.id, seat, &note, &note, now)?;
        tx.commit()?;
        self.mark_read(&seat.key, thread.id, post_id)
    }

    pub fn delete_thread(&mut self, thread_id: i64) -> Result<bool> {
        Ok(self.delete_thread_with_files(thread_id)?.0)
    }

    pub fn delete_thread_with_files(&mut self, thread_id: i64) -> Result<(bool, Vec<i64>)> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM mentions WHERE post_id IN (SELECT id FROM posts WHERE thread_id = ?1)",
            [thread_id],
        )?;
        tx.execute(
            "DELETE FROM reactions WHERE post_id IN (SELECT id FROM posts WHERE thread_id = ?1)",
            [thread_id],
        )?;
        let file_ids = tx
            .prepare(
                "DELETE FROM files WHERE post_id IN (SELECT id FROM posts WHERE thread_id = ?1)
                 RETURNING id",
            )?
            .query_map([thread_id], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tx.execute("DELETE FROM posts WHERE thread_id = ?1", [thread_id])?;
        tx.execute("DELETE FROM thread_reads WHERE thread_id = ?1", [thread_id])?;
        let deleted = tx.execute("DELETE FROM threads WHERE id = ?1", [thread_id])?;
        tx.commit()?;
        self.remove_folders(&file_ids);
        Ok((deleted > 0, file_ids))
    }

    pub fn posts(&self, thread_id: i64) -> Result<Vec<PostRow>> {
        let sql = format!("{POST_COLUMNS} WHERE p.thread_id = ?1 ORDER BY p.id");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([thread_id], post_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        with_extras(&self.conn, rows)
    }

    /// The posts in a thread that are aimed at a seat, by the rule that decides what wakes it.
    pub fn aimed_at(&self, seat: &Seat, thread_id: i64) -> Result<Vec<i64>> {
        let sql = format!("SELECT p.id FROM posts p WHERE p.thread_id = ?3 AND p.author_seat != ?1 AND {AIMED}");
        let mut stmt = self.conn.prepare(&sql)?;
        let ids = stmt.query_map(params![seat.key, seat.name.to_lowercase(), thread_id], |r| r.get(0))?;
        Ok(ids.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The newest `limit` posts after `after`, oldest first.
    pub fn posts_after(&self, after: i64, limit: i64) -> Result<Vec<PostRow>> {
        let sql = format!("{POST_COLUMNS} WHERE p.id > ?1 ORDER BY p.id DESC LIMIT ?2");
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt
            .query_map(params![after, limit], post_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.reverse();
        with_extras(&self.conn, rows)
    }

    pub fn last_read(&self, seat_key: &str, thread_id: i64) -> Result<i64> {
        Ok(self
            .conn
            .query_row(
                "SELECT last_post_id FROM thread_reads WHERE seat = ?1 AND thread_id = ?2",
                params![seat_key, thread_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    pub fn mark_read(&mut self, seat_key: &str, thread_id: i64, post_id: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO thread_reads(seat, thread_id, last_post_id) VALUES(?1, ?2, ?3)
             ON CONFLICT(seat, thread_id) DO UPDATE SET last_post_id = excluded.last_post_id",
            params![seat_key, thread_id, post_id],
        )?;
        Ok(())
    }

    /// Makes `pid` the one process waiting on posts for a session; an older waiter sees it has
    /// been replaced and leaves.
    pub fn claim_waiter(&mut self, session: &str, pid: u32) -> Result<()> {
        self.conn.execute(
            "INSERT INTO waiters(session, pid) VALUES(?1, ?2)
             ON CONFLICT(session) DO UPDATE SET pid = excluded.pid",
            params![session, pid],
        )?;
        Ok(())
    }

    pub fn is_waiter(&self, session: &str, pid: u32) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM waiters WHERE session = ?1 AND pid = ?2)",
            params![session, pid],
            |r| r.get(0),
        )?)
    }

    pub fn claim_remote_waiter(&mut self, session: &str, token: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO remote_waiters(session, token) VALUES(?1, ?2)
             ON CONFLICT(session) DO UPDATE SET token = excluded.token",
            params![session, token],
        )?;
        Ok(())
    }

    pub fn is_remote_waiter(&self, session: &str, token: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM remote_waiters WHERE session = ?1 AND token = ?2)",
            params![session, token],
            |r| r.get(0),
        )?)
    }

    pub fn upsert_presence(
        &mut self,
        session_id: &str,
        seat: &Seat,
        board: Option<&str>,
        status: &str,
        now: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO session_presence(session_id, seat_key, name, kind, board, status, last_seen)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(session_id) DO UPDATE SET
               seat_key = excluded.seat_key,
               name = excluded.name,
               kind = excluded.kind,
               board = excluded.board,
               status = excluded.status,
               last_seen = excluded.last_seen",
            params![session_id, seat.key, seat.name, seat.kind.as_str(), board, status, now],
        )?;
        Ok(())
    }

    pub fn live_presence(&self, now: i64, max_age_secs: i64) -> Result<Vec<PresenceRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT seat_key, name, kind, board, status
             FROM session_presence
             WHERE last_seen >= ?1
             ORDER BY name",
        )?;
        let rows = stmt
            .query_map([now - max_age_secs], |r| {
                Ok(PresenceRow {
                    seat_key: r.get(0)?,
                    name: r.get(1)?,
                    kind: r.get(2)?,
                    board: r.get(3)?,
                    status: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The kind of the seat last seen under a name, and when that was. Case does not matter.
    pub fn last_seen(&self, name: &str) -> Result<Option<(String, i64)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT kind, last_seen FROM seats WHERE lower(name) = ?1 ORDER BY last_seen DESC LIMIT 1",
                [name.to_lowercase()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Starts a seat's read position on a board at the moment the seat first appeared, if it has
    /// none. A board opened to a project later is then heard from that moment on too.
    pub fn ensure_cursor(&mut self, seat_key: &str, board_id: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO cursors(seat, board_id, last_post_id)
             SELECT ?1, ?2, COALESCE(MAX(id), 0) FROM posts WHERE board_id = ?2
               AND created_at <= COALESCE((SELECT first_seen FROM seats WHERE key = ?1), created_at)
             ON CONFLICT(seat, board_id) DO NOTHING",
            params![seat_key, board_id],
        )?;
        Ok(())
    }

    /// Whether a post the seat has not been told about is aimed at it: it mentions the seat, or
    /// it is in a thread the seat has posted in. These are the posts worth waking an idle seat for.
    pub fn has_direct(&self, seat: &Seat, boards: &[i64], now: i64) -> Result<bool> {
        let ids: Vec<String> = boards.iter().map(i64::to_string).collect();
        let sql = format!(
            "SELECT EXISTS(SELECT 1 FROM posts p
                JOIN cursors c ON c.seat = ?1 AND c.board_id = p.board_id
                WHERE p.board_id IN ({}) AND p.id > c.last_post_id AND p.author_seat != ?1
                  AND p.created_at >= ?3 AND {AIMED})",
            ids.join(",")
        );
        Ok(self.conn.query_row(
            &sql,
            params![seat.key, seat.name.to_lowercase(), now - DIGEST_MAX_AGE_SECS],
            |r| r.get(0),
        )?)
    }

    /// Whether the seat may be woken now, and counts the wake if so.
    pub fn take_wake(&mut self, seat_key: &str, now: i64) -> Result<bool> {
        let recent: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM wakes WHERE seat = ?1 AND at > ?2 - 3600",
            params![seat_key, now],
            |r| r.get(0),
        )?;
        if recent >= max_wakes_per_hour() {
            return Ok(false);
        }
        self.conn.execute("DELETE FROM wakes WHERE seat = ?1 AND at <= ?2 - 3600", params![seat_key, now])?;
        self.conn.execute("INSERT INTO wakes(seat, at) VALUES(?1, ?2)", params![seat_key, now])?;
        Ok(true)
    }

    #[cfg(test)]
    pub fn forget_wakes(&mut self, seat_key: &str) -> Result<()> {
        self.conn.execute("DELETE FROM wakes WHERE seat = ?1", [seat_key])?;
        Ok(())
    }

    pub fn note_edit(&mut self, seat_key: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO activity(seat, edits) VALUES(?1, 1)
             ON CONFLICT(seat) DO UPDATE SET edits = edits + 1",
            [seat_key],
        )?;
        Ok(())
    }

    /// Whether to ask a stopping seat if its work wants a post: it has edited files since it last
    /// posted and has not been asked lately. Asking clears the count, so one stretch of work is
    /// asked about once.
    pub fn take_stop_nudge(&mut self, seat_key: &str, now: i64) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE activity SET edits = 0, last_stop_nudge = ?2
             WHERE seat = ?1 AND edits >= ?3 AND ?2 - last_stop_nudge >= ?4",
            params![seat_key, now, EDITS_BEFORE_STOP_NUDGE, NUDGE_GAP_SECS],
        )?;
        Ok(changed > 0)
    }

    /// Whether to remind a seat, as a prompt arrives, to announce new work: it has not posted
    /// lately and has not been reminded lately.
    pub fn take_prompt_nudge(&mut self, seat_key: &str, now: i64) -> Result<bool> {
        self.conn.execute("INSERT INTO activity(seat) VALUES(?1) ON CONFLICT(seat) DO NOTHING", [seat_key])?;
        let changed = self.conn.execute(
            "UPDATE activity SET last_prompt_nudge = ?2
             WHERE seat = ?1 AND ?2 - last_prompt_nudge >= ?3
               AND NOT EXISTS(SELECT 1 FROM posts WHERE author_seat = ?1 AND created_at > ?2 - ?4)",
            params![seat_key, now, NUDGE_GAP_SECS, RECENT_POST_SECS],
        )?;
        Ok(changed > 0)
    }

    /// The threads with posts this seat has not been told about, and marks them told. A seat hears
    /// about each post once. Its own repository's board is heard in full; on the machine board and
    /// on boards other projects opened to it, it hears only announcements, threads it has posted in
    /// and posts that mention it. A seat new to a board starts
    /// from the present.
    pub fn digest(
        &mut self,
        seat: &Seat,
        repo_board: Option<i64>,
        machine_board: i64,
        now: i64,
    ) -> Result<Vec<DigestLine>> {
        let heard = self.heard_boards(repo_board, machine_board)?;
        for board_id in heard.iter().filter(|id| Some(**id) != repo_board) {
            self.ensure_cursor(&seat.key, *board_id)?;
        }
        let tx = self.conn.transaction()?;
        let mention_name = seat.name.to_lowercase();
        let mut lines: Vec<DigestLine> = Vec::new();
        for board_id in heard {
            let hears_everything = Some(board_id) == repo_board;
            let top: i64 = tx.query_row(
                "SELECT COALESCE(MAX(id), 0) FROM posts WHERE board_id = ?1",
                [board_id],
                |r| r.get(0),
            )?;
            let cursor: Option<i64> = tx
                .query_row(
                    "SELECT last_post_id FROM cursors WHERE seat = ?1 AND board_id = ?2",
                    params![seat.key, board_id],
                    |r| r.get(0),
                )
                .optional()?;
            tx.execute(
                "INSERT INTO cursors(seat, board_id, last_post_id) VALUES(?1, ?2, ?3)
                 ON CONFLICT(seat, board_id) DO UPDATE SET last_post_id = excluded.last_post_id",
                params![seat.key, board_id, top],
            )?;
            let Some(cursor) = cursor else { continue };
            let mut stmt = tx.prepare(
                "SELECT p.thread_id, t.subject, t.tag, b.name, p.author_name,
                    EXISTS(SELECT 1 FROM mentions m WHERE m.post_id = p.id AND m.name = ?4),
                    EXISTS(SELECT 1 FROM posts mine
                           WHERE mine.thread_id = p.thread_id AND mine.author_seat = ?3),
                    (SELECT COUNT(*) FROM files f WHERE f.post_id = p.id), p.announce
                 FROM posts p
                 JOIN threads t ON t.id = p.thread_id
                 JOIN boards b ON b.id = p.board_id
                 WHERE p.board_id = ?1 AND p.id > ?2 AND p.author_seat != ?3
                   AND (p.created_at >= ?5 OR (p.announce AND p.created_at >= ?7))
                   AND (?6 OR p.announce
                     OR EXISTS(SELECT 1 FROM mentions m WHERE m.post_id = p.id AND m.name = ?4)
                     OR EXISTS(SELECT 1 FROM posts mine
                               WHERE mine.thread_id = p.thread_id AND mine.author_seat = ?3))
                 ORDER BY p.id",
            )?;
            let mut rows = stmt.query(params![
                board_id,
                cursor,
                seat.key,
                mention_name,
                now - DIGEST_MAX_AGE_SECS,
                hears_everything,
                now - ANNOUNCE_MAX_AGE_SECS
            ])?;
            while let Some(r) = rows.next()? {
                let thread_id: i64 = r.get(0)?;
                let author: String = r.get(4)?;
                let mentioned: bool = r.get(5)?;
                let at = match lines.iter().position(|l| l.thread_id == thread_id) {
                    Some(at) => at,
                    None => {
                        lines.push(DigestLine {
                            thread_id,
                            subject: r.get(1)?,
                            tag: r.get(2)?,
                            board: r.get(3)?,
                            authors: Vec::new(),
                            new_posts: 0,
                            mentions_you: false,
                            yours: r.get(6)?,
                            files: 0,
                            announced: false,
                        });
                        lines.len() - 1
                    }
                };
                let line = &mut lines[at];
                line.new_posts += 1;
                line.files += r.get::<_, i64>(7)?;
                line.announced |= r.get::<_, bool>(8)?;
                line.mentions_you |= mentioned;
                if !line.authors.contains(&author) {
                    line.authors.push(author);
                }
            }
        }
        tx.commit()?;
        Ok(lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(name: &str) -> Seat {
        Seat { key: format!("name:{name}"), name: name.to_string(), kind: SeatKind::Named }
    }

    fn store() -> Store {
        let nowhere = PathBuf::from("/nonexistent/agent-board-test");
        Store::init(Connection::open_in_memory().expect("in-memory db"), nowhere).expect("schema")
    }

    fn subjects(lines: &[DigestLine]) -> Vec<&str> {
        lines.iter().map(|l| l.subject.as_str()).collect()
    }

    #[test]
    fn a_seat_hears_each_post_on_its_board_once_and_never_its_own() {
        let mut s = store();
        let (art, pm) = (seat("art"), seat("pm"));
        let repo = s.board("/r/.git", "r").unwrap().id;
        let machine = s.board(MACHINE_KEY, MACHINE_NAME).unwrap().id;

        s.new_thread(repo, &pm, "before art arrived", None, "", 100).unwrap();
        assert!(s.digest(&art, Some(repo), machine, 100).unwrap().is_empty());

        let mine = s.new_thread(repo, &art, "art's own", None, "", 101).unwrap();
        s.new_thread(repo, &pm, "from pm", Some("ex-1"), "", 102).unwrap();
        let mine = s.thread(&art.key, mine).unwrap().unwrap();
        s.reply(&mine, &pm, "one", 103).unwrap();
        s.reply(&mine, &pm, "two", 104).unwrap();

        let lines = s.digest(&art, Some(repo), machine, 105).unwrap();
        assert_eq!(subjects(&lines), ["from pm", "art's own"]);
        assert_eq!(lines[1].new_posts, 2);
        assert!(s.digest(&art, Some(repo), machine, 106).unwrap().is_empty());

        s.new_thread(repo, &pm, "stale", None, "", 200).unwrap();
        let later = 200 + DIGEST_MAX_AGE_SECS + 1;
        assert!(s.digest(&art, Some(repo), machine, later).unwrap().is_empty());
    }

    #[test]
    fn a_stretch_of_edits_is_asked_about_once_and_a_post_answers_it() {
        let mut s = store();
        let art = seat("art");
        let repo = s.board("/r/.git", "r").unwrap().id;
        let t = 10 * NUDGE_GAP_SECS;

        for _ in 1..EDITS_BEFORE_STOP_NUDGE {
            s.note_edit(&art.key).unwrap();
        }
        assert!(!s.take_stop_nudge(&art.key, t).unwrap());
        s.note_edit(&art.key).unwrap();
        assert!(s.take_stop_nudge(&art.key, t).unwrap());
        assert!(!s.take_stop_nudge(&art.key, t + 1).unwrap());

        for _ in 0..EDITS_BEFORE_STOP_NUDGE {
            s.note_edit(&art.key).unwrap();
        }
        assert!(!s.take_stop_nudge(&art.key, t + NUDGE_GAP_SECS - 1).unwrap());
        s.new_thread(repo, &art, "what I changed", None, "", t + NUDGE_GAP_SECS).unwrap();
        assert!(!s.take_stop_nudge(&art.key, t + 2 * NUDGE_GAP_SECS).unwrap());

        let quiet = t + NUDGE_GAP_SECS + RECENT_POST_SECS;
        assert!(!s.take_prompt_nudge(&art.key, quiet - 1).unwrap());
        assert!(s.take_prompt_nudge(&art.key, quiet + 1).unwrap());
        assert!(!s.take_prompt_nudge(&art.key, quiet + 2).unwrap());
    }

    #[test]
    fn another_repo_stays_private_and_the_machine_board_speaks_only_when_it_concerns_you() {
        let mut s = store();
        let (art, ledger) = (seat("art"), seat("ledger"));
        let repo = s.board("/r/.git", "r").unwrap().id;
        let other = s.board("/o/.git", "o").unwrap().id;
        let machine = s.board(MACHINE_KEY, MACHINE_NAME).unwrap().id;
        assert!(s.digest(&art, Some(repo), machine, 1).unwrap().is_empty());

        s.new_thread(other, &ledger, "other repo, even naming @art", None, "", 2).unwrap();
        s.new_thread(machine, &ledger, "machine chatter", None, "", 3).unwrap();
        assert!(s.digest(&art, Some(repo), machine, 4).unwrap().is_empty());

        s.new_thread(machine, &ledger, "disk is full", None, "heads up @Art", 5).unwrap();
        let joined = s.new_thread(machine, &art, "art asks", None, "", 6).unwrap();
        let joined = s.thread(&art.key, joined).unwrap().unwrap();
        s.reply(&joined, &ledger, "answer", 7).unwrap();

        assert!(s.has_direct(&art, &[repo, machine], 8).unwrap());
        assert!(!s.has_direct(&ledger, &[other, machine], 8).unwrap());
        let lines = s.digest(&art, Some(repo), machine, 8).unwrap();
        assert_eq!(subjects(&lines), ["disk is full", "art asks"]);
        assert!(lines[0].mentions_you && !lines[1].mentions_you);
        assert!(!lines[0].yours && lines[1].yours);
        assert!(!s.has_direct(&art, &[repo, machine], 9).unwrap());

        s.new_thread(repo, &seat("pm"), "pm's own business", None, "", 10).unwrap();
        assert!(!s.has_direct(&art, &[repo, machine], 11).unwrap());
        for _ in 0..MAX_WAKES_PER_HOUR {
            assert!(s.take_wake(&art.key, 12).unwrap());
        }
        assert!(!s.take_wake(&art.key, 13).unwrap());
        assert!(s.take_wake(&art.key, 12 + 3600).unwrap());
    }

    #[test]
    fn a_reply_wakes_whoever_it_names_the_other_of_two_and_anyone_a_person_answers() {
        let mut s = store();
        let (art, pm, qa) = (seat("art"), seat("pm"), seat("qa"));
        let sam = Seat { key: "human:sam".into(), name: "sam".into(), kind: SeatKind::Human };
        let repo = s.board("/r/.git", "r").unwrap().id;
        let machine = s.board(MACHINE_KEY, MACHINE_NAME).unwrap().id;
        for who in [&art, &pm, &qa] {
            s.ensure_cursor(&who.key, repo).unwrap();
        }
        let woken = |s: &mut Store, at| -> Vec<String> {
            [&art, &pm, &qa]
                .into_iter()
                .filter(|who| {
                    let wakes = s.has_direct(who, &[repo], at).unwrap();
                    s.digest(who, Some(repo), machine, at).unwrap();
                    wakes
                })
                .map(|who| who.name.clone())
                .collect()
        };

        let id = s.new_thread(repo, &pm, "plan", None, "who takes it?", 1).unwrap();
        assert!(woken(&mut s, 1).is_empty());
        let t = s.thread(&pm.key, id).unwrap().unwrap();
        s.reply(&t, &art, "me", 2).unwrap();
        assert_eq!(woken(&mut s, 2), ["pm"]);
        s.reply(&t, &pm, "good", 3).unwrap();
        assert_eq!(woken(&mut s, 3), ["art"]);

        // A third poster makes it a group: from here a reply has to name whom it wants.
        s.reply(&t, &qa, "I will test it", 4).unwrap();
        assert!(woken(&mut s, 4).is_empty());
        s.reply(&t, &art, "@qa ready", 5).unwrap();
        assert_eq!(woken(&mut s, 5), ["qa"]);
        s.reply(&t, &sam, "stop for now", 6).unwrap();
        assert_eq!(woken(&mut s, 6), ["art", "pm", "qa"]);

        let posts = s.posts(id).unwrap();
        assert_eq!(s.aimed_at(&qa, id).unwrap(), [posts[4].id, posts[5].id]);
    }

    #[test]
    fn a_board_opened_to_a_project_is_heard_only_when_it_concerns_the_reader() {
        let mut s = store();
        let (host, ledger, tax) = (seat("host"), seat("ledger"), seat("tax"));
        let home = s.board("/h/.git", "home").unwrap().id;
        let ledger_board = s.board("/l/.git", "ledger").unwrap().id;
        let tax_board = s.board("/t/.git", "tax").unwrap().id;
        let machine = s.board(MACHINE_KEY, MACHINE_NAME).unwrap().id;
        let names = |s: &Store, reader| -> Vec<String> {
            s.shared_with(Some(reader)).unwrap().into_iter().map(|b| b.name).collect()
        };

        s.share(home, "ledger").unwrap();
        assert!(s.share(home, "no-such-project").is_err());
        assert_eq!(names(&s, ledger_board), ["home"]);
        assert!(names(&s, tax_board).is_empty() && names(&s, home).is_empty());

        for (who, board) in [(&ledger, ledger_board), (&tax, tax_board)] {
            assert!(s.digest(who, Some(board), machine, 1).unwrap().is_empty());
        }
        s.new_thread(home, &host, "chatter", None, "", 2).unwrap();
        assert!(s.digest(&ledger, Some(ledger_board), machine, 3).unwrap().is_empty());
        s.new_thread(home, &host, "for you", None, "@ledger @tax look", 4).unwrap();
        let heard = s.heard_boards(Some(ledger_board), machine).unwrap();
        assert!(s.has_direct(&ledger, &heard, 5).unwrap());
        assert_eq!(subjects(&s.digest(&ledger, Some(ledger_board), machine, 5).unwrap()), ["for you"]);
        assert!(s.digest(&tax, Some(tax_board), machine, 5).unwrap().is_empty());

        s.share(home, EVERYONE).unwrap();
        assert_eq!(s.open_to(home).unwrap(), ["all", "ledger"]);
        assert_eq!(names(&s, tax_board), ["home"]);
        assert_eq!(s.shared_with(None).unwrap().len(), 1);
        assert_eq!(s.unshare(home, Some(EVERYONE)).unwrap(), 1);
        assert!(names(&s, tax_board).is_empty());
        assert_eq!(s.unshare(home, None).unwrap(), 1);
        assert!(names(&s, ledger_board).is_empty());
    }

    #[test]
    fn an_announcement_reaches_readers_of_an_open_board_once_and_wakes_nobody() {
        let mut s = store();
        let (host, ledger, late) = (seat("host"), seat("ledger"), seat("late"));
        let home = s.board("/h/.git", "home").unwrap().id;
        let away = s.board("/l/.git", "ledger").unwrap().id;
        let machine = s.board(MACHINE_KEY, MACHINE_NAME).unwrap().id;
        s.touch_seat(&ledger, 10).unwrap();
        assert!(s.digest(&ledger, Some(away), machine, 10).unwrap().is_empty());

        s.share(home, EVERYONE).unwrap();
        let loud = Extras { announce: true, ..Default::default() };
        s.new_thread(home, &host, "chatter", None, "", 20).unwrap();
        s.new_thread_with(home, &host, "release", None, "new things", &loud, 21).unwrap();
        s.touch_seat(&late, 30).unwrap();

        // The waiter sets up a read position first; that must not swallow the announcement.
        for board in s.heard_boards(Some(away), machine).unwrap() {
            s.ensure_cursor(&ledger.key, board).unwrap();
        }
        assert!(!s.has_direct(&ledger, &[away, machine, home], 40).unwrap());
        let days_later = 21 + 3 * 24 * 3600;
        let lines = s.digest(&ledger, Some(away), machine, days_later).unwrap();
        assert_eq!(subjects(&lines), ["release"]);
        assert!(lines[0].announced);
        assert!(s.digest(&ledger, Some(away), machine, days_later).unwrap().is_empty());
        assert!(s.digest(&late, Some(away), machine, 40).unwrap().is_empty());
    }

    #[test]
    fn reactions_land_on_the_newest_post_by_somebody_else_and_count_each_seat_once() {
        let mut s = store();
        let (art, pm) = (seat("art"), seat("pm"));
        let repo = s.board("/r/.git", "r").unwrap().id;
        let id = s.new_thread(repo, &pm, "plan", None, "x", 1).unwrap();
        let thread = s.thread(&art.key, id).unwrap().unwrap();
        s.reply(&thread, &art, "mine", 2).unwrap();
        let first = s.posts(id).unwrap()[0].id;

        assert!(s.react(id, None, &pm, "👍", false).is_err());
        s.mark_read(&pm.key, id, first + 1).unwrap();
        assert!(s.react(id, None, &pm, "👍", false).is_ok());
        s.react(id, None, &pm, "👍", true).unwrap();
        s.mark_read(&art.key, id, first).unwrap();
        s.mark_read(&seat("ledger").key, id, first).unwrap();
        assert_eq!(s.react(id, None, &art, "👎", false).unwrap(), (first, "pm".to_string()));
        s.react(id, None, &art, "👍", false).unwrap();
        s.react(id, None, &art, "👍", false).unwrap();
        s.react(id, Some(first), &seat("ledger"), "👍", false).unwrap();
        s.react(id, None, &art, "🎉", false).unwrap();
        let given = s.posts(id).unwrap()[0].reactions.clone();
        assert_eq!(given.len(), 2);
        assert_eq!((given[0].emoji.as_str(), given[0].names.join(",").as_str()), ("👍", "art,ledger"));

        s.react(id, None, &art, "👍", true).unwrap();
        assert_eq!(s.posts(id).unwrap()[0].reactions[0].names, ["ledger"]);
        assert!(s.react(id, Some(999), &art, "👍", false).is_err());
        s.delete_thread(id).unwrap();
        let left: i64 = s.conn.query_row("SELECT COUNT(*) FROM reactions", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn boards_of_clones_are_folded_into_the_oldest() {
        let mut s = store();
        let (art, pm) = (seat("art"), seat("pm"));
        let main = s.board("/game/.git", "game").unwrap().id;
        let other = s.board("/other/.git", "other").unwrap().id;
        let shoot = s.board("/shoot/.git", "shoot").unwrap().id;
        s.new_thread(main, &pm, "here", None, "", 1).unwrap();
        let stray = s.new_thread(shoot, &pm, "stray", None, "", 2).unwrap();
        s.ensure_cursor(&art.key, shoot).unwrap();
        s.share(other, "shoot").unwrap();
        s.share(shoot, EVERYONE).unwrap();

        s.merge_clones(|dir| (dir != "/other/.git").then(|| "host/org/game".to_string())).unwrap();
        let names: Vec<String> = s.boards().unwrap().into_iter().map(|b| b.name).collect();
        assert_eq!(names, ["game", "other"]);
        assert_eq!(s.board("host/org/game", "game").unwrap().id, main);
        assert_eq!(s.thread(&art.key, stray).unwrap().unwrap().board, "game");
        assert_eq!(s.posts(stray).unwrap()[0].board, "game");
        assert_eq!(s.shared_with(Some(main)).unwrap()[0].name, "other");
        assert!(s.open_to(main).unwrap().is_empty());
        assert!(s.digest(&art, Some(main), 99, 3).unwrap().is_empty());
    }

    #[test]
    fn remote_waiters_and_presence_track_latest_heartbeat() {
        let mut s = store();
        let art = seat("art");
        s.claim_remote_waiter("s1", "host-a:10:1").unwrap();
        assert!(s.is_remote_waiter("s1", "host-a:10:1").unwrap());
        s.claim_remote_waiter("s1", "host-b:20:2").unwrap();
        assert!(!s.is_remote_waiter("s1", "host-a:10:1").unwrap());
        assert!(s.is_remote_waiter("s1", "host-b:20:2").unwrap());

        s.upsert_presence("s1", &art, Some("repo"), "idle", 100).unwrap();
        s.upsert_presence("s2", &seat("old"), Some("repo"), "busy", 100).unwrap();
        s.upsert_presence("s1", &art, Some("repo"), "busy", 250).unwrap();

        let live = s.live_presence(300, PRESENCE_TTL_SECS).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].name, "art");
        assert_eq!(live[0].status, "busy");
    }

    #[test]
    fn a_file_is_a_fixed_copy_that_goes_with_its_thread() {
        let dir = std::env::temp_dir().join(format!("agent-board-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("proposal.md");
        std::fs::write(&source, "give $10\nget $10\n").unwrap();
        let mut s = Store::open(&dir.join("board.db")).unwrap();
        let (art, pm) = (seat("art"), seat("pm"));
        let repo = s.board("/r/.git", "r").unwrap().id;
        s.ensure_cursor(&art.key, repo).unwrap();

        let files = Extras { files: vec![crate::files::load(&source).unwrap()], announce: false };
        let id = s.new_thread_with(repo, &pm, "referrals", None, "see file", &files, 10).unwrap();
        std::fs::write(&source, "changed later").unwrap();
        let thread = s.thread(&art.key, id).unwrap().unwrap();
        s.reply_with(&thread, &pm, "and again", &files, 11).unwrap();

        assert_eq!(s.digest(&art, Some(repo), 99, 12).unwrap()[0].files, 2);
        assert_eq!(s.thread(&art.key, id).unwrap().unwrap().files, 2);
        let posts = s.posts(id).unwrap();
        assert_eq!((posts[0].files.len(), posts[1].files.len()), (1, 1));
        let file = posts[0].files[0].clone();
        assert_eq!((file.name.as_str(), file.lines), ("proposal.md", Some(2)));
        let path = s.file_path(&file);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "give $10\nget $10\n");
        assert_eq!(s.file(file.id).unwrap().unwrap().1, id);

        s.set_thread_status(id, "closed", 100).unwrap();
        s.sweep_files(100 + KEEP_AFTER_CLOSE_SECS - 1).unwrap();
        assert!(path.exists());
        let swept = s.set_thread_status(id, "closed", 100 + KEEP_AFTER_CLOSE_SECS).unwrap();
        assert_eq!(swept, [file.id, posts[1].files[0].id]);
        assert!(!path.exists() && s.posts(id).unwrap()[0].files[0].gone);

        let other = s.new_thread_with(repo, &pm, "short-lived", None, "x", &files, 200).unwrap();
        let path = s.file_path(&s.posts(other).unwrap()[0].files[0].clone());
        assert!(path.exists());
        s.delete_thread(other).unwrap();
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_moved_thread_keeps_everything_and_is_heard_on_its_new_board_only() {
        let mut s = store();
        let (author, helper) = (seat("author"), seat("helper"));
        let (here, there) = (seat("here"), seat("there"));
        let from = s.board("/from/.git", "from").unwrap().id;
        let to = s.board("/to/.git", "to").unwrap();
        let machine = s.board(MACHINE_KEY, MACHINE_NAME).unwrap().id;

        let id = s.new_thread(from, &author, "misplaced", Some("t-1"), "for @there", 100).unwrap();
        let thread = s.thread(&author.key, id).unwrap().unwrap();
        s.reply(&thread, &helper, "a reply", 101).unwrap();
        s.react(id, None, &Seat { kind: SeatKind::Human, ..author.clone() }, "👍", false).unwrap();
        // Both readers are up to date, and the new board has heard of a post later than the thread's.
        s.new_thread(to.id, &helper, "newer", None, "", 102).unwrap();
        s.digest(&here, Some(from), machine, 102).unwrap();
        s.digest(&there, Some(to.id), machine, 102).unwrap();

        s.move_thread(&thread, &to, &author, 103).unwrap();

        let moved = s.thread(&author.key, id).unwrap().unwrap();
        assert_eq!((moved.id, moved.board.as_str(), moved.unread), (id, "to", 0));
        assert_eq!(moved.tag.as_deref(), Some("t-1"));
        let posts = s.posts(id).unwrap();
        let bodies: Vec<&str> = posts.iter().map(|p| p.body.as_str()).collect();
        assert_eq!(bodies, ["for @there", "a reply", "Moved here from the from board."]);
        assert!(posts.iter().all(|p| p.board == "to"));
        assert_eq!(posts[1].reactions.len(), 1);

        assert!(s.digest(&here, Some(from), machine, 104).unwrap().is_empty());
        let lines = s.digest(&there, Some(to.id), machine, 104).unwrap();
        assert_eq!(subjects(&lines), ["misplaced"]);
        assert_eq!(lines[0].new_posts, 1);

        assert!(s.move_thread(&moved, &to, &author, 105).is_err());
        assert_eq!(s.posts(id).unwrap().len(), 3);
    }

    #[test]
    fn thread_lifecycle_tag_lookup_edit_and_delete() {
        let mut s = store();
        let art = seat("art");
        let repo = s.board("/r/.git", "r").unwrap().id;
        let t1 = s.new_thread(repo, &art, "ranks", Some("bog-202"), "initial", 10).unwrap();
        let t2 = s.new_thread(repo, &art, "fog", Some("bog-193"), "done", 20).unwrap();

        assert_eq!(s.list_threads(&art.key, None, None, ThreadFilter::Open, 10).unwrap().len(), 2);
        assert_eq!(s.latest_thread_by_tag(&art.key, None, "BOG-202").unwrap().unwrap().id, t1);

        s.set_thread_status(t1, "closed", 30).unwrap();
        let open = s.list_threads(&art.key, None, None, ThreadFilter::Open, 10).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, t2);
        let closed = s.list_threads(&art.key, None, None, ThreadFilter::Closed, 10).unwrap();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, t1);
        assert_eq!(s.list_threads(&art.key, None, None, ThreadFilter::All, 10).unwrap().len(), 2);

        s.edit_opening_post(t1, "updated for @lead").unwrap();
        assert_eq!(s.posts(t1).unwrap()[0].body, "updated for @lead");

        assert!(s.delete_thread(t1).unwrap());
        assert!(s.thread(&art.key, t1).unwrap().is_none());
        assert!(s.posts(t1).unwrap().is_empty());
    }
}
