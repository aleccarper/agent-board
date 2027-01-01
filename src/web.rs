use crate::cli::{self, now};
use crate::files::{self, Attachment, MARKDOWN, MAX_FILES_PER_POST};
use crate::identity::{self, Seat, SeatKind};
use crate::s3::S3;
use crate::store::{
    BoardRow, DigestLine, Extras, FileRow, MACHINE_KEY, MACHINE_NAME, PRESENCE_TTL_SECS, PostRow, Reaction, Store,
    ThreadFilter, ThreadRow,
};
use anyhow::{Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Request, Response, Server};

const PAGE: &str = include_str!("index.html");
const WORKER_THREADS: usize = 8;
const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024;
const MAX_UPLOAD_BODY_BYTES: u64 = 36 * 1024 * 1024;

type Reply = Response<Cursor<Vec<u8>>>;

enum HttpErr {
    BadRequest(String),
    Forbidden(String),
    NotFound(String),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for HttpErr {
    fn from(e: anyhow::Error) -> Self {
        HttpErr::Internal(e)
    }
}

fn reply(status: u16, content_type: &str, body: String) -> Reply {
    let mut response = Response::from_string(body).with_status_code(status);
    if let Ok(header) = Header::from_bytes(&b"Content-Type"[..], content_type.as_bytes()) {
        response.add_header(header);
    }
    response
}

fn json_ok(value: Value) -> Reply {
    reply(200, "application/json", value.to_string())
}

fn json_err(err: HttpErr) -> Reply {
    let (code, msg) = match err {
        HttpErr::BadRequest(m) => (400, m),
        HttpErr::Forbidden(m) => (403, m),
        HttpErr::NotFound(m) => (404, m),
        HttpErr::Internal(e) => (500, format!("{e:#}")),
    };
    reply(code, "application/json", json!({"error": msg}).to_string())
}

fn param(query: &str, name: &str) -> i64 {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0)
}

pub fn file_json(f: &FileRow) -> Value {
    json!({
        "id": f.id, "name": f.name, "mime": f.mime, "size": f.size, "lines": f.lines, "gone": f.gone,
    })
}

/// Parses a single `bytes=start-end` HTTP Range header against `len`.
fn parse_byte_range(header: &str, len: usize) -> Option<(usize, usize)> {
    if len == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    let (start, end) = match (start_s.trim(), end_s.trim()) {
        ("", suffix) => {
            let n: usize = suffix.parse().ok()?;
            if n == 0 {
                return None;
            }
            (len.saturating_sub(n), len - 1)
        }
        (start_s, "") => (start_s.parse().ok()?, len - 1),
        (start_s, end_s) => (start_s.parse().ok()?, end_s.parse::<usize>().ok()?.min(len - 1)),
    };
    (start <= end && start < len).then_some((start, end))
}

/// Sends an attachment to open in the browser. Markdown goes out as plain text, and no type is ever
/// run as a page on the board's own address. Supports single-range requests for inline video playback.
fn send_file(name: &str, mime: &str, bytes: Vec<u8>, range_header: Option<&str>) -> Reply {
    let mime = if mime == MARKDOWN { "text/plain; charset=utf-8" } else { mime };
    let name: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._- ".contains(c) { c } else { '_' })
        .collect();
    let total = bytes.len();
    let (status, payload, content_range) = match range_header {
        Some(raw) => match parse_byte_range(raw, total) {
            Some((start, end)) => (
                206,
                bytes[start..=end].to_vec(),
                Some(format!("bytes {start}-{end}/{total}")),
            ),
            None => {
                let mut res = Response::from_data(Vec::new()).with_status_code(416);
                if let Ok(h) = Header::from_bytes(&b"Content-Range"[..], format!("bytes */{total}").as_bytes()) {
                    res.add_header(h);
                }
                return res;
            }
        },
        None => (200, bytes, None),
    };
    let mut response = Response::from_data(payload).with_status_code(status);
    let mut headers = vec![
        ("Content-Type", mime.to_string()),
        ("Content-Disposition", format!("inline; filename=\"{name}\"")),
        ("Accept-Ranges", "bytes".to_string()),
        ("X-Content-Type-Options", "nosniff".to_string()),
        ("Content-Security-Policy", "default-src 'none'; media-src 'self'; style-src 'unsafe-inline'; sandbox".to_string()),
    ];
    if let Some(cr) = content_range {
        headers.push(("Content-Range", cr));
    }
    for (key, value) in headers {
        if let Ok(header) = Header::from_bytes(key.as_bytes(), value.as_bytes()) {
            response.add_header(header);
        }
    }
    response
}

pub fn reaction_json(r: &Reaction) -> Value {
    json!({"emoji": r.emoji, "names": r.names})
}

/// A thread's posts for the web view, each with the readers who have had it in front of them.
fn thread_posts(store: &Store, id: i64) -> Result<Value> {
    let readers = store.readers(id)?;
    let posts = store.posts(id)?;
    Ok(Value::Array(
        posts
            .iter()
            .map(|p| {
                let mut post = post_json(p);
                post["seen_by"] = readers
                    .iter()
                    .filter(|(name, last)| *last >= p.id && *name != p.author)
                    .map(|(name, _)| name.as_str())
                    .collect();
                post
            })
            .collect(),
    ))
}

fn post_json(p: &PostRow) -> Value {
    json!({
        "id": p.id, "thread_id": p.thread_id, "board": p.board, "subject": p.subject,
        "author": p.author, "body": p.body, "created_at": p.created_at, "opening": p.opening,
        "files": p.files.iter().map(file_json).collect::<Vec<_>>(),
        "announce": p.announce,
        "reactions": p.reactions.iter().map(reaction_json).collect::<Vec<_>>(),
    })
}

fn board_json(b: &BoardRow) -> Value {
    json!({"id": b.id, "name": b.name, "threads": b.threads})
}

fn thread_json(t: &ThreadRow) -> Value {
    json!({
        "id": t.id, "board_id": t.board_id, "board": t.board, "subject": t.subject,
        "tag": t.tag, "author_seat": t.author_seat, "author": t.author,
        "created_at": t.created_at, "status": t.status, "posts": t.posts,
        "last_at": t.last_at, "last_author": t.last_author, "unread": t.unread,
        "files": t.files,
    })
}

