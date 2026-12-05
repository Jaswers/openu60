//! The relay itself: introduces phones to routers and forwards their encrypted packets when a
//! direct path cannot be punched. It never holds a key that could decrypt anything. Lives in
//! the library so tests can run one in-process; the `openu60-relay` binary is a thin wrapper.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ring::hmac;
use tokio::net::UdpSocket;
use tokio::sync::Mutex;

use crate::identity::{device_id_hex, device_id_of, verify};
use crate::proto::{self, DeviceId, Frame, Role, Token};

/// A session is dropped when no PING arrives for this long.
const SESSION_TTL: Duration = Duration::from_secs(90);
/// Stateless challenge bucket width (current + previous bucket are valid = 10-20 s).
const CHALLENGE_BUCKET_SECS: u64 = 10;
const MAX_SESSIONS: usize = 20_000;
const MAX_SESSIONS_PER_IP: usize = 64;
const MAX_LINKS_PER_SESSION: usize = 16;
const MAX_LINKS: usize = 64_000;
const MAX_RATE_IPS: usize = 16_384;
/// Per-IP control-plane budget for Hello/Register packets (burst 20, refill 4/s).
const CTRL_BURST: f64 = 20.0;
const CTRL_REFILL_PER_SEC: f64 = 4.0;

struct Session {
    addr: SocketAddr,
    role: Role,
    device: DeviceId,
    last_seen: Instant,
    links: Vec<u32>,
    relayed_bytes: u64,
}

struct Link {
    a: Token,
    b: Token,
}

#[derive(Default)]
struct State {
    sessions: HashMap<Token, Session>,
    /// O(1) per-IP session counter.
    ip_counts: HashMap<IpAddr, usize>,
    /// Devices by id: only Role::Device sessions are listed here.
    devices: HashMap<DeviceId, Token>,
    links: HashMap<u32, Link>,
    /// Per-IP rate limiter for Hello/Register packets.
    ctrl_limits: HashMap<IpAddr, (f64, Instant)>,
}

impl State {
    fn sessions_from(&self, ip: IpAddr) -> usize {
        self.ip_counts.get(&ip).copied().unwrap_or(0)
    }

    fn admit_ctrl(&mut self, ip: IpAddr) -> bool {
        if self.ctrl_limits.len() >= MAX_RATE_IPS && !self.ctrl_limits.contains_key(&ip) {
            self.ctrl_limits.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(120));
            if self.ctrl_limits.len() >= MAX_RATE_IPS {
                return false;
            }
        }
        let now = Instant::now();
        let (bucket, at) = self.ctrl_limits.entry(ip).or_insert((CTRL_BURST, now));
        *bucket = (*bucket + now.duration_since(*at).as_secs_f64() * CTRL_REFILL_PER_SEC).min(CTRL_BURST);
        *at = now;
        if *bucket < 1.0 {
            return false;
        }
        *bucket -= 1.0;
        true
    }

    fn new_link_id(&self) -> u32 {
        loop {
            let id: u32 = rand::random();
            if id & 0xFFFF != 0 && !self.links.contains_key(&id) {
                return id;
            }
        }
    }

    fn drop_session(&mut self, token: &Token) -> Vec<(u32, Token)> {
        let mut notify = Vec::new();
        if let Some(s) = self.sessions.remove(token) {
            if let Some(cnt) = self.ip_counts.get_mut(&s.addr.ip()) {
                *cnt = cnt.saturating_sub(1);
                if *cnt == 0 {
                    self.ip_counts.remove(&s.addr.ip());
                }
            }
            if s.role == Role::Device && self.devices.get(&s.device) == Some(token) {
                self.devices.remove(&s.device);
            }
            for link in s.links {
                if let Some(l) = self.links.remove(&link) {
                    let other = if l.a == *token { l.b } else { l.a };
                    notify.push((link, other));
                    if let Some(o) = self.sessions.get_mut(&other) {
                        o.links.retain(|x| *x != link);
                    }
                }
            }
        }
        notify
    }
}

