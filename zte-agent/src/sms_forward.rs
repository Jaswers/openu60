use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use crate::system::spawn_named;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::handlers::AppState;
use crate::ubus;

const CONFIG_PATH: &str = "/data/local/tmp/sms_forward.json";
const STATE_PATH: &str = "/data/local/tmp/sms_forward_state.json";
const MAX_LOG_ENTRIES: usize = 200;
const HTTP_TIMEOUT_SECS: u64 = 15;
const MAX_RETRIES: u32 = 3;
const RETRY_DELAYS: [u64; 3] = [5, 15, 60];
const INTER_RULE_DELAY_MS: u64 = 500;
const INTER_SMS_DELAY_MS: u64 = 1000;
/// Safety-net poll cadence when an SMS event could have been missed.
const FALLBACK_POLL_SECS: u64 = 900;
/// ... and while forwarding is disabled (the poll is a no-op then).
const FALLBACK_POLL_DISABLED_SECS: u64 = 3600;
/// While forwards wait for a connection, the event loop wakes this often to look for one.
/// With nothing waiting there is no such wakeup.
const PENDING_CHECK_SECS: u64 = 30;
/// A waiting forward is given up after a day.
const PENDING_MAX_AGE_SECS: i64 = 86_400;
/// Seconds until the next try after a waiting forward was tried and failed; the last value
/// repeats.
const PENDING_BACKOFF_SECS: [i64; 5] = [60, 120, 300, 600, 900];
/// Timestamps before this (2024-01-01) were taken before the router knew the time.
const SANE_EPOCH: i64 = 1_704_067_200;

// ── Data types ──────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone)]
pub struct SmsForwardConfig {
    pub enabled: bool,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    #[serde(default)]
    pub mark_read_after_forward: bool,
    #[serde(default)]
    pub delete_after_forward: bool,
    #[serde(default)]
    pub rules: Vec<ForwardRule>,
}

fn default_poll_interval() -> u64 {
    30
}

impl Default for SmsForwardConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            poll_interval_secs: 30,
            mark_read_after_forward: false,
            delete_after_forward: false,
            rules: Vec::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ForwardRule {
    pub id: u32,
    pub name: String,
    pub enabled: bool,
    pub filter: SmsFilter,
    pub destination: ForwardDestination,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
pub enum SmsFilter {
    #[serde(rename = "all")]
    All,
    #[serde(rename = "sender")]
    Sender { patterns: Vec<String> },
    #[serde(rename = "content")]
    Content { keywords: Vec<String> },
    #[serde(rename = "sender_and_content")]
    SenderAndContent {
        patterns: Vec<String>,
        keywords: Vec<String>,
    },
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
pub enum ForwardDestination {
    #[serde(rename = "telegram")]
    Telegram {
        bot_token: String,
        chat_id: String,
        #[serde(default)]
        silent: bool,
    },
    #[serde(rename = "webhook")]
    Webhook {
        url: String,
        #[serde(default = "default_method")]
        method: String,
        #[serde(default)]
        headers: Vec<HttpHeader>,
    },
    #[serde(rename = "sms")]
    Sms { forward_number: String },
    #[serde(rename = "ntfy")]
    Ntfy {
        url: String,
        topic: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    #[serde(rename = "discord")]
    Discord { webhook_url: String },
    #[serde(rename = "slack")]
    Slack { webhook_url: String },
}

fn default_method() -> String {
    "POST".into()
}

#[derive(Serialize, Deserialize, Clone)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct ForwardState {
    pub last_forwarded_id: u64,
    #[serde(default)]
    pub log: Vec<ForwardLogEntry>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ForwardLogEntry {
    pub timestamp: i64,
    pub sms_id: u64,
    pub sender: String,
    pub content_preview: String,
    pub rule_name: String,
    pub destination_type: String,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub rule_id: u32,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub date: String,
    /// Not sent yet and waiting to be sent by itself: the router was offline, or the
    /// destination could not be reached. See `flush_pending`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pending: bool,
    /// Tries that failed while waiting.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub retries: u32,
    /// Not to be tried before this time.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub next_try: i64,
}

fn is_false(v: &bool) -> bool {
    !*v
}
fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}
fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

// ── SMS message from ubus ───────────────────────────────────────────

pub(crate) struct DecodedSms {
    pub(crate) id: u64,
    pub(crate) sender: String,
    pub(crate) content: String,
    pub(crate) date: String,
}

// ── UCS-2 hex decoding ──────────────────────────────────────────────

/// Decode UTF-16BE hex (the firmware's "UCS-2"). Surrogate pairs are joined, so emoji
/// survive; a lone half becomes U+FFFD.
fn decode_ucs2_hex(hex: &str) -> String {
    let units: Vec<u16> = hex
        .trim()
        .as_bytes()
        .chunks_exact(4)
        .filter_map(|c| std::str::from_utf8(c).ok().and_then(|s| u16::from_str_radix(s, 16).ok()))
        .collect();
    String::from_utf16_lossy(&units)
}

/// A default route (`/proc/net/route` text) on an interface other than the modem's. The
/// modem keeps a route even with mobile data off, so its own interfaces do not count here.
fn has_non_cellular_default_route(route_table: &str) -> bool {
    route_table.lines().skip(1).any(|line| {
        let mut f = line.split_whitespace();
        let (Some(iface), Some(dest), _gateway, Some(flags)) = (f.next(), f.next(), f.next(), f.next()) else { return false };
        let up = u32::from_str_radix(flags, 16).is_ok_and(|v| v & 1 != 0);
        up && dest == "00000000" && !iface.starts_with("rmnet") && !iface.starts_with("wwan") && iface != "lo"
    })
}

/// The sender of a message as text. The firmware hands numbers out either plain or as UCS-2
/// hex, and a plain number can look like hex too: "1069…" with 12 or 16 digits used to be
/// decoded into four random symbols. Real UCS-2 hex of a sender decodes to plain ASCII (digits,
/// "+", a short name), so anything else means the value already was the number.
fn decode_sender(raw: &str) -> String {
    if is_ucs2_hex(raw) {
        let text = decode_ucs2_hex(raw);
        if !text.is_empty() && text.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
            return text;
        }
    }
    raw.to_string()
}

/// Check if a string looks like UCS-2 hex (all hex chars, length multiple of 4).
fn is_ucs2_hex(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty() && s.len() % 4 == 0 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parse ZTE timestamp `YY,MM,DD,HH,MM,SS,+TZ` (or `;` separators) into human-readable string.
fn humanize_zte_date(raw: &str) -> String {
    let parts: Vec<&str> = raw.split(|c| c == ',' || c == ';').collect();
    if parts.len() < 6 {
        return raw.to_string();
    }
    let ok = || -> Option<String> {
        let yy: u32 = parts[0].trim().parse().ok()?;
        let mm: u32 = parts[1].trim().parse().ok()?;
        let dd: u32 = parts[2].trim().parse().ok()?;
        let hh: u32 = parts[3].trim().parse().ok()?;
        let min: u32 = parts[4].trim().parse().ok()?;
        let month = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ]
        .get((mm as usize).wrapping_sub(1))?;
        let (h12, ampm) = match hh {
            0 => (12, "AM"),
            1..=11 => (hh, "AM"),
            12 => (12, "PM"),
            _ => (hh - 12, "PM"),
        };
        let tz = parts.get(6).map(|s| s.trim()).unwrap_or("");
        let tz_str = if tz.is_empty() {
            String::new()
        } else {
            format!(" UTC{tz}")
        };
        Some(format!(
            "{month} {dd}, 20{yy:02} {h12}:{min:02} {ampm}{tz_str}"
        ))
    }();
    ok.unwrap_or_else(|| raw.to_string())
}

/// Encode text as UTF-16BE hex (UCS-2), matching the apps' `encodeUCS2Hex`.
fn encode_ucs2_hex(text: &str) -> String {
    text.encode_utf16()
        .map(|c| format!("{c:04X}"))
        .collect()
}

/// Generate ZTE-format SMS timestamp "YY;MM;DD;HH;MM;SS;+TZ".
fn format_sms_time() -> String {
    let mut t: i64 = 0;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::time(&mut t);
        libc::localtime_r(&t, &mut tm);
    }
    let tz_offset = tm.tm_gmtoff / 3600;
    let tz_sign = if tz_offset >= 0 { "+" } else { "" };
    format!(
        "{:02};{:02};{:02};{:02};{:02};{:02};{}{}",
        tm.tm_year % 100,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        tz_sign,
        tz_offset,
    )
}

