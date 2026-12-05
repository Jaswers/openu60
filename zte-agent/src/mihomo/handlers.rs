use std::fs::{self, File};
use std::io::{Read, Write};

use serde_json::{json, Value};
use tiny_http::Request;

use super::binary;
use super::config;
use crate::handlers::AppState;

fn ok(data: Value) -> (u16, Value) {
    (200, json!({"ok": true, "data": data}))
}

fn error(status: u16, message: impl Into<String>) -> (u16, Value) {
    (status, json!({"ok": false, "error": message.into()}))
}

fn map_op_error(message: String) -> (u16, Value) {
    if message.contains("not installed") || message.contains("not running") {
        error(503, message)
    } else if message.contains("too large") {
        error(413, message)
    } else {
        error(500, message)
    }
}

fn map_config_error(message: String) -> (u16, Value) {
    if message.contains("not installed") || message.contains("not running") {
        error(503, message)
    } else if message.contains("too large") {
        error(413, message)
    } else {
        error(400, message)
    }
}

pub fn status(state: &AppState) -> (u16, Value) {
    ok(state.mihomo.status())
}

pub fn capabilities(state: &AppState) -> (u16, Value) {
    ok(state.mihomo.capabilities(false))
}

pub fn capabilities_force(state: &AppState) -> (u16, Value) {
    ok(state.mihomo.capabilities(true))
}

pub fn settings_get(state: &AppState) -> (u16, Value) {
    ok(state.mihomo.settings_json_for_api())
}

pub fn settings_set(state: &AppState, body: &[u8]) -> (u16, Value) {
    let patch: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return error(400, "invalid JSON"),
    };
    match state.mihomo.update_settings(&patch) {
        Ok(v) => ok(v),
        Err(e) => error(400, e),
    }
}

pub fn proxies(state: &AppState) -> (u16, Value) {
    match state.mihomo.proxies() {
        Ok(v) => ok(v),
        Err(e) => map_op_error(e),
    }
}

pub fn proxy_select(state: &AppState, body: &[u8]) -> (u16, Value) {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return error(400, "invalid JSON"),
    };
    let group = parsed["group"].as_str().unwrap_or("").trim();
    let name = parsed["name"].as_str().unwrap_or("").trim();
    if group.is_empty() || group.len() > 256 {
        return error(400, "missing or invalid group");
    }
    if name.is_empty() || name.len() > 256 {
        return error(400, "missing or invalid name");
    }
    match state.mihomo.select_proxy(group, name) {
        Ok(v) => ok(v),
        Err(e) => map_op_error(e),
    }
}

pub fn proxy_delay(state: &AppState, body: &[u8]) -> (u16, Value) {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return error(400, "invalid JSON"),
    };
    let url = parsed["url"].as_str();
    let timeout_ms = parsed["timeout_ms"]
        .as_u64()
        .map(|v| v.min(15_000) as u32)
        .unwrap_or(5_000);
    if let Some(group) = parsed["group"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if group.len() > 256 {
            return error(400, "invalid group");
        }
        return match state.mihomo.group_delay(group, url, timeout_ms) {
            Ok(v) => ok(v),
            Err(e) => map_op_error(e),
        };
    }
    if let Some(name) = parsed["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if name.len() > 256 {
            return error(400, "invalid name");
        }
        return match state.mihomo.proxy_delay(name, url, timeout_ms) {
            Ok(v) => ok(v),
            Err(e) => map_op_error(e),
        };
    }
    error(400, "missing group or name")
}

pub fn mode_get(state: &AppState) -> (u16, Value) {
    match state.mihomo.mode_get() {
        Ok(v) => ok(v),
        Err(e) => map_op_error(e),
    }
}

pub fn mode_set(state: &AppState, body: &[u8]) -> (u16, Value) {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return error(400, "invalid JSON"),
    };
    let mode = parsed["mode"].as_str().unwrap_or("");
    match state.mihomo.mode_set(mode) {
        Ok(v) => ok(v),
        Err(e) => {
            if e.contains("mode must be") {
                error(400, e)
            } else {
                map_op_error(e)
            }
        }
    }
}

pub fn connections(state: &AppState) -> (u16, Value) {
    match state.mihomo.connections() {
        Ok(v) => ok(v),
        Err(e) => map_op_error(e),
    }
}

pub fn connections_close(state: &AppState, body: &[u8]) -> (u16, Value) {
    let id = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<Value>(body) {
            Ok(v) => v["id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
            Err(_) => return error(400, "invalid JSON"),
        }
    };
    match state.mihomo.close_connections(id.as_deref()) {
        Ok(v) => ok(v),
        Err(e) => {
            if e.contains("invalid connection id") {
                error(400, e)
            } else {
                map_op_error(e)
            }
        }
    }
}