fn challenge_cookie(key: &hmac::Key, src: SocketAddr, bucket: u64) -> proto::Nonce {
    let mut msg = Vec::with_capacity(38);
    msg.extend_from_slice(b"OU60-challenge\0");
    match src.ip() {
        IpAddr::V4(v4) => {
            msg.push(4);
            msg.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            msg.push(6);
            msg.extend_from_slice(&v6.octets());
        }
    }
    msg.extend_from_slice(&src.port().to_be_bytes());
    msg.extend_from_slice(&bucket.to_be_bytes());
    let tag = hmac::sign(key, &msg);
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&tag.as_ref()[..16]);
    nonce
}

fn verify_cookie(key: &hmac::Key, src: SocketAddr, bucket: u64, nonce: &proto::Nonce) -> bool {
    let cur = challenge_cookie(key, src, bucket);
    if cur == *nonce {
        return true;
    }
    bucket > 0 && challenge_cookie(key, src, bucket - 1) == *nonce
}

pub struct Relay {
    sock: UdpSocket,
    started: Instant,
    challenge_key: hmac::Key,
    allow_short_hello: bool,
    state: Mutex<State>,
}

impl Relay {
    fn current_bucket(&self) -> u64 {
        self.started.elapsed().as_secs() / CHALLENGE_BUCKET_SECS
    }

    async fn send(&self, frame: &Frame, to: SocketAddr) {
        if let Err(e) = self.sock.send_to(&frame.encode(), to).await {
            log::debug!("send to {to}: {e}");
        }
    }