// ── Filter matching ─────────────────────────────────────────────────

fn normalize_phone(num: &str) -> String {
    let num = num.trim();
    if let Some(rest) = num.strip_prefix("+63") {
        return format!("0{rest}");
    }
    num.to_string()
}

fn is_forward_loop(dest: &ForwardDestination, sender: &str) -> bool {
    match dest {
        ForwardDestination::Sms { forward_number } => {
            normalize_phone(sender) == normalize_phone(forward_number)
        }
        _ => false,
    }
}

/// Detect garbled echo content (firmware artifact: mostly `@` / NUL chars).
fn is_garbled_echo(content: &str) -> bool {
    if content.is_empty() {
        return true;
    }
    let junk = content.chars().filter(|&c| c == '@' || c == '\0').count();
    junk * 2 > content.len() // >50% junk chars
}

fn matches_filter(filter: &SmsFilter, sender: &str, content: &str) -> bool {
    match filter {
        SmsFilter::All => true,
        SmsFilter::Sender { patterns } => sender_matches(sender, patterns),
        SmsFilter::Content { keywords } => content_matches(content, keywords),
        SmsFilter::SenderAndContent { patterns, keywords } => {
            sender_matches(sender, patterns) && content_matches(content, keywords)
        }
    }
}

fn sender_matches(sender: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let sender_lower = sender.to_lowercase();
    patterns.iter().any(|p| {
        let p_lower = p.to_lowercase();
        if p_lower.ends_with('*') {
            sender_lower.starts_with(&p_lower[..p_lower.len() - 1])
        } else if p_lower.starts_with('*') {
            sender_lower.ends_with(&p_lower[1..])
        } else {
            sender_lower == p_lower
        }
    })
}

fn content_matches(content: &str, keywords: &[String]) -> bool {
    if keywords.is_empty() {
        return true;
    }
    let content_lower = content.to_lowercase();
    keywords
        .iter()
        .any(|kw| content_lower.contains(&kw.to_lowercase()))
}

// ── Destination formatting + dispatch ───────────────────────────────

fn destination_type_name(dest: &ForwardDestination) -> &'static str {
    match dest {
        ForwardDestination::Telegram { .. } => "telegram",
        ForwardDestination::Webhook { .. } => "webhook",
        ForwardDestination::Sms { .. } => "sms",
        ForwardDestination::Ntfy { .. } => "ntfy",
        ForwardDestination::Discord { .. } => "discord",
        ForwardDestination::Slack { .. } => "slack",
    }
}

fn format_message(sms: &DecodedSms) -> String {
    format!(
        "SMS from {}\n{}\n\n{}",
        sms.sender,
        humanize_zte_date(&sms.date),
        sms.content
    )
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(HTTP_TIMEOUT_SECS)))
        // 4xx/5xx come back as answers, for check_http_status to sort into "will not change"
        // (4xx) and "can pass". Left on, ureq turns them all into one error and a wrong token
        // would be retried like a server that is briefly down.
        .http_status_as_error(false)
        .build()
        .into()
}

fn forward_to(
    dest: &ForwardDestination,
    sms: &DecodedSms,
    agent: &ureq::Agent,
) -> Result<(), String> {
    match dest {
        ForwardDestination::Telegram {
            bot_token,
            chat_id,
            silent,
        } => {
            let url = format!("https://api.telegram.org/bot{bot_token}/sendMessage");
            let body = json!({
                "chat_id": chat_id,
                "text": format_message(sms),
                "disable_notification": silent,
            });
            let resp = agent
                .post(&url)
                .header("Content-Type", "application/json")
                .send(body.to_string().as_bytes())
                .map_err(|e| format!("telegram: {e}"))?;
            check_http_status(resp.status().into(), "telegram")
        }
        ForwardDestination::Webhook {
            url,
            method,
            headers,
        } => {
            let body = json!({
                "event": "sms_received",
                "sms": {
                    "id": sms.id,
                    "sender": sms.sender,
                    "content": sms.content,
                    "date": sms.date,
                },
                "timestamp": now_ts(),
            });
            let body_bytes = body.to_string();
            let mut req = match method.to_uppercase().as_str() {
                "PUT" => agent.put(url),
                _ => agent.post(url),
            };
            req = req.header("Content-Type", "application/json");
            for h in headers {
                req = req.header(&h.name, &h.value);
            }
            let resp = req
                .send(body_bytes.as_bytes())
                .map_err(|e| format!("webhook: {e}"))?;
            check_http_status(resp.status().into(), "webhook")
        }
        ForwardDestination::Sms { forward_number } => {
            let text = format_message(sms);
            let encode_type = "UNICODE";
            let message_body = encode_ucs2_hex(&text);
            let params = json!({
                "number": forward_number,
                "message_body": message_body,
                "encode_type": encode_type,
                "sms_time": format_sms_time(),
                "id": "-1",
            });
            // Same path as a message sent from the app. Calling the firmware directly with
            // plain fields, as this did before, is refused by firmware that encrypts SMS
            // fields with a session key, so forwarding to a phone number never worked there.
            let resp = crate::sms::send_request(params).map_err(|e| format!("sms forward: {e}"))?;
            check_sms_send_result(&resp)?;

            // Auto-delete the forwarded outgoing SMS to prevent conversation clutter
            cleanup_forwarded_sms(forward_number);

            Ok(())
        }
        ForwardDestination::Ntfy { url, topic, token } => {
            let full_url = format!("{}/{}", url.trim_end_matches('/'), topic);
            let mut req = agent.post(&full_url);
            req = req.header("Title", &format!("SMS from {}", sms.sender));
            if let Some(t) = token {
                req = req.header("Authorization", &format!("Bearer {t}"));
            }
            let resp = req
                .send(sms.content.as_bytes())
                .map_err(|e| format!("ntfy: {e}"))?;
            check_http_status(resp.status().into(), "ntfy")
        }
        ForwardDestination::Discord { webhook_url } => {
            let text = format_message(sms);
            // Discord has 2000 char limit
            let text = if text.len() > 2000 {
                format!("{}...", &text[..text.floor_char_boundary(1997)])
            } else {
                text
            };
            let body = json!({ "content": text });
            let resp = agent
                .post(webhook_url)
                .header("Content-Type", "application/json")
                .send(body.to_string().as_bytes())
                .map_err(|e| format!("discord: {e}"))?;
            check_http_status(resp.status().into(), "discord")
        }
        ForwardDestination::Slack { webhook_url } => {
            let body = json!({ "text": format_message(sms) });
            let resp = agent
                .post(webhook_url)
                .header("Content-Type", "application/json")
                .send(body.to_string().as_bytes())
                .map_err(|e| format!("slack: {e}"))?;
            check_http_status(resp.status().into(), "slack")
        }
    }
}

fn check_http_status(status: u16, dest: &str) -> Result<(), String> {
    if (200..300).contains(&status) {
        Ok(())
    } else if status == 429 {
        Err(format!("{dest}: HTTP 429 rate limited"))
    } else if (400..500).contains(&status) {
        Err(format!("{dest}: HTTP {status} (permanent error)"))
    } else {
        Err(format!("{dest}: HTTP {status}"))
    }
}

/// Check ZTE SMS send response. result=3 means success, anything else is failure.
fn check_sms_send_result(resp: &Value) -> Result<(), String> {
    let result = resp
        .get("result")
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())));
    match result {
        Some(3) | None => Ok(()),
        Some(code) => Err(format!("sms forward: device rejected (result={code})")),
    }
}