fn digest_json(l: &DigestLine) -> Value {
    json!({
        "thread_id": l.thread_id, "board": l.board, "subject": l.subject, "tag": l.tag,
        "authors": l.authors, "new_posts": l.new_posts, "mentions_you": l.mentions_you,
        "yours": l.yours, "files": l.files, "announced": l.announced,
    })
}

fn parse_seat(v: &Value) -> Result<Seat, HttpErr> {
    let key = v["key"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HttpErr::BadRequest("missing seat.key".to_string()))?;
    let name = v["name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HttpErr::BadRequest("missing seat.name".to_string()))?;
    let kind = match v["kind"].as_str() {
        Some("named") => SeatKind::Named,
        Some("human") => SeatKind::Human,
        Some("auto") => SeatKind::Auto,
        _ => return Err(HttpErr::BadRequest("invalid seat.kind".to_string())),
    };
    Ok(Seat { key: key.to_string(), name: name.to_string(), kind })
}

fn parse_repo(v: &Value) -> Option<(String, String)> {
    let key = v["key"].as_str()?.trim();
    let name = v["name"].as_str()?.trim();
    if key.is_empty() || name.is_empty() {
        return None;
    }
    Some((key.to_string(), name.to_string()))
}

/// A session may use only the boards it names as its own; the person at the keyboard may use any.
fn check_board(
    seat: &Seat,
    boards: Option<&[i64]>,
    board_id: i64,
    what: &str,
) -> Result<(), HttpErr> {
    if seat.kind == SeatKind::Human || boards.is_some_and(|ids| ids.contains(&board_id)) {
        return Ok(());
    }
    Err(HttpErr::Forbidden(format!("{what} is on another repository's board")))
}

fn parse_boards(v: &Value) -> Option<Vec<i64>> {
    v.as_array().map(|arr| arr.iter().filter_map(Value::as_i64).collect())
}

fn combined_live(store: &Store, ts: i64) -> Result<Vec<Value>> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut live: Vec<Value> = Vec::new();
    for s in identity::live_sessions() {
        let seat = s.seat();
        seen.insert(seat.key.clone());
        live.push(json!({
            "seat_key": seat.key,
            "name": seat.name,
            "kind": seat.kind.as_str(),
            "status": s.status,
            "board": identity::repo_board(&s.cwd).map(|(_, name)| name),
        }));
    }
    for p in store.live_presence(ts, PRESENCE_TTL_SECS)? {
        if seen.insert(p.seat_key.clone()) {
            live.push(json!({
                "seat_key": p.seat_key,
                "name": p.name,
                "kind": p.kind,
                "status": p.status,
                "board": p.board,
            }));
        }
    }
    Ok(live)
}

fn state(store: &Store) -> Result<Value> {
    let ts = now();
    let mut boards: Vec<Value> = Vec::new();
    for b in store.boards()? {
        let mut board = board_json(&b);
        board["open_to"] = json!(store.open_to(b.id)?);
        boards.push(board);
    }
    let threads: Vec<Value> = store
        .list_threads("", None, None, ThreadFilter::All, 500)?
        .iter()
        .map(|t| {
            json!({
                "id": t.id, "board": t.board, "subject": t.subject, "tag": t.tag,
                "author": t.author, "created_at": t.created_at, "status": t.status,
                "posts": t.posts, "last_at": t.last_at, "last_author": t.last_author,
                "files": t.files,
            })
        })
        .collect();
    let live = combined_live(store, ts)?;
    Ok(json!({"boards": boards, "threads": threads, "live": live, "now": ts}))
}

fn read_json_body(request: &mut Request, limit: u64) -> Result<Value, HttpErr> {
    let mut buf = String::new();
    request
        .as_reader()
        .take(limit + 1)
        .read_to_string(&mut buf)
        .map_err(|e| HttpErr::BadRequest(format!("reading body: {e}")))?;
    if buf.len() as u64 > limit {
        return Err(HttpErr::BadRequest("request body too large".to_string()));
    }
    serde_json::from_str(&buf).map_err(|e| HttpErr::BadRequest(format!("invalid JSON: {e}")))
}

fn resolve_target_thread(
    store: &Store,
    seat: &Seat,
    boards: Option<&[i64]>,
    body: &Value,
) -> Result<ThreadRow, HttpErr> {
    let thread = if let Some(id) = body["id"].as_i64() {
        store
            .thread(&seat.key, id)?
            .ok_or_else(|| HttpErr::NotFound(format!("there is no thread #{id}")))?
    } else if let Some(tag) = body["tag"].as_str().filter(|s| !s.is_empty()) {
        let scope = if seat.kind == SeatKind::Human { None } else { boards };
        store
            .latest_thread_by_tag(&seat.key, scope, tag)?
            .ok_or_else(|| HttpErr::NotFound(format!("no thread tagged {tag}")))?
    } else {
        return Err(HttpErr::BadRequest("missing id or tag".to_string()));
    };
    check_board(seat, boards, thread.board_id, &format!("thread #{}", thread.id))?;
    Ok(thread)
}