    async fn handle(&self, buf: &mut [u8], src: SocketAddr) {
        if proto::is_data(buf) {
            self.forward(buf, src).await;
            return;
        }
        let Some(frame) = Frame::decode(buf) else { return };
        match frame {
            Frame::Hello { version } => {
                if version != proto::VERSION {
                    log::debug!("{src}: unsupported version {version}");
                    return;
                }
                if !self.allow_short_hello && buf.len() < proto::HELLO_MIN_LEN {
                    log::debug!("{src}: short hello ({} bytes) dropped", buf.len());
                    return;
                }
                if !self.state.lock().await.admit_ctrl(src.ip()) {
                    return;
                }
                let nonce = challenge_cookie(&self.challenge_key, src, self.current_bucket());
                self.send(&Frame::Challenge { nonce, addr: src }, src).await;
            }
            Frame::Register { role, pubkey, nonce, sig } => {
                // Verify stateless challenge cookie and Ed25519 signature BEFORE locking state.
                if !verify_cookie(&self.challenge_key, src, self.current_bucket(), &nonce) {
                    log::debug!("{src}: stale or invalid challenge");
                    return;
                }
                if !self.state.lock().await.admit_ctrl(src.ip()) {
                    return;
                }
                if !verify(&pubkey, &proto::register_message(role, &nonce), &sig) {
                    log::warn!("{src}: bad registration signature");
                    return;
                }
                let reply = {
                    let mut st = self.state.lock().await;
                    // One session per address: a client that re-registers replaces itself.
                    let stale: Vec<Token> = st.sessions.iter().filter(|(_, s)| s.addr == src).map(|(t, _)| *t).collect();
                    for t in stale {
                        st.drop_session(&t);
                    }
                    if st.sessions.len() >= MAX_SESSIONS || st.sessions_from(src.ip()) >= MAX_SESSIONS_PER_IP {
                        log::warn!("{src}: session limit reached");
                        return;
                    }
                    let token: Token = rand::random();
                    let device = device_id_of(&pubkey);
                    if role == Role::Device {
                        if let Some(old) = st.devices.insert(device, token) {
                            st.drop_session(&old);
                        }
                    }
                    *st.ip_counts.entry(src.ip()).or_insert(0) += 1;
                    st.sessions.insert(token, Session {
                        addr: src,
                        role,
                        device,
                        last_seen: Instant::now(),
                        links: Vec::new(),
                        relayed_bytes: 0,
                    });
                    log::info!("{src}: registered {role:?} {} ({} sessions)", device_id_hex(&device), st.sessions.len());
                    Frame::Registered { token, addr: src }
                };
                self.send(&reply, src).await;
            }
            Frame::Ping { token } => {
                let ok = {
                    let mut st = self.state.lock().await;
                    match st.sessions.get_mut(&token) {
                        Some(s) if s.addr.ip() == src.ip() => {
                            s.last_seen = Instant::now();
                            if s.addr != src {
                                log::info!("{}: port moved {} -> {src}", device_id_hex(&s.device), s.addr);
                                s.addr = src;
                            }
                            true
                        }
                        Some(s) => {
                            // Cross-IP migration requires a fresh signed Register; rejecting it
                            // prevents session-limit bypass and UDP traffic reflection.
                            log::debug!("{}: ignoring cross-IP ping {} -> {src}", device_id_hex(&s.device), s.addr);
                            false
                        }
                        None => false,
                    }
                };
                if ok {
                    self.send(&Frame::Pong { token, addr: src }, src).await;
                }
            }
            Frame::Connect { token, device } => {
                let outcome = {
                    let mut st = self.state.lock().await;
                    let Some(me) = st.sessions.get(&token) else {
                        return;
                    };
                    if me.addr != src {
                        return;
                    }
                    if me.role != Role::Phone {
                        Err(proto::FAIL_BAD_ROLE)
                    } else if me.links.len() >= MAX_LINKS_PER_SESSION || st.links.len() >= MAX_LINKS {
                        Err(proto::FAIL_BUSY)
                    } else {
                        match st.devices.get(&device).copied() {
                            Some(dev_token) if st.sessions.contains_key(&dev_token) => {
                                if st.sessions[&dev_token].links.len() >= MAX_LINKS_PER_SESSION {
                                    Err(proto::FAIL_BUSY)
                                } else {
                                    let link = st.new_link_id();
                                    let dev_addr = st.sessions[&dev_token].addr;
                                    st.links.insert(link, Link { a: token, b: dev_token });
                                    st.sessions.get_mut(&token).unwrap().links.push(link);
                                    st.sessions.get_mut(&dev_token).unwrap().links.push(link);
                                    log::info!("link {link:#010x}: phone {src} <-> device {} {dev_addr}", device_id_hex(&device));
                                    Ok((link, dev_token, dev_addr))
                                }
                            }
                            _ => Err(proto::FAIL_DEVICE_OFFLINE),
                        }
                    }
                };
                match outcome {
                    Ok((link, dev_token, dev_addr)) => {
                        self.send(&Frame::Link { token, link, peer: dev_addr, peer_role: Role::Device }, src).await;
                        self.send(&Frame::Link { token: dev_token, link, peer: src, peer_role: Role::Phone }, dev_addr).await;
                    }
                    Err(reason) => self.send(&Frame::ConnectFail { token, reason }, src).await,
                }
            }
            Frame::Close { token, link } => {
                let notify = {
                    let mut st = self.state.lock().await;
                    let Some(me) = st.sessions.get(&token) else { return };
                    if me.addr != src {
                        return;
                    }
                    match st.links.remove(&link) {
                        Some(l) if l.a == token || l.b == token => {
                            let other = if l.a == token { l.b } else { l.a };
                            for t in [token, other] {
                                if let Some(s) = st.sessions.get_mut(&t) {
                                    s.links.retain(|x| *x != link);
                                }
                            }
                            st.sessions.get(&other).map(|s| (other, s.addr))
                        }
                        Some(l) => {
                            st.links.insert(link, l);
                            None
                        }
                        None => None,
                    }
                };
                if let Some((other, addr)) = notify {
                    self.send(&Frame::Close { token: other, link }, addr).await;
                }
            }
            _ => {}
        }
    }

    /// DATA: swap the sender's token for the receiver's and pass the frame on untouched.
    async fn forward(&self, buf: &mut [u8], src: SocketAddr) {
        let Some((token, link, _)) = proto::data_header(buf) else { return };
        let dest = {
            let mut st = self.state.lock().await;
            let Some(l) = st.links.get(&link) else { return };
            let other = if l.a == token {
                l.b
            } else if l.b == token {
                l.a
            } else {
                return;
            };
            let Some(me) = st.sessions.get_mut(&token) else { return };
            if me.addr != src {
                return;
            }
            // Traffic is proof of life too: a lost PING must not expire a session that is
            // carrying a call.
            me.last_seen = Instant::now();
            me.relayed_bytes += buf.len() as u64;
            let Some(peer) = st.sessions.get(&other) else { return };
            (other, peer.addr)
        };
        buf[proto::DATA_TOKEN_OFFSET..proto::DATA_TOKEN_OFFSET + 16].copy_from_slice(&dest.0);
        if let Err(e) = self.sock.send_to(buf, dest.1).await {
            log::debug!("forward to {}: {e}", dest.1);
        }
    }