/// Best-effort cleanup of forwarded outgoing SMS.
/// The firmware stores sent SMS on the device; we delete it so it doesn't appear
/// in the conversation list. Only appears in the forward log.
fn cleanup_forwarded_sms(forward_number: &str) {
    // Small delay to let firmware store the outgoing SMS
    std::thread::sleep(Duration::from_millis(200));

    // Fetch latest sent messages (tag=2)
    let messages = match fetch_sms_decrypted(2, 0, 5, "order by id desc") {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[sms_forward] cleanup: cannot read sent SMS: {e}");
            return;
        }
    };

    // Find the most recent sent SMS to the forward number
    let normalized_dest = normalize_phone(forward_number);
    for item in &messages {
        let decoded_number = decode_sender(item["number"].as_str().unwrap_or(""));

        if normalize_phone(&decoded_number) == normalized_dest {
            let id = item["id"].as_u64()
                .or_else(|| item["id"].as_str().and_then(|s| s.parse().ok()))
                .unwrap_or(0);
            if id > 0 {
                match ubus::call(
                    "zwrt_wms",
                    "zwrt_wms_delete_sms",
                    Some(&json!({"id": id.to_string()}).to_string()),
                ) {
                    Ok(_) => eprintln!("[sms_forward] cleanup: deleted forwarded outgoing SMS id={id}"),
                    Err(e) => eprintln!("[sms_forward] cleanup: failed to delete SMS id={id}: {e}"),
                }
            }
            break; // Only delete the most recent match
        }
    }
}

fn is_transient_error(err: &str) -> bool {
    // HTTP 4xx are permanent — everything else is transient
    !err.contains("(permanent error)")
}

// ── Forwards waiting for a connection ───────────────────────────────

#[derive(Debug, PartialEq)]
enum PendingStep {
    /// Not now: not due yet, or still offline.
    Wait,
    Try,
    /// Stop waiting and leave this text as the entry's error.
    GiveUp(String),
}

/// What to do with a waiting forward. `rule` is the entry's rule as it is now.
fn pending_step(
    entry: &ForwardLogEntry,
    now: i64,
    forwarding_on: bool,
    rule: Option<&ForwardRule>,
    has_service: bool,
    internet: bool,
) -> PendingStep {
    if !forwarding_on {
        return PendingStep::GiveUp("not sent: forwarding was turned off while this was waiting".into());
    }
    let Some(rule) = rule else {
        return PendingStep::GiveUp("not sent: the rule was deleted while this was waiting".into());
    };
    if !rule.enabled {
        return PendingStep::GiveUp("not sent: the rule was turned off while this was waiting".into());
    }
    // An entry stamped before the router knew the time has no usable age; it goes out with the
    // first connection, which is also what sets the clock.
    if entry.timestamp >= SANE_EPOCH && now - entry.timestamp > PENDING_MAX_AGE_SECS {
        return PendingStep::GiveUp("not sent: no connection for 24 hours".into());
    }
    // A next_try further away than the longest backoff means the clock moved: ignore it.
    let longest = PENDING_BACKOFF_SECS[PENDING_BACKOFF_SECS.len() - 1];
    if now < entry.next_try && entry.next_try - now <= longest {
        return PendingStep::Wait;
    }
    let online = match rule.destination {
        ForwardDestination::Sms { .. } => has_service,
        _ => internet,
    };
    if online { PendingStep::Try } else { PendingStep::Wait }
}

/// Seconds to wait after the `retries`-th failed try of a waiting forward.
fn pending_backoff(retries: u32) -> i64 {
    let i = (retries.max(1) as usize - 1).min(PENDING_BACKOFF_SECS.len() - 1);
    PENDING_BACKOFF_SECS[i]
}

/// Whether a forward that failed after its immediate retries should wait and go out later.
/// Only for HTTP destinations and failures that can pass. A forward by SMS is not repeated
/// later: a send that fails half-way may still have gone out, and each one can cost money.
fn waits_after_failure(dest: &ForwardDestination, err: &str) -> bool {
    !matches!(dest, ForwardDestination::Sms { .. }) && is_transient_error(err)
}

// ── Time helper ─────────────────────────────────────────────────────

fn now_ts() -> i64 {
    unsafe { libc::time(std::ptr::null_mut()) as i64 }
}

// ── Core forwarder ──────────────────────────────────────────────────

pub struct SmsForwarder {
    config: Mutex<SmsForwardConfig>,
    state: Mutex<ForwardState>,
    has_service: AtomicBool,
    wan_connected: AtomicBool,
}

impl SmsForwarder {
    pub fn new() -> Self {
        let config = fs::read_to_string(CONFIG_PATH)
            .ok()
            .and_then(|s| serde_json::from_str::<SmsForwardConfig>(&s).ok())
            .unwrap_or_default();

        let state = fs::read_to_string(STATE_PATH)
            .ok()
            .and_then(|s| serde_json::from_str::<ForwardState>(&s).ok())
            .unwrap_or_default();

        SmsForwarder {
            config: Mutex::new(config),
            state: Mutex::new(state),
            has_service: AtomicBool::new(false),
            wan_connected: AtomicBool::new(false),
        }
    }

    /// Start the SMS forwarder with event-driven reception.
    /// Falls back to polling if the event channel disconnects.
    ///
    /// Everything runs on its own threads so `main()` reaches the HTTP server
    /// immediately; the connectivity seed below can block for up to 10 s at boot.
    pub fn start(self: &Arc<Self>, sms_events: mpsc::Receiver<Value>, service_rx: mpsc::Receiver<Value>, wan_rx: mpsc::Receiver<Value>) {
        let this = Arc::clone(self);
        spawn_named("sms-start", move || {
            this.seed_connectivity();

            let conn_self = Arc::clone(&this);
            spawn_named("sms-svc", move || conn_self.service_monitor(service_rx));

            let conn_self = Arc::clone(&this);
            spawn_named("sms-wan", move || conn_self.wan_monitor(wan_rx));

            let forwarder = Arc::clone(&this);
            spawn_named("sms-events", move || forwarder.event_loop(sms_events));
        });
    }

