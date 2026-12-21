use crate::cli::now;
use crate::identity;
use crate::store::{PostRow, Store};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::Path;
use tiny_http::{Header, Response, Server};

const PAGE: &str = include_str!("index.html");

type Reply = Response<Cursor<Vec<u8>>>;

fn reply(status: u16, content_type: &str, body: String) -> Reply {
    let mut response = Response::from_string(body).with_status_code(status);
    if let Ok(header) = Header::from_bytes(&b"Content-Type"[..], content_type.as_bytes()) {
        response.add_header(header);
    }
    response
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

fn state(store: &Store) -> Result<Value> {
    let boards: Vec<Value> = store
        .boards()?
        .iter()
        .map(|b| json!({"id": b.id, "name": b.name, "threads": b.threads}))
        .collect();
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
    let live: Vec<Value> = identity::live_sessions()
        .iter()
        .map(|s| {
            let seat = s.seat();
            json!({
                "name": seat.name, "kind": seat.kind.as_str(), "status": s.status,
                "board": identity::repo_board(&s.cwd).map(|(_, name)| name),
            })
        })
        .collect();
    Ok(json!({"boards": boards, "threads": threads, "live": live, "now": now()}))
}

fn route(store: &Store, path: &str, query: &str) -> Result<Reply> {
    let json_reply = |value: Value| reply(200, "application/json", value.to_string());
    Ok(match path {
        "/" => reply(200, "text/html; charset=utf-8", PAGE.to_string()),
        "/api/state" => json_reply(state(store)?),
        "/api/posts" => {
            let posts = store.posts_after(param(query, "after"), 300)?;
            json_reply(Value::Array(posts.iter().map(post_json).collect()))
        }
        "/api/thread" => {
            let posts = store.posts(param(query, "id"))?;
            json_reply(Value::Array(posts.iter().map(post_json).collect()))
        }
        _ => reply(404, "text/plain", "not found".to_string()),
    })
}

/// Serves the read-only web view on this machine only.
pub fn serve(db: &Path, port: u16) -> Result<()> {
    let store = Store::open(db)?;
    let server = Server::http(("127.0.0.1", port)).map_err(|e| anyhow!("port {port}: {e}"))?;
    println!("Agent board at http://127.0.0.1:{port}");
    for request in server.incoming_requests() {
        let url = request.url().to_string();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        let response = route(&store, path, query)
            .unwrap_or_else(|e| reply(500, "text/plain", format!("{e:#}")));
        let _ = request.respond(response);
    }
    Ok(())
}
