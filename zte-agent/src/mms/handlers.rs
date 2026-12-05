//! /api/mms/* — the app's view of the MMS store.

use base64::Engine;
use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, StatusCode};

use crate::handlers::AppState;

fn record_json(r: &super::store::Record) -> Value {
    json!({
        "id": r.id, "direction": r.direction, "number": r.number, "subject": r.subject, "text": r.text,
        "date": r.date, "message_id": r.message_id, "status": r.status, "error": r.error, "read": r.read, "size": r.size,
        "parts": r.parts.iter().map(|p| json!({"index": p.index, "content_type": p.content_type, "name": p.name, "size": p.size})).collect::<Vec<_>>(),
    })
}

/// Dispatches the MMS routes; `None` for anything else.
pub fn route(method: &Method, path: &str, state: &AppState, body: &[u8]) -> Option<(u16, Value)> {
    let rest = path.strip_prefix("/api/mms")?;
    let mms = &state.mms;
    Some(match (method, rest) {
        (&Method::Get, "/list") | (&Method::Get, "") => {
            let list: Vec<Value> = mms.store.list().iter().map(record_json).collect();
            (200, json!({"ok": true, "data": {"messages": list}}))
        }
        (&Method::Get, "/status") => (200, json!({"ok": true, "data": mms.status()})),
        (&Method::Post, "/send") => {
            let parsed: Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(_) => return Some((400, json!({"ok": false, "error": "invalid JSON"}))),
            };
            let number = parsed["number"].as_str().unwrap_or("");
            let subject = parsed["subject"].as_str().unwrap_or("");
            let text = parsed["text"].as_str().unwrap_or("");
            let mut parts = Vec::new();
            if let Some(arr) = parsed["parts"].as_array() {
                for (i, p) in arr.iter().enumerate() {
                    let mime = p["content_type"].as_str().unwrap_or("application/octet-stream").to_ascii_lowercase();
                    let name = p["name"].as_str().map(|s| s.to_string()).unwrap_or_else(|| format!("part{i}"));
                    let data = match p["data"].as_str().map(|s| base64::engine::general_purpose::STANDARD.decode(s)) {
                        Some(Ok(d)) => d,
                        _ => return Some((400, json!({"ok": false, "error": format!("part {i}: data must be base64")}))),
                    };
                    parts.push((mime, name, data));
                }
            }
            match mms.send(number, subject, text, parts) {
                Ok(r) => (200, json!({"ok": true, "data": record_json(&r)})),
                Err(e) => (502, json!({"ok": false, "error": e})),
            }
        }
        (&Method::Post, "/mark-read") => {
            let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            let mut n = 0;
            if let Some(ids) = parsed["ids"].as_array() {
                for id in ids.iter().filter_map(|v| v.as_u64()) {
                    if mms.store.update(id, |r| r.read = true) { n += 1; }
                }
            }
            (200, json!({"ok": true, "data": {"updated": n}}))
        }
        (m, rest) => {
            // /{id}, /{id}/retry
            let mut segs = rest.trim_start_matches('/').split('/');
            let Some(id) = segs.next().and_then(|s| s.parse::<u64>().ok()) else {
                return Some((404, json!({"ok": false, "error": "not found"})));
            };
            match (m, segs.next()) {
                (&Method::Get, None) => match mms.store.get(id) {
                    Some(r) => (200, json!({"ok": true, "data": record_json(&r)})),
                    None => (404, json!({"ok": false, "error": "no such message"})),
                },
                (&Method::Delete, None) => {
                    if mms.store.delete(id) { (200, json!({"ok": true})) } else { (404, json!({"ok": false, "error": "no such message"})) }
                }
                (&Method::Post, Some("retry")) => {
                    let outgoing = mms.store.get(id).map(|r| r.direction == "out").unwrap_or(false);
                    let result = if outgoing { mms.resend(id) } else { mms.download(id) };
                    match result {
                        Ok(r) => (200, json!({"ok": true, "data": record_json(&r)})),
                        Err(e) => (502, json!({"ok": false, "error": e})),
                    }
                }
                _ => (404, json!({"ok": false, "error": "not found"})),
            }
        }
    })
}