    /// Seed initial connectivity state (retry if services aren't registered yet).
    fn seed_connectivity(&self) {
        for attempt in 1..=5 {
            let got_service = if !self.has_service.load(Ordering::Relaxed) {
                if let Ok(data) = ubus::call("zte_nwinfo_api", "nwinfo_get_netinfo", Some("{}")) {
                    let network_type = data["network_type"].as_str().unwrap_or("");
                    let has = !network_type.is_empty() && network_type != "NO_SERVICE" && !network_type.starts_with("LIMITED_SERVICE");
                    self.has_service.store(has, Ordering::Relaxed);
                    eprintln!("[sms_forward] initial service state: {network_type} (has_service={has})");
                    has
                } else {
                    false
                }
            } else {
                true
            };

            let got_wan = if !self.wan_connected.load(Ordering::Relaxed) {
                if let Ok(data) = ubus::call("zwrt_data", "get_wwaniface", Some(r#"{"source_module":"zte_topsw_data","cid":1}"#)) {
                    let connected = data["connect_status"].as_str().map(|s| s.starts_with("ipv4")).unwrap_or(false);
                    self.wan_connected.store(connected, Ordering::Relaxed);
                    eprintln!("[sms_forward] initial WAN state: connected={connected}");
                    connected
                } else {
                    false
                }
            } else {
                true
            };

            if got_service && got_wan {
                break;
            }
            if attempt < 5 {
                eprintln!("[sms_forward] connectivity seed attempt {attempt}/5 incomplete (service={got_service}, wan={got_wan}), retrying in 2s");
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }

    /// Blocks on the service-status event channel; no timer, zero wakeups at idle.
    fn service_monitor(&self, service_rx: mpsc::Receiver<Value>) {
        for event in service_rx.iter() {
            let network_type = event["network_type"].as_str().unwrap_or("");
            let has = !network_type.is_empty() && network_type != "NO_SERVICE" && !network_type.starts_with("LIMITED_SERVICE");
            let prev = self.has_service.swap(has, Ordering::Relaxed);
            if prev != has {
                eprintln!("[sms_forward] service state changed: {network_type} (has_service={has})");
            }
        }
        eprintln!("[sms_forward] service_rx disconnected");
    }

    /// Blocks on the WAN connect-status event channel; no timer, zero wakeups at idle.
    fn wan_monitor(&self, wan_rx: mpsc::Receiver<Value>) {
        for event in wan_rx.iter() {
            let wan_status = event["wan_status"].as_str().unwrap_or("");
            let connected = wan_status.starts_with("ipv4");
            let prev = self.wan_connected.swap(connected, Ordering::Relaxed);
            if prev != connected {
                eprintln!("[sms_forward] WAN state changed: {wan_status} (connected={connected})");
            }
        }
        eprintln!("[sms_forward] wan_rx disconnected");
    }

    /// Whether an HTTP forward is worth trying: mobile data is connected, the Wi-Fi uplink is
    /// up, or there is a default route over anything else (Ethernet WAN, USB). Looking at
    /// mobile data alone, as this used to, refused every forward on a router that is online
    /// through home Wi-Fi with mobile data switched off.
    fn internet_up(&self) -> bool {
        self.wan_connected.load(Ordering::Relaxed)
            || crate::wifi_wan::uplink_state() == Some(true)
            || std::fs::read_to_string("/proc/net/route").is_ok_and(|t| has_non_cellular_default_route(&t))
    }

    /// How long the event loop may sleep before a safety-net poll: 15 min while
    /// forwarding is active, 1 h while it is disabled (the poll is a no-op then).
    fn fallback_poll_interval(&self) -> Duration {
        let config = self.config.lock().unwrap();
        let active = config.enabled && config.rules.iter().any(|r| r.enabled);
        Duration::from_secs(if active { FALLBACK_POLL_SECS } else { FALLBACK_POLL_DISABLED_SECS })
    }

    fn init_watermark(&self) {
        let last_id = self.state.lock().unwrap().last_forwarded_id;
        if last_id == 0 {
            match fetch_max_sms_id() {
                Ok(max_id) if max_id > 0 => {
                    let mut state = self.state.lock().unwrap();
                    state.last_forwarded_id = max_id;
                    save_state(&state);
                    eprintln!("[sms_forward] watermark initialized to {max_id}");
                }
                Ok(_) => eprintln!("[sms_forward] no SMS on device, watermark stays at 0"),
                Err(e) => eprintln!("[sms_forward] watermark init failed: {e}"),
            }
        }
    }

    fn event_loop(&self, rx: mpsc::Receiver<Value>) {
        self.init_watermark();

        let mut last_poll = Instant::now();
        loop {
            // Wait for an event, or run a safety-net poll after the fallback interval. While
            // forwards are waiting for a connection, wake sooner to look for one.
            let poll_every = self.fallback_poll_interval();
            let wait = if self.has_pending() { poll_every.min(Duration::from_secs(PENDING_CHECK_SECS)) } else { poll_every };
            match rx.recv_timeout(wait) {
                Ok(event) => {
                    if event["wms_status"].as_str() != Some("new_sms_received") {
                        continue;
                    }
                    let config = self.config.lock().unwrap().clone();
                    if !config.enabled || config.rules.iter().all(|r| !r.enabled) {
                        continue;
                    }
                    // Small delay to let modem store the SMS
                    std::thread::sleep(Duration::from_millis(500));
                    let last_id = self.state.lock().unwrap().last_forwarded_id;
                    eprintln!("[sms_forward] SMS event received, processing after id {last_id}");
                    // Older messages first, if the connection is back.
                    self.flush_pending();
                    self.process_new_messages(last_id);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.flush_pending();
                    // Fallback poll for any missed events
                    if last_poll.elapsed() >= poll_every {
                        self.poll_once();
                        last_poll = Instant::now();
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    eprintln!("[sms_forward] event channel disconnected, falling back to polling");
                    self.poll_loop();
                    return;
                }
            }
        }
    }

    /// Single poll cycle — used as fallback on timeout.
    fn poll_once(&self) {
        let config = self.config.lock().unwrap().clone();
        if !config.enabled || config.rules.iter().all(|r| !r.enabled) {
            return;
        }

        self.init_watermark();

        let last_id = self.state.lock().unwrap().last_forwarded_id;
        match fetch_sms_capacity() {
            Ok(cap) if cap > 0 => {
                self.process_new_messages(last_id);
            }
            Ok(_) => {}
            Err(e) => eprintln!("[sms_forward] poll: failed to fetch SMS capacity: {e}"),
        }
    }

    /// Pure polling fallback if event bus dies entirely.
    fn poll_loop(&self) {
        loop {
            self.flush_pending();
            self.poll_once();
            let interval = self.config.lock().unwrap().poll_interval_secs.max(10);
            std::thread::sleep(Duration::from_secs(interval));
        }
    }

    fn has_pending(&self) -> bool {
        self.state.lock().unwrap().log.iter().any(|e| e.pending && !e.success)
    }

    /// Sends the forwards that are waiting for a connection, oldest first, when there is one.
    /// Runs on the event-loop thread only. Mark-read and delete-after-forward are not applied
    /// to a message that goes out late.
    fn flush_pending(&self) {
        let waiting: Vec<ForwardLogEntry> =
            self.state.lock().unwrap().log.iter().filter(|e| e.pending && !e.success).cloned().collect();
        if waiting.is_empty() {
            return;
        }
        let config = self.config.lock().unwrap().clone();
        let has_service = self.has_service.load(Ordering::Relaxed);
        let internet = self.internet_up();
        let agent = http_agent();
        let mut changed = false;
        let mut sent = false;

        for entry in &waiting {
            let now = now_ts();
            let rule = config.rules.iter().find(|r| r.id == entry.rule_id);
            let step = pending_step(entry, now, config.enabled, rule, has_service, internet);
            // Err: the error text, and whether the forward keeps waiting.
            let outcome: Result<(), (String, bool)> = match (step, rule) {
                (PendingStep::Wait, _) => continue,
                (PendingStep::GiveUp(why), _) => Err((why, false)),
                (PendingStep::Try, None) => continue,
                (PendingStep::Try, Some(rule)) => {
                    if sent {
                        std::thread::sleep(Duration::from_millis(INTER_SMS_DELAY_MS));
                    }
                    let sms = DecodedSms {
                        id: entry.sms_id,
                        sender: entry.sender.clone(),
                        content: entry.content.clone(),
                        date: entry.date.clone(),
                    };
                    sent = true;
                    match forward_to(&rule.destination, &sms, &agent) {
                        Ok(()) => Ok(()),
                        Err(e) => {
                            let keeps_waiting = waits_after_failure(&rule.destination, &e);
                            Err((e, keeps_waiting))
                        }
                    }
                }
            };
            // A try that failed for a reason that can pass: the connection is probably not
            // really there, so leave the rest for the next look.
            let stop = matches!(outcome, Err((_, true)));

            let mut state = self.state.lock().unwrap();
            // The log may have changed meanwhile (cleared, trimmed, retried by hand).
            let Some(live) = state.log.iter_mut().find(|e| {
                e.pending && !e.success && e.sms_id == entry.sms_id && e.rule_id == entry.rule_id && e.timestamp == entry.timestamp
            }) else {
                continue;
            };
            match outcome {
                Ok(()) => {
                    eprintln!("[sms_forward] sent waiting SMS {} -> {}", live.sms_id, live.destination_type);
                    live.success = true;
                    live.error = None;
                    live.pending = false;
                    live.next_try = 0;
                    live.timestamp = now_ts();
                }
                Err((e, true)) => {
                    live.retries += 1;
                    live.next_try = now_ts() + pending_backoff(live.retries);
                    eprintln!("[sms_forward] waiting SMS {} -> {} failed again (try {}): {e}", live.sms_id, live.destination_type, live.retries);
                    live.error = Some(format!("{e} (will try again)"));
                }
                Err((e, false)) => {
                    eprintln!("[sms_forward] waiting SMS {} -> {} dropped: {e}", live.sms_id, live.destination_type);
                    live.pending = false;
                    live.next_try = 0;
                    live.error = Some(e);
                }
            }
            changed = true;
            drop(state);
            if stop {
                break;
            }
        }

        if changed {
            save_state(&self.state.lock().unwrap());
        }
    }

    fn process_new_messages(&self, after_id: u64) {
        let messages = match fetch_new_messages(after_id) {
            Ok(msgs) => msgs,
            Err(e) => {
                eprintln!("[sms_forward] failed to fetch messages after id {after_id}: {e}");
                return;
            }
        };

        if messages.is_empty() {
            return;
        }

        eprintln!(
            "[sms_forward] found {} new message(s) after id {after_id}",
            messages.len()
        );

        let config = self.config.lock().unwrap().clone();
        let enabled_rules: Vec<&ForwardRule> =
            config.rules.iter().filter(|r| r.enabled).collect();

        if enabled_rules.is_empty() {
            return;
        }

        let agent = http_agent();
        let mut max_processed_id = after_id;

        for sms in &messages {
            if sms.id <= after_id {
                continue;
            }

            let mut all_succeeded = true;

            for (i, rule) in enabled_rules.iter().enumerate() {
                // Skip firmware echo: sender matches destination AND content is garbled
                if is_forward_loop(&rule.destination, &sms.sender) && is_garbled_echo(&sms.content) {
                    continue;
                }

                if !matches_filter(&rule.filter, &sms.sender, &sms.content) {
                    continue;
                }

                // Pre-forward connectivity check
                let connectivity_err = match &rule.destination {
                    ForwardDestination::Sms { .. } => {
                        if !self.has_service.load(Ordering::Relaxed) {
                            Some("no cellular service".to_string())
                        } else {
                            None
                        }
                    }
                    _ => {
                        if !self.internet_up() {
                            Some("no internet connection".to_string())
                        } else {
                            None
                        }
                    }
                };

                if let Some(err) = connectivity_err {
                    eprintln!("[sms_forward] SMS {} -> {} waits: {err}", sms.id, destination_type_name(&rule.destination));
                    let entry = ForwardLogEntry {
                        timestamp: now_ts(),
                        sms_id: sms.id,
                        sender: sms.sender.clone(),
                        content_preview: preview(&sms.content, 80),
                        rule_name: rule.name.clone(),
                        destination_type: destination_type_name(&rule.destination).to_string(),
                        success: false,
                        error: Some(format!("{err} (will be sent when the connection is back)")),
                        rule_id: rule.id,
                        content: sms.content.clone(),
                        date: sms.date.clone(),
                        pending: true,
                        retries: 0,
                        next_try: 0,
                    };
                    let mut state = self.state.lock().unwrap();
                    state.log.push(entry);
                    if state.log.len() > MAX_LOG_ENTRIES {
                        let excess = state.log.len() - MAX_LOG_ENTRIES;
                        state.log.drain(..excess);
                    }
                    drop(state);
                    all_succeeded = false;
                    if i + 1 < enabled_rules.len() {
                        std::thread::sleep(Duration::from_millis(INTER_RULE_DELAY_MS));
                    }
                    continue;
                }

                let result = forward_with_retry(&rule.destination, sms, &agent);

                if result.is_err() {
                    all_succeeded = false;
                }
                // A failure that can pass (no route after all, DNS, a server error) waits and
                // goes out later instead of being lost.
                let waits = result.as_ref().is_err_and(|e| waits_after_failure(&rule.destination, e));
                let result = if waits { result.map_err(|e| format!("{e} (will try again)")) } else { result };

                let entry = ForwardLogEntry {
                    timestamp: now_ts(),
                    sms_id: sms.id,
                    sender: sms.sender.clone(),
                    content_preview: preview(&sms.content, 80),
                    rule_name: rule.name.clone(),
                    destination_type: destination_type_name(&rule.destination).to_string(),
                    success: result.is_ok(),
                    error: result.err(),
                    rule_id: rule.id,
                    content: sms.content.clone(),
                    date: sms.date.clone(),
                    pending: waits,
                    retries: 0,
                    next_try: if waits { now_ts() + PENDING_BACKOFF_SECS[0] } else { 0 },
                };

                let mut state = self.state.lock().unwrap();
                state.log.push(entry);
                if state.log.len() > MAX_LOG_ENTRIES {
                    let excess = state.log.len() - MAX_LOG_ENTRIES;
                    state.log.drain(..excess);
                }
                drop(state);

                // Delay between rules for the same SMS
                if i + 1 < enabled_rules.len() {
                    std::thread::sleep(Duration::from_millis(INTER_RULE_DELAY_MS));
                }
            }

            if sms.id > max_processed_id {
                max_processed_id = sms.id;
            }

            // Post-forward actions — only when ALL rules succeeded
            if all_succeeded && config.mark_read_after_forward {
                if let Err(e) = ubus::call(
                    "zwrt_wms",
                    "zwrt_wms_modify_tag",
                    Some(&json!({"id": sms.id.to_string(), "tag": 0}).to_string()),
                ) {
                    eprintln!("[sms_forward] mark-read failed for SMS {}: {e}", sms.id);
                }
            }
            if all_succeeded && config.delete_after_forward {
                if let Err(e) = ubus::call(
                    "zwrt_wms",
                    "zwrt_wms_delete_sms",
                    Some(&json!({"id": sms.id.to_string()}).to_string()),
                ) {
                    eprintln!("[sms_forward] delete failed for SMS {}: {e}", sms.id);
                }
            }

            // Delay between different SMS messages
            std::thread::sleep(Duration::from_millis(INTER_SMS_DELAY_MS));
        }

        // Update watermark
        let mut state = self.state.lock().unwrap();
        state.last_forwarded_id = max_processed_id;
        save_state(&state);
    }
}

fn preview(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...", &s[..s.floor_char_boundary(max)])
    }
}

fn forward_with_retry(
    dest: &ForwardDestination,
    sms: &DecodedSms,
    agent: &ureq::Agent,
) -> Result<(), String> {
    let mut last_err = String::new();

    for attempt in 0..MAX_RETRIES {
        match forward_to(dest, sms, agent) {
            Ok(()) => return Ok(()),
            Err(e) => {
                eprintln!(
                    "[sms_forward] attempt {}/{MAX_RETRIES} failed for SMS {} -> {}: {e}",
                    attempt + 1,
                    sms.id,
                    destination_type_name(dest),
                );
                if !is_transient_error(&e) {
                    return Err(e);
                }
                last_err = e;
                if attempt + 1 < MAX_RETRIES {
                    std::thread::sleep(Duration::from_secs(RETRY_DELAYS[attempt as usize]));
                }
            }
        }
    }

    Err(format!("{last_err} (failed after {MAX_RETRIES} retries)"))
}

// ── ubus helpers ────────────────────────────────────────────────────

/// Query SMS from both NV and SIM storage, merged and deduplicated by ID.
/// ZTE firmware bug: mem_store=2 ("all") silently omits SIM messages.
fn fetch_sms_both_stores(tags: u64, page: u64, count: u64, order: &str) -> Vec<Value> {
    let mut all: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();

    for store in [1u64, 0] {
        // NV (1) first — more common, then SIM (0)
        let params = json!({
            "tags": tags,
            "page": page,
            "data_per_page": count,
            "mem_store": store,
            "order_by": order,
        });
        if let Ok(data) = ubus::call("zwrt_wms", "zte_libwms_get_sms_data", Some(&params.to_string())) {
            if let Some(arr) = data["messages"].as_array() {
                for item in arr {
                    let id = item["id"]
                        .as_u64()
                        .or_else(|| item["id"].as_str().and_then(|s| s.parse().ok()))
                        .unwrap_or(0);
                    if seen.insert(id) {
                        all.push(item.clone());
                    }
                }
            }
        }
    }
    all
}

/// `fetch_sms_both_stores` with `number`/`content` decrypted. The international (STD)
/// firmware encrypts both with the agent's session key (see `sms_crypto`); left alone they
/// reach notifications and forwards as base64 ciphertext. A browser login or an agent
/// restart leaves the key stale, so one re-key and refetch covers that, as in `sms::sms_list`.
fn fetch_sms_decrypted(tags: u64, page: u64, count: u64, order: &str) -> Result<Vec<Value>, String> {
    let mut list = fetch_sms_both_stores(tags, page, count, order);
    if let Err(first) = decrypt_list(&mut list) {
        eprintln!("[sms_forward] decrypt failed ({first}); re-keying");
        crate::sms_crypto::rekey()?;
        list = fetch_sms_both_stores(tags, page, count, order);
        decrypt_list(&mut list)?;
    }
    Ok(list)
}

/// Decrypt `number`/`content` in place, leaving the firmware's UCS-2 hex for the caller.
fn decrypt_list(list: &mut [Value]) -> Result<(), String> {
    for item in list.iter_mut() {
        for field in ["number", "content"] {
            let Some(raw) = item[field].as_str().map(str::to_string) else { continue };
            if let Some(plain) = crate::sms_crypto::decrypt_field(&raw)? {
                item[field] = Value::String(plain);
            }
        }
    }
    Ok(())
}

/// Returns the unread SMS count.
fn fetch_sms_capacity() -> Result<u64, String> {
    let data = ubus::call("zwrt_wms", "zwrt_wms_get_wms_capacity", Some("{}"))?;
    Ok(data["sms_dev_unread_num"]
        .as_u64()
        .or_else(|| {
            data["sms_dev_unread_num"]
                .as_str()
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or(0))
}

/// Fetch SMS list and return messages with id > after_id, sorted ascending.
pub(crate) fn fetch_new_messages(after_id: u64) -> Result<Vec<DecodedSms>, String> {
    let sms_list = fetch_sms_decrypted(1, 0, 50, "order by id desc")?;
    Ok(decode_new(&sms_list, after_id))
}

/// Received messages newer than `after_id` from a decrypted `zte_libwms_get_sms_data`
/// list, with number and text decoded from UCS-2 hex.
fn decode_new(sms_list: &[Value], after_id: u64) -> Vec<DecodedSms> {
    let mut messages: Vec<DecodedSms> = Vec::new();

    for item in sms_list {
        let id = item["id"]
            .as_u64()
            .or_else(|| item["id"].as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(0);

        if id <= after_id {
            continue;
        }

        // tag: 0=unread, 1=read, 2=sent, 3=draft — only forward received (0/1)
        let tag_num = item["tag"]
            .as_u64()
            .or_else(|| item["tag"].as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(0);
        if tag_num >= 2 {
            continue;
        }

        let sender_raw = item["number"].as_str().unwrap_or("");
        let content_raw = item["content"].as_str().unwrap_or("");
        let date = item["date"]
            .as_str()
            .or_else(|| item["received_time"].as_str())
            .or_else(|| item["sms_time"].as_str())
            .unwrap_or("")
            .to_string();

        let sender = decode_sender(sender_raw);

        let content = if is_ucs2_hex(content_raw) {
            decode_ucs2_hex(content_raw)
        } else {
            content_raw.to_string()
        };

        messages.push(DecodedSms {
            id,
            sender,
            content,
            date,
        });
    }

    messages.sort_by_key(|m| m.id);
    messages
}

/// Get the maximum SMS id currently on the device.
pub(crate) fn fetch_max_sms_id() -> Result<u64, String> {
    let all = fetch_sms_both_stores(10, 0, 5, "order by id desc");

    let max_id = all
        .iter()
        .filter_map(|item| {
            item["id"]
                .as_u64()
                .or_else(|| item["id"].as_str().and_then(|s| s.parse().ok()))
        })
        .max()
        .unwrap_or(0);

    Ok(max_id)
}

// ── Persistence ─────────────────────────────────────────────────────

fn save_config(config: &SmsForwardConfig) {
    if let Ok(json) = serde_json::to_string_pretty(config) {
        let _ = fs::write(CONFIG_PATH, json);
    }
}

fn save_state(state: &ForwardState) {
    if let Ok(json) = serde_json::to_string(state) {
        let _ = fs::write(STATE_PATH, json);
    }
}

// ── HTTP handlers ───────────────────────────────────────────────────

/// GET /api/sms/forward/config
pub fn config_get(state: &AppState) -> (u16, Value) {
    let config = state.sms_forward.config.lock().unwrap();
    let fwd_state = state.sms_forward.state.lock().unwrap();
    (
        200,
        json!({
            "ok": true,
            "data": {
                "config": *config,
                "last_forwarded_id": fwd_state.last_forwarded_id,
            }
        }),
    )
}

/// PUT /api/sms/forward/config
pub fn config_set(state: &AppState, body: &[u8]) -> (u16, Value) {
    #[derive(Deserialize)]
    struct Req {
        #[serde(default)]
        enabled: Option<bool>,
        #[serde(default)]
        poll_interval_secs: Option<u64>,
        #[serde(default)]
        mark_read_after_forward: Option<bool>,
        #[serde(default)]
        delete_after_forward: Option<bool>,
    }

    let req: Req = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return (400, json!({"ok": false, "error": format!("invalid JSON: {e}")})),
    };

    let mut config = state.sms_forward.config.lock().unwrap();

    if let Some(enabled) = req.enabled {
        config.enabled = enabled;
    }
    if let Some(interval) = req.poll_interval_secs {
        if interval < 10 {
            return (400, json!({"ok": false, "error": "poll_interval_secs must be >= 10"}));
        }
        config.poll_interval_secs = interval;
    }
    if let Some(v) = req.mark_read_after_forward {
        config.mark_read_after_forward = v;
    }
    if let Some(v) = req.delete_after_forward {
        config.delete_after_forward = v;
    }

    save_config(&config);
    (200, json!({"ok": true, "data": *config}))
}

/// POST /api/sms/forward/rules — Create a new rule
pub fn rules_create(state: &AppState, body: &[u8]) -> (u16, Value) {
    #[derive(Deserialize)]
    struct Req {
        name: String,
        #[serde(default = "default_true")]
        enabled: bool,
        filter: SmsFilter,
        destination: ForwardDestination,
    }

    let req: Req = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return (400, json!({"ok": false, "error": format!("invalid JSON: {e}")})),
    };

    let mut config = state.sms_forward.config.lock().unwrap();
    let next_id = config.rules.iter().map(|r| r.id).max().unwrap_or(0) + 1;

    let rule = ForwardRule {
        id: next_id,
        name: req.name,
        enabled: req.enabled,
        filter: req.filter,
        destination: req.destination,
    };

    let result = json!({"ok": true, "data": rule});
    config.rules.push(rule);
    save_config(&config);
    (201, result)
}

fn default_true() -> bool {
    true
}

/// PUT /api/sms/forward/rules — Update a rule
pub fn rules_update(state: &AppState, body: &[u8]) -> (u16, Value) {
    #[derive(Deserialize)]
    struct Req {
        id: u32,
        name: String,
        enabled: bool,
        filter: SmsFilter,
        destination: ForwardDestination,
    }

    let req: Req = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return (400, json!({"ok": false, "error": format!("invalid JSON: {e}")})),
    };

    let mut config = state.sms_forward.config.lock().unwrap();
    let rule = match config.rules.iter_mut().find(|r| r.id == req.id) {
        Some(r) => r,
        None => return (404, json!({"ok": false, "error": "rule not found"})),
    };

    rule.name = req.name;
    rule.enabled = req.enabled;
    rule.filter = req.filter;
    rule.destination = req.destination;

    let result = json!({"ok": true, "data": rule.clone()});
    save_config(&config);
    (200, result)
}

/// DELETE /api/sms/forward/rules — Delete a rule
pub fn rules_delete(state: &AppState, body: &[u8]) -> (u16, Value) {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return (400, json!({"ok": false, "error": "invalid JSON"})),
    };
    let id = match parsed["id"].as_u64() {
        Some(id) => id as u32,
        None => return (400, json!({"ok": false, "error": "missing 'id' field"})),
    };

    let mut config = state.sms_forward.config.lock().unwrap();
    let len_before = config.rules.len();
    config.rules.retain(|r| r.id != id);

    if config.rules.len() == len_before {
        return (404, json!({"ok": false, "error": "rule not found"}));
    }

    save_config(&config);
    (200, json!({"ok": true}))
}

/// PUT /api/sms/forward/rules/toggle — Enable/disable a rule
pub fn rules_toggle(state: &AppState, body: &[u8]) -> (u16, Value) {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return (400, json!({"ok": false, "error": "invalid JSON"})),
    };
    let id = match parsed["id"].as_u64() {
        Some(id) => id as u32,
        None => return (400, json!({"ok": false, "error": "missing 'id' field"})),
    };
    let enabled = match parsed["enabled"].as_bool() {
        Some(e) => e,
        None => return (400, json!({"ok": false, "error": "missing 'enabled' field"})),
    };

    let mut config = state.sms_forward.config.lock().unwrap();
    let rule = match config.rules.iter_mut().find(|r| r.id == id) {
        Some(r) => r,
        None => return (404, json!({"ok": false, "error": "rule not found"})),
    };

    rule.enabled = enabled;
    let result = json!({"ok": true, "data": rule.clone()});
    save_config(&config);
    (200, result)
}

/// POST /api/sms/forward/test — Send a test message
pub fn test_forward(state: &AppState, body: &[u8]) -> (u16, Value) {
    #[derive(Deserialize)]
    struct Req {
        destination: ForwardDestination,
    }

    let req: Req = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return (400, json!({"ok": false, "error": format!("invalid JSON: {e}")})),
    };

    let _ = state; // keep signature consistent

    let test_sms = DecodedSms {
        id: 0,
        sender: "+1234567890".to_string(),
        content: "This is a test message from zte-agent SMS forwarder.".to_string(),
        date: "2025-01-01 12:00:00".to_string(),
    };

    let agent = http_agent();
    match forward_to(&req.destination, &test_sms, &agent) {
        Ok(()) => (200, json!({"ok": true, "data": {"status": "sent"}})),
        Err(e) => (502, json!({"ok": false, "error": e})),
    }
}

/// GET /api/sms/forward/log — returns newest-first
pub fn log_get(state: &AppState) -> (u16, Value) {
    let fwd_state = state.sms_forward.state.lock().unwrap();
    let mut log = fwd_state.log.clone();
    log.reverse();
    (200, json!({"ok": true, "data": log}))
}

/// POST /api/sms/forward/log/clear
pub fn log_clear(state: &AppState) -> (u16, Value) {
    let mut fwd_state = state.sms_forward.state.lock().unwrap();
    fwd_state.log.clear();
    save_state(&fwd_state);
    (200, json!({"ok": true}))
}

/// POST /api/sms/forward/retry — Retry a failed forward log entry
pub fn retry_forward(state: &AppState, body: &[u8]) -> (u16, Value) {
    #[derive(Deserialize)]
    struct Req {
        index: usize,
    }

    let req: Req = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return (400, json!({"ok": false, "error": format!("invalid JSON: {e}")})),
    };

