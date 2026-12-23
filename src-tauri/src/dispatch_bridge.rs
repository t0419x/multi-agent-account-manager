//! Local dispatch bridge: a loopback-only HTTP endpoint so a local
//! commander process (e.g. Rio) can post group-chat dispatches without
//! clipboard pasting or approval taps.
//!
//! - Binds 127.0.0.1 only (default port 8791, `DIEHAO_DISPATCH_PORT`).
//! - `DIEHAO_DISPATCH=0` disables it entirely.
//! - Bearer token auth: `DIEHAO_DISPATCH_TOKEN`, or generated once into
//!   `<app_data_dir>/dispatch-token.txt`. Only `GET /health` is unauthenticated.
//! - `GET /groups` lists group id/name/member count/workflow/rounds,
//!   never message bodies.
//! - `POST /dispatch` {group_id|group_name, content, mentions[],
//!   commander_mode, rounds, commander} sends through the existing
//!   `send_group_message_inner` chain, same as the UI.
//!
//! It never reads cookies, login state or account data files.

use crate::session_manager::SessionManager;
use crate::storage::GroupWorkflowMode;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use tauri::AppHandle;

const DEFAULT_PORT: u16 = 8791;
const MAX_BODY_BYTES: usize = 1_000_000;

pub fn start(app: AppHandle, mgr: Arc<SessionManager>, app_data_dir: PathBuf) {
  if std::env::var("DIEHAO_DISPATCH").is_ok_and(|v| v.trim() == "0") {
    return;
  }
  let port = std::env::var("DIEHAO_DISPATCH_PORT")
    .ok()
    .and_then(|v| v.trim().parse::<u16>().ok())
    .unwrap_or(DEFAULT_PORT);
  let token = match load_or_create_token(&app_data_dir) {
    Some(t) => t,
    None => return,
  };
  std::thread::spawn(move || {
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
      Ok(l) => l,
      Err(err) => {
        eprintln!("[dispatch-bridge] bind 127.0.0.1:{port} failed: {err}");
        return;
      }
    };
    eprintln!("[dispatch-bridge] listening on 127.0.0.1:{port}");
    for stream in listener.incoming() {
      let Ok(stream) = stream else { continue };
      let app = app.clone();
      let mgr = Arc::clone(&mgr);
      let token = token.clone();
      std::thread::spawn(move || handle(stream, app, mgr, token));
    }
  });
}

fn load_or_create_token(app_data_dir: &PathBuf) -> Option<String> {
  if let Ok(t) = std::env::var("DIEHAO_DISPATCH_TOKEN") {
    let t = t.trim().to_string();
    if !t.is_empty() {
      return Some(t);
    }
  }
  let path = app_data_dir.join("dispatch-token.txt");
  if let Ok(existing) = std::fs::read_to_string(&path) {
    let existing = existing.trim().to_string();
    if existing.len() >= 16 {
      return Some(existing);
    }
  }
  let token = format!(
    "{}{}",
    uuid::Uuid::new_v4().simple(),
    uuid::Uuid::new_v4().simple()
  );
  let _ = std::fs::create_dir_all(app_data_dir);
  std::fs::write(&path, &token).ok()?;
  Some(token)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
  if a.len() != b.len() {
    return false;
  }
  let mut diff = 0u8;
  for i in 0..a.len() {
    diff |= a[i] ^ b[i];
  }
  diff == 0
}

struct Request {
  method: String,
  path: String,
  authorization: Option<String>,
  body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
  let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(15)));
  let mut buf: Vec<u8> = Vec::new();
  let mut chunk = [0u8; 8192];
  let header_end = loop {
    if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
      break pos + 4;
    }
    if buf.len() > 64 * 1024 {
      return None;
    }
    let n = stream.read(&mut chunk).ok()?;
    if n == 0 {
      return None;
    }
    buf.extend_from_slice(&chunk[..n]);
  };
  let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
  let mut lines = head.lines();
  let request_line = lines.next()?;
  let mut parts = request_line.split_whitespace();
  let method = parts.next()?.to_string();
  let raw_path = parts.next()?.to_string();
  let path = raw_path.split('?').next().unwrap_or("/").to_string();
  let mut authorization = None;
  let mut content_length = 0usize;
  for line in lines {
    if let Some((k, v)) = line.split_once(':') {
      match k.trim().to_ascii_lowercase().as_str() {
        "authorization" => authorization = Some(v.trim().to_string()),
        "content-length" => content_length = v.trim().parse().unwrap_or(0),
        _ => {}
      }
    }
  }
  if content_length > MAX_BODY_BYTES {
    return None;
  }
  let mut body = buf[header_end..].to_vec();
  while body.len() < content_length {
    let n = stream.read(&mut chunk).ok()?;
    if n == 0 {
      break;
    }
    body.extend_from_slice(&chunk[..n]);
  }
  body.truncate(content_length);
  Some(Request {
    method,
    path,
    authorization,
    body,
  })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
  haystack
    .windows(needle.len())
    .position(|w| w == needle)
}