pub fn config_get(state: &AppState) -> (u16, Value) {
    match state.mihomo.config_get() {
        Ok(v) => ok(v),
        Err(e) => error(500, e),
    }
}

pub fn config_set(state: &AppState, body: &[u8]) -> (u16, Value) {
    let text = match std::str::from_utf8(body) {
        Ok(v) => v,
        Err(_) => return error(400, "config must be UTF-8 YAML"),
    };
    match state.mihomo.config_save(text) {
        Ok(v) => ok(v),
        Err(e) => map_config_error(e),
    }
}

pub fn config_validate(state: &AppState, body: &[u8]) -> (u16, Value) {
    let text = match std::str::from_utf8(body) {
        Ok(v) => v,
        Err(_) => return error(400, "config must be UTF-8 YAML"),
    };
    match state.mihomo.config_validate(text) {
        Ok(v) => ok(v),
        Err(e) => map_config_error(e),
    }
}

pub fn start(state: &AppState) -> (u16, Value) {
    match state.mihomo.start() {
        Ok(v) => ok(v),
        Err(e) => map_op_error(e),
    }
}

pub fn stop(state: &AppState) -> (u16, Value) {
    match state.mihomo.stop() {
        Ok(v) => ok(v),
        Err(e) => map_op_error(e),
    }
}

pub fn restart(state: &AppState) -> (u16, Value) {
    match state.mihomo.restart() {
        Ok(v) => ok(v),
        Err(e) => map_op_error(e),
    }
}

pub fn panic(state: &AppState) -> (u16, Value) {
    match state.mihomo.panic() {
        Ok(v) => ok(v),
        Err(e) => map_op_error(e),
    }
}

pub fn safe_mode_clear(state: &AppState) -> (u16, Value) {
    match state.mihomo.clear_safe_mode() {
        Ok(v) => ok(v),
        Err(e) => error(500, e),
    }
}

pub fn logs(state: &AppState, lines: usize) -> (u16, Value) {
    ok(state.mihomo.logs(lines))
}

pub fn logs_clear(state: &AppState) -> (u16, Value) {
    match state.mihomo.clear_logs() {
        Ok(v) => ok(v),
        Err(e) => error(500, e),
    }
}

pub fn install_download(state: &AppState, body: &[u8]) -> (u16, Value) {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return error(400, "invalid JSON"),
    };
    let version = parsed["version"].as_str().unwrap_or("").trim();
    if version.is_empty() {
        return error(400, "missing version");
    }
    let sha = parsed["sha256"].as_str().unwrap_or("");
    match state.mihomo.install_download(version, sha) {
        Ok(v) => ok(v),
        Err(e) => map_op_error(e),
    }
}

/// Stream the upload to disk before validating it. This must run before the
/// generic request body reader so a 55 MB binary never lands in memory.
pub fn install_upload(request: &mut Request, state: &AppState) -> (u16, Value) {
    let content_length = request
        .headers()
        .iter()
        .find(|h| {
            h.field
                .as_str()
                .as_str()
                .eq_ignore_ascii_case("content-length")
        })
        .and_then(|h| h.value.as_str().trim().parse::<u64>().ok());
    if let Some(len) = content_length {
        if len > config::MAX_BINARY_BYTES {
            return error(
                413,
                format!(
                    "binary is too large ({} bytes; max {})",
                    len,
                    config::MAX_BINARY_BYTES
                ),
            );
        }
    }
    if let Err(e) = config::ensure_dirs() {
        return error(500, e);
    }
    let temp = format!(
        "{}/.upload-{}-{}.bin",
        config::BASE_DIR,
        std::process::id(),
        config::unix_now()
    );
    let result = (|| -> Result<Value, String> {
        let mut file = File::create(&temp).map_err(|e| format!("create {temp}: {e}"))?;
        let copied = {
            let reader = request.as_reader();
            std::io::copy(&mut reader.take(config::MAX_BINARY_BYTES + 1), &mut file)
                .map_err(|e| format!("read upload: {e}"))?
        };
        let _ = file.flush();
        drop(file);
        if copied == 0 {
            return Err("empty upload".to_string());
        }
        if copied > config::MAX_BINARY_BYTES {
            return Err(format!(
                "binary is too large (max {} bytes)",
                config::MAX_BINARY_BYTES
            ));
        }
        let prepared = binary::prepare_uploaded_binary(&temp)?;
        let installed = match binary::install_from_path(&prepared, "upload") {
            Ok(v) => v,
            Err(e) => {
                let _ = fs::remove_file(&prepared);
                return Err(e);
            }
        };
        if prepared != temp {
            let _ = fs::remove_file(&prepared);
        }
        state.mihomo.record_install(installed)
    })();
    let _ = fs::remove_file(&temp);
    match result {
        Ok(v) => ok(v),
        Err(e) => map_op_error(e),
    }
}