    // Convert reversed index (newest-first) to internal chronological index
    let (entry_clone, rule_id, internal_index) = {
        let fwd_state = state.sms_forward.state.lock().unwrap();
        let internal_index = match fwd_state.log.len().checked_sub(1 + req.index) {
            Some(i) => i,
            None => return (404, json!({"ok": false, "error": "log entry not found"})),
        };
        let entry = match fwd_state.log.get(internal_index) {
            Some(e) => e,
            None => return (404, json!({"ok": false, "error": "log entry not found"})),
        };
        if entry.success {
            return (400, json!({"ok": false, "error": "entry already succeeded"}));
        }
        (entry.clone(), entry.rule_id, internal_index)
    };

    // Look up rule by id from current config
    let dest = {
        let config = state.sms_forward.config.lock().unwrap();
        match config.rules.iter().find(|r| r.id == rule_id) {
            Some(rule) => rule.destination.clone(),
            None => return (404, json!({"ok": false, "error": "rule no longer exists"})),
        }
    };

    // Reconstruct the SMS from stored log data
    let sms = DecodedSms {
        id: entry_clone.sms_id,
        sender: entry_clone.sender.clone(),
        content: entry_clone.content.clone(),
        date: entry_clone.date.clone(),
    };

    // Single attempt — no auto-retry for manual retries
    let agent = http_agent();
    let result = forward_to(&dest, &sms, &agent);

