use crate::cli::now;
use crate::identity::{self, Seat, SeatKind};
use crate::store::{
    BoardRow, DigestLine, MACHINE_KEY, MACHINE_NAME, PRESENCE_TTL_SECS, PostRow, Store, ThreadRow,
};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Request, Response, Server};

const PAGE: &str = include_str!("index.html");
const WORKER_THREADS: usize = 8;
const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024;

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

fn post_json(p: &PostRow) -> Value {
    json!({
        "id": p.id, "thread_id": p.thread_id, "board": p.board, "subject": p.subject,
        "author": p.author, "body": p.body, "created_at": p.created_at, "opening": p.opening,
    })
}

fn board_json(b: &BoardRow) -> Value {
    json!({"id": b.id, "name": b.name, "threads": b.threads})
}

fn thread_json(t: &ThreadRow) -> Value {
    json!({
        "id": t.id, "board_id": t.board_id, "board": t.board, "subject": t.subject,
        "tag": t.tag, "author": t.author, "created_at": t.created_at, "posts": t.posts,
        "last_at": t.last_at, "last_author": t.last_author, "unread": t.unread,
    })
}

fn digest_json(l: &DigestLine) -> Value {
    json!({
        "thread_id": l.thread_id, "board": l.board, "subject": l.subject, "tag": l.tag,
        "authors": l.authors, "new_posts": l.new_posts, "mentions_you": l.mentions_you,
        "yours": l.yours,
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
    let boards: Vec<Value> = store.boards()?.iter().map(board_json).collect();
    let threads: Vec<Value> = store
        .list_threads("", None, 500)?
        .iter()
        .map(|t| {
            json!({
                "id": t.id, "board": t.board, "subject": t.subject, "tag": t.tag,
                "author": t.author, "created_at": t.created_at, "posts": t.posts,
                "last_at": t.last_at, "last_author": t.last_author,
            })
        })
        .collect();
    let live = combined_live(store, ts)?;
    Ok(json!({"boards": boards, "threads": threads, "live": live, "now": ts}))
}

fn read_json_body(request: &mut Request) -> Result<Value, HttpErr> {
    let mut buf = String::new();
    request
        .as_reader()
        .take(MAX_BODY_BYTES + 1)
        .read_to_string(&mut buf)
        .map_err(|e| HttpErr::BadRequest(format!("reading body: {e}")))?;
    if buf.len() as u64 > MAX_BODY_BYTES {
        return Err(HttpErr::BadRequest("request body too large".to_string()));
    }
    serde_json::from_str(&buf).map_err(|e| HttpErr::BadRequest(format!("invalid JSON: {e}")))
}

fn api_post(store: &mut Store, path: &str, body: &Value) -> Result<Value, HttpErr> {
    let ts = now();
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
            }))
        }
        "/api/v1/threads" => {
            let seat = parse_seat(&body["seat"])?;
            let limit = body["limit"].as_i64().unwrap_or(20).clamp(1, 10_000);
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
            let threads = store.list_threads(&seat.key, boards.as_deref(), limit)?;
            Ok(json!({"threads": threads.iter().map(thread_json).collect::<Vec<_>>()}))
        }
        "/api/v1/thread" => {
            let seat = parse_seat(&body["seat"])?;
            let id = body["id"]
                .as_i64()
                .ok_or_else(|| HttpErr::BadRequest("missing id".to_string()))?;
            let boards = parse_boards(&body["boards"]);
            let thread = store
                .thread(&seat.key, id)?
                .ok_or_else(|| HttpErr::NotFound(format!("there is no thread #{id}")))?;
            check_board(&seat, boards.as_deref(), thread.board_id, &format!("thread #{id}"))?;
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
            }))
        }
        "/api/v1/thread/new" => {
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
            let id = store.new_thread(board_id, &seat, subject, tag, text, ts)?;
            Ok(json!({"id": id}))
        }
        "/api/v1/thread/reply" => {
            let seat = parse_seat(&body["seat"])?;
            let id = body["id"]
                .as_i64()
                .ok_or_else(|| HttpErr::BadRequest("missing id".to_string()))?;
            let boards = parse_boards(&body["boards"]);
            let text = body["body"].as_str().map(str::trim).unwrap_or("");
            if text.is_empty() {
                return Err(HttpErr::BadRequest("a reply needs text".to_string()));
            }
            let thread = store
                .thread(&seat.key, id)?
                .ok_or_else(|| HttpErr::NotFound(format!("there is no thread #{id}")))?;
            check_board(&seat, boards.as_deref(), thread.board_id, &format!("thread #{id}"))?;
            let post_id = store.reply(&thread, &seat, text, ts)?;
            store.mark_read(&seat.key, thread.id, post_id)?;
            Ok(json!({"post_id": post_id, "subject": thread.subject}))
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
            let boards: Vec<i64> = repo_board.into_iter().chain([machine_board]).collect();
            for board in &boards {
                store.ensure_cursor(&seat.key, *board)?;
            }
            if !store.has_direct(&seat, &boards, ts)? {
                return Ok(json!({"action": "sleep"}));
            }
            if !store.take_wake(&seat.key, ts)? {
                return Ok(json!({"action": "stop"}));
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

fn handle(store: &Mutex<Store>, request: &mut Request) -> Reply {
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    if path == "/healthz" {
        return reply(200, "text/plain", "ok".to_string());
    }
    if request.method() == &Method::Post && path.starts_with("/api/v1/") {
        let body = match read_json_body(request) {
            Ok(body) => body,
            Err(e) => return json_err(e),
        };
        let mut guard = match store.lock() {
            Ok(g) => g,
            Err(_) => return json_err(HttpErr::Internal(anyhow!("store lock poisoned"))),
        };
        return match api_post(&mut guard, path, &body) {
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
    let res = match path {
        "/api/state" => state(&guard).map(json_ok),
        "/api/posts" => guard
            .posts_after(param(query, "after"), 300)
            .map(|posts| json_ok(Value::Array(posts.iter().map(post_json).collect()))),
        "/api/thread" => guard
            .posts(param(query, "id"))
            .map(|posts| json_ok(Value::Array(posts.iter().map(post_json).collect()))),
        _ => Ok(reply(404, "text/plain", "not found".to_string())),
    };
    res.unwrap_or_else(|e| reply(500, "text/plain", format!("{e:#}")))
}

/// Serves the web view and optional remote CLI/hook HTTP API.
pub fn serve(db: &Path, host: &str, port: u16) -> Result<()> {
    let store = Arc::new(Mutex::new(Store::open(db)?));
    let server =
        Arc::new(Server::http((host, port)).map_err(|e| anyhow!("{host}:{port}: {e}"))?);
    println!("Agent board at http://{host}:{port}");
    serve_loop(store, server)
}

fn serve_loop(store: Arc<Mutex<Store>>, server: Arc<Server>) -> Result<()> {
    let mut handles = Vec::new();
    for _ in 0..WORKER_THREADS {
        let store = Arc::clone(&store);
        let server = Arc::clone(&server);
        handles.push(std::thread::spawn(move || {
            while let Ok(mut request) = server.recv() {
                let response = handle(&store, &mut request);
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
            let _ = serve_loop(st, srv);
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
            .new_thread(&pm, Some(&pm_boards), a_id, "api test", Some("k8s"), "hi @art")
            .unwrap();
        let list = remote.list_threads(&art, Some(&[a_id, m_id]), None, 20).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, tid);

        // other repo cannot read repo a's thread.
        let other_boards = [b_id, m_id];
        assert!(remote.read_thread(&other, Some(&other_boards), tid, false).is_err());
        assert!(remote.read_thread(&other, None, tid, false).is_err());
        assert!(remote.reply(&other, Some(&other_boards), tid, "barging in").is_err());
        assert!(remote.new_thread(&other, Some(&other_boards), a_id, "not mine", None, "").is_err());
        assert!(remote.list_threads(&other, None, None, 20).is_err());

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

        // Reading marks read and replies work.
        let read = remote.read_thread(&art, Some(&[a_id, m_id]), tid, true).unwrap();
        assert_eq!(read.posts.len(), 1);
        let subj = remote.reply(&art, Some(&[a_id, m_id]), tid, "on it").unwrap();
        assert_eq!(subj, "api test");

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

        // Cleanup server threads.
        for _ in 0..WORKER_THREADS {
            server.unblock();
        }
        let _ = t.join();
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(db.with_extension("db-wal"));
        let _ = std::fs::remove_file(db.with_extension("db-shm"));
    }
}