/// Sanitizes an untrusted MMS attachment MIME type for safe HTTP delivery:
/// rejects malformed header values (avoiding `Header::from_bytes` panics) and
/// downgrades active browser content types (HTML, SVG, JS, XML) to `application/octet-stream`.
fn safe_content_type(mime: &str) -> &str {
    let trimmed = mime.trim();
    let mut parts = trimmed.split('/');
    let (Some(ty), Some(sub), None) = (parts.next(), parts.next(), parts.next()) else {
        return "application/octet-stream";
    };
    let valid_token = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'+' | b'_'))
    };
    if !valid_token(ty) || !valid_token(sub) {
        return "application/octet-stream";
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "text/html"
            | "application/xhtml+xml"
            | "image/svg+xml"
            | "text/javascript"
            | "application/javascript"
            | "text/xml"
            | "application/xml"
    ) {
        return "application/octet-stream";
    }
    trimmed
}

/// GET /api/mms/{id}/part/{n}: the raw part bytes with their content type.
pub fn serve_part(request: Request, state: &AppState, path: &str) {
    let mut segs = path.trim_start_matches("/api/mms/").split('/');
    let id = segs.next().and_then(|s| s.parse::<u64>().ok());
    let n = match (segs.next(), segs.next()) {
        (Some("part"), Some(n)) => n.parse::<usize>().ok(),
        _ => None,
    };
    let found = id.zip(n).and_then(|(id, n)| state.mms.store.part_path(id, n));
    let Some((file, mime)) = found else {
        let _ = request.respond(Response::from_string("{\"ok\":false,\"error\":\"no such part\"}").with_status_code(404));
        return;
    };
    match std::fs::read(&file) {
        Ok(data) => {
            let len = data.len();
            let ct = Header::from_bytes("Content-Type", safe_content_type(&mime).as_bytes())
                .unwrap_or_else(|_| Header::from_bytes("Content-Type", b"application/octet-stream").unwrap());
            let response = Response::new(
                StatusCode(200),
                vec![
                    ct,
                    Header::from_bytes("X-Content-Type-Options", "nosniff").unwrap(),
                    Header::from_bytes("Content-Security-Policy", "default-src 'none'").unwrap(),
                    Header::from_bytes("Cache-Control", "private, max-age=86400").unwrap(),
                ],
                std::io::Cursor::new(data),
                Some(len),
                None,
            );
            let _ = request.respond(response);
        }
        Err(_) => {
            let _ = request.respond(Response::from_string("{\"ok\":false,\"error\":\"part missing\"}").with_status_code(404));
        }
    }
}

pub fn is_part_path(path: &str) -> bool {
    path.starts_with("/api/mms/") && path.contains("/part/")
}

#[cfg(test)]
mod tests {
    use super::safe_content_type;

    #[test]
    fn allows_media_and_downgrades_active_or_malformed_mimes() {
        assert_eq!(safe_content_type("image/jpeg"), "image/jpeg");
        assert_eq!(safe_content_type("image/png"), "image/png");
        assert_eq!(safe_content_type("audio/amr"), "audio/amr");
        assert_eq!(safe_content_type("text/plain"), "text/plain");
        assert_eq!(safe_content_type("text/html"), "application/octet-stream");
        assert_eq!(safe_content_type("TEXT/HTML"), "application/octet-stream");
        assert_eq!(safe_content_type("image/svg+xml"), "application/octet-stream");
        assert_eq!(safe_content_type("text/plain\r\nX-Evil: 1"), "application/octet-stream");
        assert_eq!(safe_content_type("not-a-mime"), "application/octet-stream");
        assert_eq!(safe_content_type(""), "application/octet-stream");
    }
}