    // Update the log entry
    let mut fwd_state = state.sms_forward.state.lock().unwrap();
    if let Some(entry) = fwd_state.log.get_mut(internal_index) {
        match &result {
            Ok(()) => {
                entry.success = true;
                entry.error = None;
                entry.timestamp = now_ts();
                entry.pending = false;
                entry.next_try = 0;
            }
            Err(e) => {
                entry.error = Some(e.clone());
                entry.timestamp = now_ts();
            }
        }
    }
    save_state(&fwd_state);

    match result {
        Ok(()) => (200, json!({"ok": true, "data": {"status": "sent"}})),
        Err(e) => (502, json!({"ok": false, "error": e})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting_entry(timestamp: i64, next_try: i64) -> ForwardLogEntry {
        ForwardLogEntry {
            timestamp,
            sms_id: 7,
            sender: "10086".into(),
            content_preview: "code 1234".into(),
            rule_name: "tg".into(),
            destination_type: "telegram".into(),
            success: false,
            error: Some("no internet connection (will be sent when the connection is back)".into()),
            rule_id: 1,
            content: "code 1234".into(),
            date: String::new(),
            pending: true,
            retries: 0,
            next_try,
        }
    }

    fn rule(enabled: bool, destination: ForwardDestination) -> ForwardRule {
        ForwardRule { id: 1, name: "tg".into(), enabled, filter: SmsFilter::All, destination }
    }

    fn webhook() -> ForwardDestination {
        ForwardDestination::Webhook { url: "https://example.invalid/hook".into(), method: "POST".into(), headers: vec![] }
    }

    fn by_sms() -> ForwardDestination {
        ForwardDestination::Sms { forward_number: "10000".into() }
    }

    #[test]
    fn a_waiting_forward_goes_out_when_its_kind_of_connection_is_back() {
        let now = SANE_EPOCH + 1_000_000;
        let e = waiting_entry(now - 600, 0);
        let http = rule(true, webhook());
        let sms = rule(true, by_sms());
        // Offline: wait. Online: try. Each destination looks at its own kind of connection.
        assert_eq!(pending_step(&e, now, true, Some(&http), true, false), PendingStep::Wait);
        assert_eq!(pending_step(&e, now, true, Some(&http), false, true), PendingStep::Try);
        assert_eq!(pending_step(&e, now, true, Some(&sms), false, true), PendingStep::Wait);
        assert_eq!(pending_step(&e, now, true, Some(&sms), true, false), PendingStep::Try);
    }

    #[test]
    fn a_waiting_forward_is_given_up_when_it_can_no_longer_be_sent() {
        let now = SANE_EPOCH + 1_000_000;
        let e = waiting_entry(now - 600, 0);
        let http = rule(true, webhook());
        let gave_up = |s: PendingStep| matches!(s, PendingStep::GiveUp(_));
        assert!(gave_up(pending_step(&e, now, false, Some(&http), true, true)), "forwarding off");
        assert!(gave_up(pending_step(&e, now, true, None, true, true)), "rule deleted");
        assert!(gave_up(pending_step(&e, now, true, Some(&rule(false, webhook())), true, true)), "rule off");
        // A day old: given up, online or not. Just under a day: still sent.
        let old = waiting_entry(now - PENDING_MAX_AGE_SECS - 1, 0);
        assert!(gave_up(pending_step(&old, now, true, Some(&http), true, true)));
        assert!(gave_up(pending_step(&old, now, true, Some(&http), false, false)));
        let almost = waiting_entry(now - PENDING_MAX_AGE_SECS + 60, 0);
        assert_eq!(pending_step(&almost, now, true, Some(&http), true, true), PendingStep::Try);
    }

    #[test]
    fn a_wrong_clock_neither_drops_nor_stalls_a_waiting_forward() {
        let http = rule(true, webhook());
        let now = SANE_EPOCH + 1_000_000;
        // Stamped in 1970, before the router knew the time: not "decades old", it is sent.
        let boot = waiting_entry(120, 0);
        assert_eq!(pending_step(&boot, now, true, Some(&http), true, true), PendingStep::Try);
        // next_try within the backoff range holds it back ...
        let soon = waiting_entry(now - 600, now + 300);
        assert_eq!(pending_step(&soon, now, true, Some(&http), true, true), PendingStep::Wait);
        // ... one far in the future (the clock went back) does not.
        let far = waiting_entry(now - 600, now + 100_000);
        assert_eq!(pending_step(&far, now, true, Some(&http), true, true), PendingStep::Try);
    }

    /// The whole path against a local listener: nothing while offline, a server error keeps
    /// the forward waiting with a backoff, the next good answer sends it, and a refusal that
    /// will not change drops it.
    #[test]
    fn waiting_forwards_are_sent_through_the_real_path() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        let (seen_tx, seen_rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            for status in [500, 200, 401] {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                // Headers, then the body Content-Length announces.
                loop {
                    let n = s.read(&mut buf).unwrap();
                    req.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&req).to_string();
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let len = text.to_ascii_lowercase().split("content-length:").nth(1)
                            .and_then(|v| v.lines().next()).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                        if req.len() >= head_end + 4 + len || n == 0 {
                            break;
                        }
                    } else if n == 0 {
                        break;
                    }
                }
                seen_tx.send(String::from_utf8_lossy(&req).to_string()).unwrap();
                write!(s, "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        });

        let fwd = SmsForwarder::new();
        {
            let mut c = fwd.config.lock().unwrap();
            c.enabled = true;
            c.rules = vec![rule(true, ForwardDestination::Webhook { url, method: "POST".into(), headers: vec![] })];
            let mut s = fwd.state.lock().unwrap();
            s.log = vec![waiting_entry(now_ts() - 100, 0)];
        }
        let entry = |i: usize| fwd.state.lock().unwrap().log[i].clone();

        // Offline: nothing is sent, nothing changes.
        fwd.wan_connected.store(false, Ordering::Relaxed);
        fwd.flush_pending();
        assert!(entry(0).pending && entry(0).retries == 0);
        assert!(seen_rx.try_recv().is_err(), "no request while offline");

        // Online, the server answers 500: still waiting, with a backoff.
        fwd.wan_connected.store(true, Ordering::Relaxed);
        fwd.flush_pending();
        let e = entry(0);
        assert!(e.pending && !e.success && e.retries == 1 && e.next_try > now_ts(), "{:?}", e.error);
        assert!(e.error.as_deref().unwrap().contains("will try again"));
        let first = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(first.contains("code 1234"), "the message text is in the request");

        // Not due yet: no second request.
        fwd.flush_pending();
        assert_eq!(entry(0).retries, 1);
        assert!(seen_rx.try_recv().is_err());

        // Due, the server answers 200: sent.
        fwd.state.lock().unwrap().log[0].next_try = 0;
        fwd.flush_pending();
        let e = entry(0);
        assert!(e.success && !e.pending && e.error.is_none());
        seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!fwd.has_pending());

        // Another one, the server answers 401: dropped, not retried for ever.
        fwd.state.lock().unwrap().log.push(waiting_entry(now_ts() - 50, 0));
        fwd.flush_pending();
        let e = entry(1);
        assert!(!e.pending && !e.success && e.error.as_deref().unwrap().contains("401"), "{:?}", e.error);
        assert!(!fwd.has_pending());
    }

    #[test]
    fn backoff_grows_and_then_stays() {
        assert_eq!(pending_backoff(0), 60);
        assert_eq!(pending_backoff(1), 60);
        assert_eq!(pending_backoff(2), 120);
        assert_eq!(pending_backoff(5), 900);
        assert_eq!(pending_backoff(500), 900);
    }

    #[test]
    fn only_http_failures_that_can_pass_wait_for_later() {
        let timeout = "telegram: connection timed out (failed after 3 retries)";
        assert!(waits_after_failure(&webhook(), timeout));
        assert!(!waits_after_failure(&webhook(), "webhook: HTTP 401 (permanent error)"));
        // By SMS: never repeated later, whatever the failure.
        assert!(!waits_after_failure(&by_sms(), timeout));
    }

    #[test]
    fn state_files_from_older_versions_still_load_and_plain_entries_look_the_same() {
        let old = r#"{"last_forwarded_id":5,"log":[{"timestamp":1,"sms_id":5,"sender":"a","content_preview":"b","rule_name":"r","destination_type":"telegram","success":false,"error":"no internet connection (permanent error)","rule_id":1,"content":"b","date":""}]}"#;
        let state: ForwardState = serde_json::from_str(old).unwrap();
        assert!(!state.log[0].pending, "an old failure is not picked up as waiting");
        // An entry that is not waiting serializes without the new fields.
        let out = serde_json::to_string(&state.log[0]).unwrap();
        assert!(!out.contains("pending") && !out.contains("retries") && !out.contains("next_try"));
        // A waiting one keeps them across a restart.
        let w = waiting_entry(SANE_EPOCH + 5, SANE_EPOCH + 65);
        let back: ForwardLogEntry = serde_json::from_str(&serde_json::to_string(&w).unwrap()).unwrap();
        assert!(back.pending && back.next_try == SANE_EPOCH + 65);
    }

    #[test]
    fn plain_numbers_that_look_like_hex_are_not_decoded() {
        // 16 digits: valid "UCS-2 hex", but it is the number itself.
        assert_eq!(decode_sender("1069032822090182"), "1069032822090182");
        assert_eq!(decode_sender("106930588888"), "106930588888");
        // Real UCS-2 hex of a number, of "+86…" and of an alphanumeric sender.
        assert_eq!(decode_sender("0031003000300038"), "1008");
        assert_eq!(decode_sender(&encode_ucs2_hex("+8613800000000")), "+8613800000000");
        assert_eq!(decode_sender(&encode_ucs2_hex("APPLE")), "APPLE");
        // Odd lengths and plain text pass through.
        assert_eq!(decode_sender("106930588888001"), "106930588888001");
        assert_eq!(decode_sender("CMCC"), "CMCC");
        assert_eq!(decode_sender(""), "");
    }

    #[test]
    fn online_through_wifi_or_ethernet_counts_but_the_modem_route_does_not() {
        let head = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n";
        let lan = "br-lan\t0000A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n";
        let modem = "rmnet_data0\t00000000\t01020364\t0003\t0\t0\t100\t00000000\t0\t0\t0\n";
        let wifi = "wlan4\t00000000\t0132A8C0\t0003\t0\t0\t10\t00000000\t0\t0\t0\n";
        let down = "eth0\t00000000\t0132A8C0\t0002\t0\t0\t10\t00000000\t0\t0\t0\n";
        assert!(!has_non_cellular_default_route(&format!("{head}{lan}")));
        assert!(!has_non_cellular_default_route(&format!("{head}{lan}{modem}")));
        assert!(has_non_cellular_default_route(&format!("{head}{lan}{modem}{wifi}")));
        assert!(!has_non_cellular_default_route(&format!("{head}{lan}{down}")));
        assert!(!has_non_cellular_default_route(""));
    }

    /// The session key is process-global; keep the tests that set it from interleaving.
    static KEY_LOCK: Mutex<()> = Mutex::new(());

    const NUMBER: &str = "+8613800000000";

    #[test]
    fn ucs2_hex_keeps_emoji() {
        let text = "验证码 123456，请勿泄露 😀";
        assert_eq!(decode_ucs2_hex(&encode_ucs2_hex(text)), text);
    }

    #[test]
    fn plain_ucs2_items_decode_without_a_key() {
        // Firmware without field encryption: no key is needed and nothing is touched.
        let items = vec![json!({
            "id": "7", "tag": "1", "date": "26,11,07,19,33,30,+32",
            "number": encode_ucs2_hex(NUMBER), "content": encode_ucs2_hex("Hello 你好"),
        })];
        let mut list = items.clone();
        decrypt_list(&mut list).unwrap();
        assert_eq!(list, items);
        let out = decode_new(&list, 0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].sender, NUMBER);
        assert_eq!(out[0].content, "Hello 你好");
    }