    async fn sweep(&self) {
        let mut notify = Vec::new();
        let (sessions, links) = {
            let mut st = self.state.lock().await;
            st.ctrl_limits.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(120));
            let dead: Vec<Token> = st
                .sessions
                .iter()
                .filter(|(_, s)| s.last_seen.elapsed() > SESSION_TTL)
                .map(|(t, _)| *t)
                .collect();
            for t in dead {
                if let Some(s) = st.sessions.get(&t) {
                    log::info!("{}: session expired ({} relayed bytes)", device_id_hex(&s.device), s.relayed_bytes);
                }
                for (link, other) in st.drop_session(&t) {
                    if let Some(o) = st.sessions.get(&other) {
                        notify.push((link, other, o.addr));
                    }
                }
            }
            (st.sessions.len(), st.links.len())
        };
        for (link, token, addr) in notify {
            self.send(&Frame::Close { token, link }, addr).await;
        }
        log::debug!("{sessions} sessions, {links} links");
    }
}

impl Relay {
    pub fn new(sock: UdpSocket) -> Arc<Self> {
        let secret: [u8; 32] = rand::random();
        let allow_short_hello = std::env::var("OPENU60_RELAY_ALLOW_SHORT_HELLO").as_deref() == Ok("1");
        Arc::new(Relay {
            sock,
            started: Instant::now(),
            challenge_key: hmac::Key::new(hmac::HMAC_SHA256, &secret),
            allow_short_hello,
            state: Mutex::new(State::default()),
        })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.sock.local_addr()
    }

    /// Serves until the future is dropped.
    pub async fn serve(self: Arc<Self>) {
        let _sweeper = {
            let relay = Arc::clone(&self);
            AbortOnDrop(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    relay.sweep().await;
                }
            }))
        };
        let mut buf = vec![0u8; 2048];
        loop {
            match self.sock.recv_from(&mut buf).await {
                Ok((n, src)) => self.handle(&mut buf[..n], src).await,
                Err(e) => {
                    log::debug!("recv: {e}");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stateless_challenge_cookie_binds_addr_and_bucket() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &[7u8; 32]);
        let a: SocketAddr = "203.0.113.1:5000".parse().unwrap();
        let b: SocketAddr = "203.0.113.2:5000".parse().unwrap();
        let c: SocketAddr = "203.0.113.1:5001".parse().unwrap();

        let nonce = challenge_cookie(&key, a, 10);
        assert!(verify_cookie(&key, a, 10, &nonce));
        assert!(verify_cookie(&key, a, 11, &nonce));
        assert!(!verify_cookie(&key, a, 12, &nonce));
        assert!(!verify_cookie(&key, b, 10, &nonce));
        assert!(!verify_cookie(&key, c, 10, &nonce));
    }

    #[test]
    fn hello_frame_is_padded_against_amplification() {
        let encoded = Frame::Hello { version: proto::VERSION }.encode();
        assert!(encoded.len() >= proto::HELLO_MIN_LEN);
        assert_eq!(Frame::decode(&encoded), Some(Frame::Hello { version: proto::VERSION }));
    }

    #[test]
    fn ip_counts_track_drop_session_accurately() {
        let mut st = State::default();
        let ip: IpAddr = "198.51.100.10".parse().unwrap();
        let tok: Token = [1u8; 16];
        *st.ip_counts.entry(ip).or_insert(0) += 1;
        st.sessions.insert(tok, Session {
            addr: SocketAddr::new(ip, 1234),
            role: Role::Phone,
            device: [2u8; 8],
            last_seen: Instant::now(),
            links: Vec::new(),
            relayed_bytes: 0,
        });
        assert_eq!(st.sessions_from(ip), 1);
        st.drop_session(&tok);
        assert_eq!(st.sessions_from(ip), 0);
    }
}