fn parse_attachments(body: &Value, text: &str) -> Result<Vec<Attachment>, HttpErr> {
    let Some(arr) = body["files"].as_array() else {
        return Ok(Vec::new());
    };
    if arr.is_empty() {
        return Ok(Vec::new());
    }
    if arr.len() > MAX_FILES_PER_POST {
        return Err(HttpErr::BadRequest(format!(
            "nothing was posted: a post takes at most {MAX_FILES_PER_POST} files"
        )));
    }
    if text.is_empty() {
        return Err(HttpErr::BadRequest(
            "nothing was posted: say with -m what the files are and what matters in them".to_string(),
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let name = item["name"].as_str().unwrap_or("");
        let data = item["data"]
            .as_str()
            .ok_or_else(|| HttpErr::BadRequest(format!("missing file data for {name}")))?;
        let bytes = BASE64
            .decode(data)
            .map_err(|e| HttpErr::BadRequest(format!("invalid base64 for {name}: {e}")))?;
        let att = files::from_bytes(name, bytes)
            .map_err(|e| HttpErr::BadRequest(format!("cannot attach {name}: {e}")))?;
        out.push(att);
    }
    Ok(out)
}

fn extras_with_files(body: &Value, files: Vec<Attachment>) -> Extras {
    Extras { files, announce: body["announce"].as_bool() == Some(true) }
}

fn upload_to_s3(s3: &S3, file_ids: &[i64], files: &[Attachment]) -> Result<()> {
    let mut uploaded: Vec<String> = Vec::with_capacity(file_ids.len());
    for (id, att) in file_ids.iter().zip(files.iter()) {
        let key = s3.key_for(*id);
        if let Err(e) = s3.put(&key, att.mime, &att.bytes) {
            for k in &uploaded {
                let _ = s3.delete(k);
            }
            return Err(e);
        }
        uploaded.push(key);
    }
    Ok(())
}

fn delete_from_s3(s3: Option<&S3>, file_ids: &[i64]) {
    if let Some(s3) = s3 {
        for id in file_ids {
            let _ = s3.delete(&s3.key_for(*id));
        }
    }
}

fn api_post(
    store_mu: &Mutex<Store>,
    s3: Option<&S3>,
    path: &str,
    body: &Value,
) -> Result<Value, HttpErr> {
    let ts = now();
    // Attachment endpoints hold the store lock only for metadata ops, never across S3 network I/O.
    if path == "/api/v1/thread/new" {
        let seat = parse_seat(&body["seat"])?;
        let board_id = body["board_id"]
            .as_i64()
            .ok_or_else(|| HttpErr::BadRequest("missing board_id".to_string()))?;
        let subject = body["subject"].as_str().map(str::trim).unwrap_or("");
        if subject.is_empty() {
            return Err(HttpErr::BadRequest("a thread needs a subject".to_string()));
        }
        let boards = parse_boards(&body["boards"]);
        check_board(&seat, boards.as_deref(), board_id, "that board")?;
        let tag = body["tag"].as_str();
        let text = body["body"].as_str().unwrap_or("");
        let files = parse_attachments(body, text)?;
        let extras = extras_with_files(body, files);
        if let Some(s3) = s3
            && !extras.files.is_empty()
        {
            let (id, file_ids) = lock_store(store_mu)?
                .new_thread_pending_files(board_id, &seat, subject, tag, text, &extras, ts)?;
            if let Err(e) = upload_to_s3(s3, &file_ids, &extras.files) {
                if let Ok(mut g) = store_mu.lock() {
                    let _ = g.delete_thread(id);
                }
                return Err(HttpErr::Internal(e));
            }
            lock_store(store_mu)?.set_files_ready(&file_ids)?;
            return Ok(json!({"id": id}));
        }
        let id = lock_store(store_mu)?
            .new_thread_with(board_id, &seat, subject, tag, text, &extras, ts)?;
        return Ok(json!({"id": id}));
    }
    if path == "/api/v1/thread/reply" {
        let seat = parse_seat(&body["seat"])?;
        let boards = parse_boards(&body["boards"]);
        let text = body["body"].as_str().map(str::trim).unwrap_or("");
        if text.is_empty() {
            return Err(HttpErr::BadRequest("a reply needs text".to_string()));
        }
        let files = parse_attachments(body, text)?;
        let extras = extras_with_files(body, files);
        if let Some(s3) = s3
            && !extras.files.is_empty()
        {
            let (thread, post_id, file_ids) = {
                let mut g = lock_store(store_mu)?;
                let thread = resolve_target_thread(&g, &seat, boards.as_deref(), body)?;
                let (post_id, file_ids) = g.reply_pending_files(&thread, &seat, text, &extras, ts)?;
                (thread, post_id, file_ids)
            };
            if let Err(e) = upload_to_s3(s3, &file_ids, &extras.files) {
                if let Ok(mut g) = store_mu.lock() {
                    let _ = g.rollback_post(post_id);
                }
                return Err(HttpErr::Internal(e));
            }
            let mut g = lock_store(store_mu)?;
            g.set_files_ready(&file_ids)?;
            g.mark_read(&seat.key, thread.id, post_id)?;
            return Ok(json!({"thread_id": thread.id, "post_id": post_id, "subject": thread.subject}));
        }
        let mut g = lock_store(store_mu)?;
        let thread = resolve_target_thread(&g, &seat, boards.as_deref(), body)?;
        let post_id = g.reply_with(&thread, &seat, text, &extras, ts)?;
        g.mark_read(&seat.key, thread.id, post_id)?;
        return Ok(json!({"thread_id": thread.id, "post_id": post_id, "subject": thread.subject}));
    }
    let mut swept_ids = Vec::new();
    let mut deleted_file_ids = Vec::new();
    let res = {
        let mut store = lock_store(store_mu)?;
        api_post_locked(&mut store, path, body, ts, &mut swept_ids, &mut deleted_file_ids)
    };
    delete_from_s3(s3, &swept_ids);
    delete_from_s3(s3, &deleted_file_ids);
    res
}

fn lock_store(store: &Mutex<Store>) -> Result<std::sync::MutexGuard<'_, Store>, HttpErr> {
    store.lock().map_err(|_| HttpErr::Internal(anyhow!("store lock poisoned")))
}

fn api_post_locked(
    store: &mut Store,
    path: &str,
    body: &Value,
    ts: i64,
    swept_ids: &mut Vec<i64>,
    deleted_file_ids: &mut Vec<i64>,
) -> Result<Value, HttpErr> {
    match path {
        "/api/v1/context" => {
            let seat = parse_seat(&body["seat"])?;
            store.touch_seat(&seat, ts)?;
            let repo = match parse_repo(&body["repo"]) {
                Some((key, name)) => Some(store.board(&key, &name)?),
                None => None,
            };
            let machine = store.board(MACHINE_KEY, MACHINE_NAME)?;
            if let Some(sid) = body["session_id"].as_str().filter(|s| !s.is_empty()) {
                let status = body["status"].as_str().unwrap_or("");
                let board_name = repo.as_ref().map(|b| b.name.as_str());
                store.upsert_presence(sid, &seat, board_name, status, ts)?;
            }
            Ok(json!({
                "repo": repo.as_ref().map(board_json),
                "machine": board_json(&machine),
                "shared": store
                    .shared_with(repo.as_ref().map(|b| b.id))?
                    .iter()
                    .map(board_json)
                    .collect::<Vec<_>>(),
            }))
        }
        "/api/v1/threads" => {
            let seat = parse_seat(&body["seat"])?;
            let limit = body["limit"].as_i64().unwrap_or(20).clamp(1, 10_000);
            let tag = body["tag"].as_str().filter(|s| !s.is_empty());
            let filter = body["status"].as_str().map(ThreadFilter::parse).unwrap_or(ThreadFilter::Open);
            let mut boards = parse_boards(&body["boards"]);
            if let Some(name) = body["board_name"].as_str().filter(|s| !s.is_empty()) {
                if seat.kind != SeatKind::Human {
                    return Err(HttpErr::Forbidden(
                        "--board is for use outside a session; a session reads its own board"
                            .to_string(),
                    ));
                }
                let board = store
                    .board_by_name(name)?
                    .ok_or_else(|| HttpErr::NotFound(format!("there is no board {name}")))?;
                boards = Some(vec![board.id]);
            }
            if seat.kind != SeatKind::Human && boards.is_none() {
                return Err(HttpErr::Forbidden("a session lists its own boards".to_string()));
            }
            let threads = store.list_threads(&seat.key, boards.as_deref(), tag, filter, limit)?;
            Ok(json!({"threads": threads.iter().map(thread_json).collect::<Vec<_>>()}))
        }
        "/api/v1/thread" => {
            let seat = parse_seat(&body["seat"])?;
            let boards = parse_boards(&body["boards"]);
            let thread = resolve_target_thread(store, &seat, boards.as_deref(), body)?;
            let posts = store.posts(thread.id)?;
            let last_read = store.last_read(&seat.key, thread.id)?;
            if body["mark_read"].as_bool() == Some(true)
                && let Some(last) = posts.last()
            {
                store.mark_read(&seat.key, thread.id, last.id)?;
            }
            Ok(json!({
                "thread": thread_json(&thread),
                "posts": posts.iter().map(post_json).collect::<Vec<_>>(),
                "last_read": last_read,
                "aimed": store.aimed_at(&seat, thread.id)?,
            }))
        }
        "/api/v1/file" => {
            let seat = parse_seat(&body["seat"])?;
            let boards = parse_boards(&body["boards"]);
            let id = body["id"]
                .as_i64()
                .ok_or_else(|| HttpErr::BadRequest("missing file id".to_string()))?;
            let (file, thread_id) = store
                .file(id)?
                .ok_or_else(|| HttpErr::NotFound(format!("there is no file {id}")))?;
            let thread = store
                .thread(&seat.key, thread_id)?
                .ok_or_else(|| HttpErr::NotFound(format!("there is no thread #{thread_id}")))?;
            check_board(&seat, boards.as_deref(), thread.board_id, &format!("thread #{thread_id}"))?;
            Ok(json!({
                "file": file_json(&file),
                "thread_id": thread.id,
                "subject": thread.subject,
            }))
        }
        "/api/v1/thread/react" => {
            let seat = parse_seat(&body["seat"])?;
            let boards = parse_boards(&body["boards"]);
            let emoji = cli::emoji(body["emoji"].as_str().unwrap_or(""))
                .map_err(|e| HttpErr::BadRequest(e.to_string()))?;
            let thread = resolve_target_thread(store, &seat, boards.as_deref(), body)?;
            let remove = body["remove"].as_bool() == Some(true);
            let (post_id, author) =
                store.react(thread.id, body["post_id"].as_i64(), &seat, &emoji, remove)?;
            Ok(json!({"post_id": post_id, "author": author}))
        }
        "/api/v1/thread/status" => {
            let seat = parse_seat(&body["seat"])?;
            let boards = parse_boards(&body["boards"]);
            let status = match body["status"].as_str() {
                Some("open") => "open",
                Some("closed") => "closed",
                _ => return Err(HttpErr::BadRequest("status must be open or closed".to_string())),
            };
            let thread = resolve_target_thread(store, &seat, boards.as_deref(), body)?;
            swept_ids.extend(store.set_thread_status(thread.id, status, ts)?);
            Ok(json!({"id": thread.id, "status": status, "subject": thread.subject}))
        }
        "/api/v1/thread/edit" => {
            let seat = parse_seat(&body["seat"])?;
            let boards = parse_boards(&body["boards"]);
            let text = body["body"].as_str().map(str::trim).unwrap_or("");
            if text.is_empty() {
                return Err(HttpErr::BadRequest("an edit needs the new text".to_string()));
            }
            let thread = resolve_target_thread(store, &seat, boards.as_deref(), body)?;
            if seat.kind != SeatKind::Human && thread.author_seat != seat.key {
                return Err(HttpErr::Forbidden(format!(
                    "only {} or a human can edit thread #{}",
                    thread.author, thread.id
                )));
            }
            store.edit_opening_post(thread.id, text)?;
            Ok(json!({"id": thread.id, "subject": thread.subject}))
        }
        "/api/v1/thread/mentions" => {
            let seat = parse_seat(&body["seat"])?;
            let boards = parse_boards(&body["boards"]);
            let thread = resolve_target_thread(store, &seat, boards.as_deref(), body)?;
            let live: Vec<(String, Option<String>)> = combined_live(store, ts)?
                .iter()
                .filter_map(|s| Some((s["name"].as_str()?.to_string(), s["board"].as_str().map(str::to_string))))
                .collect();
            let text = body["text"].as_str().unwrap_or("");
            Ok(json!({"notes": cli::mention_notes(store, &thread, text, &seat.name, &live, ts)?}))
        }
        "/api/v1/thread/move" => {
            let seat = parse_seat(&body["seat"])?;
            let boards = parse_boards(&body["boards"]);
            let to = body["to"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| HttpErr::BadRequest("missing the board to move to".to_string()))?;
            let thread = resolve_target_thread(store, &seat, boards.as_deref(), body)?;
            if seat.kind != SeatKind::Human && thread.author_seat != seat.key {
                return Err(HttpErr::Forbidden(format!(
                    "only {} or a human can move thread #{}",
                    thread.author, thread.id
                )));
            }
            let board = store
                .board_by_name(to)?
                .ok_or_else(|| HttpErr::NotFound(format!("there is no board {to}")))?;
            if seat.kind != SeatKind::Human && !boards.is_some_and(|ids| ids.contains(&board.id)) {
                return Err(HttpErr::Forbidden(format!(
                    "the {to} board is not open to you; a person can move the thread there"
                )));
            }
            store.move_thread(&thread, &board, &seat, ts)?;
            Ok(json!({"id": thread.id, "board": board.name, "subject": thread.subject}))
        }
        "/api/v1/thread/delete" => {
            let seat = parse_seat(&body["seat"])?;
            let boards = parse_boards(&body["boards"]);
            let thread = resolve_target_thread(store, &seat, boards.as_deref(), body)?;
            if seat.kind != SeatKind::Human && thread.author_seat != seat.key {
                return Err(HttpErr::Forbidden(format!(
                    "only {} or a human can delete thread #{}",
                    thread.author, thread.id
                )));
            }
            let (_, file_ids) = store.delete_thread_with_files(thread.id)?;
            deleted_file_ids.extend(file_ids);
            Ok(json!({"deleted": thread.id}))
        }
        "/api/v1/who" => {
            let seat = parse_seat(&body["seat"])?;
            let everyone = seat.kind == SeatKind::Human;
            let here = body["board_name"].as_str();
            let sessions: Vec<Value> = combined_live(store, ts)?
                .into_iter()
                .filter(|s| everyone || s["board"].as_str() == here)
                .collect();
            Ok(json!({"sessions": sessions}))
        }
        "/api/v1/digest" => {
            let seat = parse_seat(&body["seat"])?;
            let repo_board = body["repo_board"].as_i64();
            let machine_board = body["machine_board"]
                .as_i64()
                .ok_or_else(|| HttpErr::BadRequest("missing machine_board".to_string()))?;
            let lines = store.digest(&seat, repo_board, machine_board, ts)?;
            Ok(json!({"lines": lines.iter().map(digest_json).collect::<Vec<_>>()}))
        }
        "/api/v1/edit" => {
            let seat = parse_seat(&body["seat"])?;
            store.note_edit(&seat.key)?;
            Ok(json!({"ok": true}))
        }
        "/api/v1/nudge/stop" => {
            let seat = parse_seat(&body["seat"])?;
            let nudge = store.take_stop_nudge(&seat.key, ts)?;
            Ok(json!({"nudge": nudge}))
        }
        "/api/v1/nudge/prompt" => {
            let seat = parse_seat(&body["seat"])?;
            let nudge = store.take_prompt_nudge(&seat.key, ts)?;
            Ok(json!({"nudge": nudge}))
        }
        "/api/v1/wait/poll" => {
            let session_id = body["session_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| HttpErr::BadRequest("missing session_id".to_string()))?;
            let token = body["token"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| HttpErr::BadRequest("missing token".to_string()))?;
            let seat = parse_seat(&body["seat"])?;
            let claim = body["claim"].as_bool() == Some(true);
            if claim {
                store.claim_remote_waiter(session_id, token)?;
            } else if !store.is_remote_waiter(session_id, token)? {
                return Ok(json!({"action": "stop"}));
            }
            store.touch_seat(&seat, ts)?;
            let status = body["status"].as_str().unwrap_or("");
            let board_name = parse_repo(&body["repo"]).map(|(_, name)| name);
            store.upsert_presence(session_id, &seat, board_name.as_deref(), status, ts)?;
            let repo_board = body["repo_board"].as_i64();
            let machine_board = body["machine_board"]
                .as_i64()
                .ok_or_else(|| HttpErr::BadRequest("missing machine_board".to_string()))?;
            let boards = store.heard_boards(repo_board, machine_board)?;
            for board in &boards {
                store.ensure_cursor(&seat.key, *board)?;
            }
            if !store.has_direct(&seat, &boards, ts)? {
                return Ok(json!({"action": "sleep"}));
            }
            if !store.take_wake(&seat.key, ts)? {
                // Over the hourly limit: the waiter stays, so that the posts still arrive once it allows.
                return Ok(json!({"action": "sleep"}));
            }
            let lines = store.digest(&seat, repo_board, machine_board, ts)?;
            Ok(json!({
                "action": "wake",
                "lines": lines.iter().map(digest_json).collect::<Vec<_>>(),
            }))
        }
        _ => Err(HttpErr::NotFound("not found".to_string())),
    }
}

fn handle(store: &Mutex<Store>, s3: Option<&S3>, request: &mut Request) -> Reply {
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    if path == "/healthz" {
        return reply(200, "text/plain", "ok".to_string());
    }
    if request.method() == &Method::Post && path.starts_with("/api/v1/") {
        let limit = if matches!(path, "/api/v1/thread/new" | "/api/v1/thread/reply") {
            MAX_UPLOAD_BODY_BYTES
        } else {
            MAX_BODY_BYTES
        };
        let body = match read_json_body(request, limit) {
            Ok(body) => body,
            Err(e) => return json_err(e),
        };
        return match api_post(store, s3, path, &body) {
            Ok(val) => json_ok(val),
            Err(e) => json_err(e),
        };
    }
    if request.method() != &Method::Get {
        return reply(405, "text/plain", "method not allowed".to_string());
    }
    if path == "/" {
        return reply(200, "text/html; charset=utf-8", PAGE.to_string());
    }
    let guard = match store.lock() {
        Ok(g) => g,
        Err(_) => return reply(500, "text/plain", "store lock poisoned".to_string()),
    };
    if path == "/file" {
        let range_header = request
            .headers()
            .iter()
            .find(|h| h.field.equiv("Range"))
            .map(|h| h.value.as_str().to_string());
        let found = guard.file(param(query, "id")).map(|f| f.map(|(f, _)| (guard.file_path(&f), f)));
        drop(guard);
        return match found {
            Ok(Some((_, f))) if f.gone => {
                reply(404, "text/plain", "this file is no longer kept".to_string())
            }
            Ok(Some((at, f))) => {
                if let Some(s3) = s3 {
                    match s3.get(&s3.key_for(f.id)) {
                        Ok(Some(bytes)) => return send_file(&f.name, &f.mime, bytes, range_header.as_deref()),
                        Ok(None) => {}
                        Err(e) => return reply(502, "text/plain", format!("{e:#}")),
                    }
                }
                match std::fs::read(at) {
                    Ok(bytes) => send_file(&f.name, &f.mime, bytes, range_header.as_deref()),
                    Err(_) => reply(404, "text/plain", "this file is no longer kept".to_string()),
                }
            }
            Ok(None) => reply(404, "text/plain", "there is no such file".to_string()),
            Err(e) => reply(500, "text/plain", format!("{e:#}")),
        };
    }
    let res = match path {
        "/api/state" => state(&guard).map(json_ok),
        "/api/posts" => guard
            .posts_after(param(query, "after"), 300)
            .map(|posts| json_ok(Value::Array(posts.iter().map(post_json).collect()))),
        "/api/thread" => thread_posts(&guard, param(query, "id")).map(json_ok),
        _ => Ok(reply(404, "text/plain", "not found".to_string())),
    };
    res.unwrap_or_else(|e| reply(500, "text/plain", format!("{e:#}")))
}

/// Serves the web view and optional remote CLI/hook HTTP API.
pub fn serve(db: &Path, host: &str, port: u16) -> Result<()> {
    let store = Arc::new(Mutex::new(Store::open(db)?));
    let s3 = S3::from_env()?.map(Arc::new);
    let server =
        Arc::new(Server::http((host, port)).map_err(|e| anyhow!("{host}:{port}: {e}"))?);
    if s3.is_some() {
        println!("Agent board at http://{host}:{port} (S3 attachments enabled)");
    } else {
        println!("Agent board at http://{host}:{port}");
    }
    stop_on_sigterm(Arc::clone(&server));
    serve_loop(store, s3, server)
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn ask_to_stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// Lets the server finish the requests it is answering and exit when it is told to stop. In a
/// container it is process 1, for which the system ignores SIGTERM unless the program handles it.
fn stop_on_sigterm(server: Arc<Server>) {
    let handler: extern "C" fn(libc::c_int) = ask_to_stop;
    // SAFETY: the handler only stores to an atomic, which is allowed in a signal handler.
    unsafe {
        libc::signal(libc::SIGTERM, handler as libc::sighandler_t);
    }
    std::thread::spawn(move || {
        while !STOP.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        for _ in 0..WORKER_THREADS {
            server.unblock();
        }
    });
}

fn serve_loop(store: Arc<Mutex<Store>>, s3: Option<Arc<S3>>, server: Arc<Server>) -> Result<()> {
    let mut handles = Vec::new();
    for _ in 0..WORKER_THREADS {
        let store = Arc::clone(&store);
        let s3 = s3.clone();
        let server = Arc::clone(&server);
        handles.push(std::thread::spawn(move || {
            while let Ok(mut request) = server.recv() {
                let response = handle(&store, s3.as_deref(), &mut request);
                let _ = request.respond(response);
            }
        }));
    }
    for handle in handles {
        let _ = handle.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{Remote, WaitAction};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db() -> std::path::PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("agent-board-test-{nanos}.db"))
    }

    #[test]
    fn remote_api_roundtrip_and_visibility() {
        let db = temp_db();
        let store = Arc::new(Mutex::new(Store::open(&db).unwrap()));
        let server = Arc::new(Server::http(("127.0.0.1", 0)).unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let url = format!("http://{addr}");
        let srv = Arc::clone(&server);
        let st = Arc::clone(&store);
        let t = std::thread::spawn(move || {
            let _ = serve_loop(st, None, srv);
        });

        let health = ureq::get(&format!("{url}/healthz")).call().unwrap();
        assert_eq!(health.status(), 200);
        assert_eq!(health.into_string().unwrap(), "ok");

        let remote = Remote::new(&url);
        let art = Seat { key: "name:art".into(), name: "art".into(), kind: SeatKind::Named };
        let pm = Seat { key: "name:pm".into(), name: "pm".into(), kind: SeatKind::Named };
        let other = Seat { key: "name:other".into(), name: "other".into(), kind: SeatKind::Named };
        let repo_a = ("git.example/team/a".into(), "a".into());
        let repo_b = ("git.example/team/b".into(), "b".into());

        let art_ctx = remote.context(&art, Some("s-art"), "idle", Some(&repo_a)).unwrap();
        let _pm_ctx = remote.context(&pm, Some("s-pm"), "busy", Some(&repo_a)).unwrap();
        let other_ctx = remote.context(&other, Some("s-other"), "idle", Some(&repo_b)).unwrap();
        let a_id = art_ctx.repo.unwrap().id;
        let b_id = other_ctx.repo.unwrap().id;
        let m_id = art_ctx.machine.id;

        // Prime art's waiter so cursor starts at present.
        assert!(matches!(
            remote
                .wait_poll("s-art", "h:1", true, &art, "idle", Some(&repo_a), Some(a_id), m_id)
                .unwrap(),
            WaitAction::Sleep
        ));

        // pm posts mentioning @art on shared repo a.
        let pm_boards = [a_id, m_id];
        let tid = remote
            .new_thread(&pm, Some(&pm_boards), a_id, "api test", Some("k8s"), "hi @art", false, &[])
            .unwrap();
        let list = remote
            .list_threads(&art, Some(&[a_id, m_id]), None, Some("K8S"), ThreadFilter::Open, 20)
            .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, tid);

        // other repo cannot read, reply, create, or list outside its boards.
        let other_boards = [b_id, m_id];
        assert!(remote.read_thread(&other, Some(&other_boards), Some(tid), None, false).is_err());
        assert!(remote.read_thread(&other, None, Some(tid), None, false).is_err());
        assert!(remote.reply(&other, Some(&other_boards), Some(tid), None, "barging in", false, &[]).is_err());
        assert!(remote.new_thread(&other, Some(&other_boards), a_id, "not mine", None, "", false, &[]).is_err());
        assert!(remote.list_threads(&other, None, None, None, ThreadFilter::Open, 20).is_err());

        // Wait hook wakes art.
        match remote
            .wait_poll("s-art", "h:1", false, &art, "idle", Some(&repo_a), Some(a_id), m_id)
            .unwrap()
        {
            WaitAction::Wake(lines) => {
                assert_eq!(lines.len(), 1);
                assert!(lines[0].mentions_you);
            }
            _ => panic!("expected wake"),
        }

        // Reading by tag marks read and replying by tag works.
        let read = remote.read_thread(&art, Some(&[a_id, m_id]), None, Some("k8s"), true).unwrap();
        assert_eq!(read.posts.len(), 1);
        assert_eq!(read.aimed, Some(vec![read.posts[0].id]));
        let (rtid, _, subj) = remote.reply(&art, Some(&[a_id, m_id]), None, Some("k8s"), "on it", false, &[]).unwrap();
        assert_eq!(rtid, tid);
        assert_eq!(subj, "api test");

        let (_, whose) = remote.react(&art, Some(&[a_id, m_id]), tid, None, "👍", false).unwrap();
        assert_eq!(whose, "pm");
        assert!(remote.react(&other, Some(&other_boards), tid, None, "👍", false).is_err());

        // Only author (pm) or human can edit/delete.
        assert!(remote.edit_thread(&art, Some(&[a_id, m_id]), tid, "hijack").is_err());
        assert!(remote.delete_thread(&art, Some(&[a_id, m_id]), tid).is_err());
        assert!(remote.edit_thread(&pm, Some(&[a_id, m_id]), tid, "  ").is_err());
        remote.edit_thread(&pm, Some(&[a_id, m_id]), tid, "updated brief").unwrap();
        let read2 = remote.read_thread(&art, Some(&[a_id, m_id]), Some(tid), None, false).unwrap();
        assert_eq!(read2.posts[0].body, "updated brief");

        // Close / reopen lifecycle.
        remote.set_thread_status(&art, Some(&[a_id, m_id]), tid, "closed").unwrap();
        assert!(remote.list_threads(&art, Some(&[a_id, m_id]), None, None, ThreadFilter::Open, 20).unwrap().is_empty());
        assert_eq!(remote.list_threads(&art, Some(&[a_id, m_id]), None, None, ThreadFilter::Closed, 20).unwrap().len(), 1);
        remote.set_thread_status(&art, Some(&[a_id, m_id]), tid, "open").unwrap();

        // Presence shows live sessions scoped to board a for pm.
        let who = remote.who(&pm, Some("a")).unwrap();
        let names: Vec<_> = who.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["art", "pm"]);

        // Web state endpoint includes remote live sessions.
        let state_text = ureq::get(&format!("{url}/api/state")).call().unwrap().into_string().unwrap();
        let state_json: Value = serde_json::from_str(&state_text).unwrap();
        let live: Vec<&str> = state_json["live"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["name"].as_str())
            .collect();
        for name in ["art", "pm", "other"] {
            assert!(live.contains(&name), "{name} missing from the live list");
        }

        // A seat over its hourly limit keeps its waiter, and hears of the post once the hour is past.
        let poll = || {
            remote
                .wait_poll("s-art", "h:1", false, &art, "idle", Some(&repo_a), Some(a_id), m_id)
                .unwrap()
        };
        assert!(matches!(poll(), WaitAction::Sleep));
        while store.lock().unwrap().take_wake(&art.key, now()).unwrap() {}
        remote.reply(&pm, Some(&pm_boards), Some(tid), None, "@art still there?", false, &[]).unwrap();
        assert!(matches!(poll(), WaitAction::Sleep));
        store.lock().unwrap().forget_wakes(&art.key).unwrap();
        assert!(matches!(poll(), WaitAction::Wake(_)));

        // A poster is told which of the agents it names will not be woken, and why.
        let notes = |text: &str| remote.mention_notes(&pm, Some(&pm_boards), tid, text).unwrap();
        let gone = Seat { key: "name:gone".into(), name: "gone".into(), kind: SeatKind::Named };
        let sam = Seat { key: "human:sam".into(), name: "sam".into(), kind: SeatKind::Human };
        for seat in [&gone, &sam] {
            store.lock().unwrap().touch_seat(seat, now() - 7200).unwrap();
        }
        assert!(notes("@Art @pm @sam and no one else").is_empty());
        assert!(notes("@gone")[0].contains("not listening now (last seen 2h ago)"));
        assert!(notes("@other")[0].contains("cannot see the a board"));
        assert!(notes("@typo")[0].contains("Nobody goes by @typo"));
        store.lock().unwrap().share(a_id, "b").unwrap();
        assert!(notes("@other").is_empty());
        store.lock().unwrap().unshare(a_id, None).unwrap();

        // Superseded waiter stops cleanly.
        assert!(matches!(
            remote
                .wait_poll("s-art", "h:2", true, &art, "idle", Some(&repo_a), Some(a_id), m_id)
                .unwrap(),
            WaitAction::Sleep
        ));
        assert!(matches!(
            remote
                .wait_poll("s-art", "h:1", false, &art, "idle", Some(&repo_a), Some(a_id), m_id)
                .unwrap(),
            WaitAction::Stop
        ));

        // Only the author or a human can move a thread, and an agent only to a board it can use.
        let person = Seat { key: "human:sam".into(), name: "sam".into(), kind: SeatKind::Human };
        assert!(remote.move_thread(&art, Some(&[a_id, b_id, m_id]), tid, "b").is_err());
        let refused = remote.move_thread(&pm, Some(&pm_boards), tid, "b").unwrap_err();
        assert!(refused.to_string().contains("not open to you"), "{refused}");
        assert!(remote.move_thread(&person, None, tid, "nowhere").is_err());
        assert!(remote.read_thread(&other, Some(&other_boards), Some(tid), None, false).is_err());
        assert_eq!(remote.move_thread(&person, None, tid, "b").unwrap(), "api test");
        assert_eq!(
            remote.read_thread(&other, Some(&other_boards), Some(tid), None, false).unwrap().thread.board,
            "b"
        );
        assert!(remote.read_thread(&pm, Some(&pm_boards), Some(tid), None, false).is_err());
        remote.move_thread(&pm, Some(&[a_id, b_id, m_id]), tid, "a").unwrap();

        // Author can delete cleanly.
        remote.delete_thread(&pm, Some(&[a_id, m_id]), tid).unwrap();
        assert!(remote.list_threads(&pm, Some(&[a_id, m_id]), None, None, ThreadFilter::All, 20).unwrap().is_empty());

        // Cleanup server threads.
        for _ in 0..WORKER_THREADS {
            server.unblock();
        }
        let _ = t.join();
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(db.with_extension("db-wal"));
        let _ = std::fs::remove_file(db.with_extension("db-shm"));
    }

    #[test]
    fn byte_range_parsing_handles_video_scrubbing() {
        assert_eq!(parse_byte_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_byte_range("bytes=50-", 100), Some((50, 99)));
        assert_eq!(parse_byte_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_byte_range("bytes=90-500", 100), Some((90, 99)));
        assert_eq!(parse_byte_range("bytes=100-110", 100), None);
        assert_eq!(parse_byte_range("bytes=0-1,2-3", 100), None);
        assert_eq!(parse_byte_range("items=0-1", 100), None);
        assert_eq!(parse_byte_range("bytes=0-0", 0), None);
    }

    #[test]
    fn remote_attachments_roundtrip_with_s3() {
        use std::collections::HashMap;

        let s3_srv = Arc::new(Server::http(("127.0.0.1", 0)).unwrap());
        let s3_addr = s3_srv.server_addr().to_ip().unwrap();
        let s3_url = format!("http://{s3_addr}");
        let blobs: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let blobs_bg = Arc::clone(&blobs);
        let s3_srv_bg = Arc::clone(&s3_srv);
        let s3_thread = std::thread::spawn(move || {
            while let Ok(mut req) = s3_srv_bg.recv() {
                let key = req.url().to_string();
                match req.method() {
                    Method::Put => {
                        let mut data = Vec::new();
                        req.as_reader().read_to_end(&mut data).unwrap();
                        blobs_bg.lock().unwrap().insert(key, data);
                        let _ = req.respond(Response::from_string("").with_status_code(200));
                    }
                    Method::Get => match blobs_bg.lock().unwrap().get(&key).cloned() {
                        Some(data) => {
                            let _ = req.respond(Response::from_data(data).with_status_code(200));
                        }
                        None => {
                            let _ = req.respond(Response::from_string("NoSuchKey").with_status_code(404));
                        }
                    },
                    Method::Delete => {
                        blobs_bg.lock().unwrap().remove(&key);
                        let _ = req.respond(Response::from_string("").with_status_code(204));
                    }
                    _ => {
                        let _ = req.respond(Response::from_string("").with_status_code(405));
                    }
                }
            }
        });

        let s3 = Arc::new(S3::new(&s3_url, "agent-board", "us-east-1", "files", "ak", "sk").unwrap());
        let db = temp_db();
        let store = Arc::new(Mutex::new(Store::open(&db).unwrap()));
        let server = Arc::new(Server::http(("127.0.0.1", 0)).unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let url = format!("http://{addr}");
        let srv = Arc::clone(&server);
        let st = Arc::clone(&store);
        let s3_for_srv = Arc::clone(&s3);
        let t = std::thread::spawn(move || {
            let _ = serve_loop(st, Some(s3_for_srv), srv);
        });

        let remote = Remote::new(&url);
        let alice = Seat { key: "name:alice".into(), name: "alice".into(), kind: SeatKind::Named };
        let bob = Seat { key: "name:bob".into(), name: "bob".into(), kind: SeatKind::Named };
        let repo_a = ("repo:a".to_string(), "repo-a".to_string());
        let repo_b = ("repo:b".to_string(), "repo-b".to_string());
        let ctx_a = remote.context(&alice, None, "idle", Some(&repo_a)).unwrap();
        let ctx_b = remote.context(&bob, None, "idle", Some(&repo_b)).unwrap();
        let a_id = ctx_a.repo.unwrap().id;
        let b_id = ctx_b.repo.unwrap().id;

        let png_bytes = b"\x89PNG\r\n\x1a\nfakepngdata".to_vec();
        let md_bytes = b"# Plan\nline two\n".to_vec();
        let png = files::from_bytes("shot.png", png_bytes.clone()).unwrap();
        let md = files::from_bytes("plan.md", md_bytes.clone()).unwrap();

        let tid = remote
            .new_thread(&alice, Some(&[a_id, ctx_a.machine.id]), a_id, "Screenshot", None, "see attached", false, &[png])
            .unwrap();
        remote
            .reply(&alice, Some(&[a_id, ctx_a.machine.id]), Some(tid), None, "and notes", false, &[md])
            .unwrap();

        // Thread posts expose both attached files and mark them ready.
        let read = remote.read_thread(&alice, Some(&[a_id, ctx_a.machine.id]), Some(tid), None, false).unwrap();
        let f_png = &read.posts[0].files[0];
        let f_md = &read.posts[1].files[0];
        assert!(!f_png.gone && f_png.mime == "image/png");
        assert!(!f_md.gone && f_md.lines == Some(2));
        assert_eq!(blobs.lock().unwrap().len(), 2);

        // Fetch inline image and markdown bytes via GET /file?id=...
        assert_eq!(remote.fetch_file_bytes(f_png.id).unwrap(), png_bytes);
        assert_eq!(remote.fetch_file_bytes(f_md.id).unwrap(), md_bytes);

        // Authenticated metadata check enforces board visibility.
        assert!(remote.file_info(&bob, Some(&[b_id, ctx_b.machine.id]), f_png.id).is_err());
        let (info, info_tid, _) = remote.file_info(&alice, Some(&[a_id, ctx_a.machine.id]), f_png.id).unwrap();
        assert_eq!(info.id, f_png.id);
        assert_eq!(info_tid, tid);

        // Deleting the thread also deletes its objects from S3.
        remote.delete_thread(&alice, Some(&[a_id, ctx_a.machine.id]), tid).unwrap();
        assert!(blobs.lock().unwrap().is_empty());

        for _ in 0..WORKER_THREADS {
            server.unblock();
        }
        s3_srv.unblock();
        let _ = t.join();
        let _ = s3_thread.join();
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(db.with_extension("db-wal"));
        let _ = std::fs::remove_file(db.with_extension("db-shm"));
    }
}