    #[test]
    fn encrypted_items_decode_to_text() {
        let _guard = KEY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::sms_crypto::set_key_for_tests([7u8; 32]);
        let enc = |s: &str| crate::sms_crypto::encrypt_field(&encode_ucs2_hex(s)).unwrap();
        let mut list = vec![
            json!({"id": 54, "tag": "0", "date": "26,11,07,19,33,30,+32",
                   "number": enc(NUMBER), "content": enc("【测试】验证码 123456 😀")}),
            json!({"id": 50, "tag": "2", "date": "", "number": enc("10086"), "content": enc("sent")}),
        ];
        decrypt_list(&mut list).unwrap();
        let out = decode_new(&list, 0);
        assert_eq!(out.len(), 1, "sent messages are skipped");
        assert_eq!(out[0].id, 54);
        assert_eq!(out[0].sender, NUMBER);
        assert_eq!(out[0].content, "【测试】验证码 123456 😀");
        assert!(decode_new(&list, 54).is_empty());
    }

    #[test]
    fn stale_key_is_an_error_not_ciphertext() {
        // Read with a different key than the firmware used: the caller must re-key, never
        // pass the ciphertext on as message text.
        let _guard = KEY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::sms_crypto::set_key_for_tests([1u8; 32]);
        let ct = crate::sms_crypto::encrypt_field(&encode_ucs2_hex("hello there")).unwrap();
        crate::sms_crypto::set_key_for_tests([2u8; 32]);
        let mut list = vec![json!({"id": 1, "tag": "0", "number": "", "content": ct})];
        assert!(decrypt_list(&mut list).is_err());
    }
}