fn respond(stream: &mut TcpStream, status: u16, payload: &Value) {
  let body = payload.to_string();
  let reason = match status {
    200 => "OK",
    400 => "Bad Request",
    401 => "Unauthorized",
    404 => "Not Found",
    _ => "Internal Server Error",
  };
  let resp = format!(
    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
    body.len()
  );
  let _ = stream.write_all(resp.as_bytes());
  let _ = stream.flush();
}

fn handle(mut stream: TcpStream, app: AppHandle, mgr: Arc<SessionManager>, token: String) {
  let Some(req) = read_request(&mut stream) else {
    respond(&mut stream, 400, &json!({"ok": false, "error": "bad request"}));
    return;
  };
  if req.method == "GET" && req.path == "/health" {
    respond(&mut stream, 200, &json!({"ok": true, "service": "diehao-dispatch"}));
    return;
  }
  let authorized = req
    .authorization
    .as_deref()
    .and_then(|h| h.strip_prefix("Bearer "))
    .is_some_and(|t| constant_time_eq(t.trim().as_bytes(), token.as_bytes()));
  if !authorized {
    respond(&mut stream, 401, &json!({"ok": false, "error": "unauthorized"}));
    return;
  }
  let result = tauri::async_runtime::block_on(route(&req, &app, &mgr));
  match result {
    Ok(payload) => respond(&mut stream, 200, &payload),
    Err(err) => respond(&mut stream, 400, &json!({"ok": false, "error": err})),
  }
}

async fn route(req: &Request, app: &AppHandle, mgr: &Arc<SessionManager>) -> Result<Value, String> {
  match (req.method.as_str(), req.path.as_str()) {
    ("GET", "/groups") => {
      let groups = mgr.dispatch_groups_summary().await;
      Ok(json!({"ok": true, "count": groups.len(), "groups": groups}))
    }
    ("POST", "/dispatch") => dispatch(req, app, mgr).await,
    _ => Err(format!("unknown route {} {}", req.method, req.path)),
  }
}

async fn dispatch(req: &Request, app: &AppHandle, mgr: &Arc<SessionManager>) -> Result<Value, String> {
  let args: Value =
    serde_json::from_slice(&req.body).map_err(|e| format!("invalid JSON body: {e}"))?;
  let content = args
    .get("content")
    .and_then(|v| v.as_str())
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .ok_or_else(|| "缺少必填参数 content".to_string())?
    .to_string();
  let (group_id, group_name, current_mode, current_rounds) = mgr
    .resolve_dispatch_group(
      args.get("group_id").and_then(|v| v.as_str()),
      args.get("group_name").and_then(|v| v.as_str()),
    )
    .await?;

  let commander_mode = args
    .get("commander_mode")
    .and_then(|v| v.as_bool())
    .unwrap_or(false);
  let rounds = args
    .get("rounds")
    .and_then(|v| v.as_u64())
    .map(|r| r.clamp(1, 20) as u8);
  if commander_mode || rounds.is_some() {
    let mode = if commander_mode {
      GroupWorkflowMode::Commander
    } else {
      current_mode
    };
    mgr
      .update_group_workflow(
        group_id.clone(),
        mode,
        rounds.unwrap_or(current_rounds),
        None,
        None,
        None,
        None,
      )
      .await?;
  }

  let mentions: Vec<String> = args
    .get("mentions")
    .and_then(|v| v.as_array())
    .map(|arr| {
      arr.iter()
        .filter_map(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("@{}", s.trim_start_matches('@')))
        .collect()
    })
    .unwrap_or_default();
  let full_content = if mentions.is_empty() {
    content
  } else {
    format!("{} {}", mentions.join(" "), content)
  };

  let commander = args
    .get("commander")
    .and_then(|v| v.as_str())
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(|name| {
      if commander_mode {
        format!("{name}（指挥官）")
      } else {
        name.to_string()
      }
    });

  let (_snap, message_id) = mgr
    .send_group_message_inner(
      app,
      group_id.clone(),
      full_content,
      None,
      None,
      commander,
      None,
      None,
      None,
      None,
    )
    .await?;
  Ok(json!({
    "ok": true,
    "group_id": group_id,
    "group_name": group_name,
    "message_id": message_id,
  }))
}
