use std::hint::black_box;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rand::RngCore;
use sha2::{Digest, Sha256};

/// Simple bearer-token auth with per-process salted password digest,
/// CSPRNG session tokens, constant-time comparisons, and login throttling.
pub struct AuthState {
    /// Random per-process salt for in-memory password hashing.
    salt: [u8; 16],
    /// SHA256(salt || password) — stored so we can verify login attempts.
    password_hash: Mutex<Option<[u8; 32]>>,
    /// Active bearer tokens mapped to expiry timestamps.
    tokens: Mutex<Vec<Token>>,
    /// Sliding-window failed login timestamps shared across HTTP listeners.
    login_failures: Mutex<Vec<Instant>>,
    /// Token for programs on the router itself (the touchscreen UI). Random per start,
    /// written to a root-only file in tmpfs and accepted only from loopback.
    local_token: String,
}

/// Where the local token is published for on-device clients.
pub const LOCAL_TOKEN_FILE: &str = "/tmp/openu60-local.token";

const TOKEN_TTL_SECS: u64 = 3600; // 1 hour
const MAX_TOKENS: usize = 64;
const LOGIN_MAX_FAILURES: usize = 10;
const LOGIN_WINDOW_SECS: u64 = 15 * 60;

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    rand::thread_rng().fill_bytes(&mut buf);
    buf
}

fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= black_box(x ^ y);
    }
    black_box(diff) == 0
}

fn hash_password(salt: &[u8; 16], password: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(salt);
    hasher.update(password.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

struct Token {
    value: String,
    expires: u64,
}

impl AuthState {
    pub fn new() -> Self {
        Self {
            salt: random_bytes::<16>(),
            password_hash: Mutex::new(None),
            tokens: Mutex::new(Vec::new()),
            login_failures: Mutex::new(Vec::new()),
            local_token: random_hex(24),
        }
    }

    /// Publishes the local token (mode 0600). Called once at startup.
    pub fn publish_local_token(&self) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::remove_file(LOCAL_TOKEN_FILE);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(LOCAL_TOKEN_FILE)
        {
            let _ = f.write_all(self.local_token.as_bytes());
        }
    }

    pub fn is_local_token(&self, token: &str) -> bool {
        !token.is_empty() && ct_eq(token.as_bytes(), self.local_token.as_bytes())
    }

    /// Set the admin password (called once at startup from env or config).
    pub fn set_password(&self, password: &str) {
        if password.is_empty() {
            return;
        }
        let hash = hash_password(&self.salt, password);
        *self.password_hash.lock().unwrap_or_else(|e| e.into_inner()) = Some(hash);
    }

    /// Check if a password has been configured.
    pub fn has_password(&self) -> bool {
        self.password_hash.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// Returns true if recent failed login attempts exceed the throttle limit.
    pub fn is_login_throttled(&self) -> bool {
        let mut fails = self.login_failures.lock().unwrap_or_else(|e| e.into_inner());
        fails.retain(|t| t.elapsed().as_secs() < LOGIN_WINDOW_SECS);
        fails.len() >= LOGIN_MAX_FAILURES
    }

    /// Record a failed login attempt for sliding-window throttling.
    pub fn record_login_failure(&self) {
        let mut fails = self.login_failures.lock().unwrap_or_else(|e| e.into_inner());
        fails.retain(|t| t.elapsed().as_secs() < LOGIN_WINDOW_SECS);
        if fails.len() < LOGIN_MAX_FAILURES * 2 {
            fails.push(Instant::now());
        }
    }

    /// Attempt login with plaintext password. Returns a CSPRNG bearer token on success.
    pub fn login(&self, password: &str) -> Option<String> {
        let candidate = hash_password(&self.salt, password);
        let stored = self.password_hash.lock().unwrap_or_else(|e| e.into_inner());
        let expected = (*stored)?;
        if !ct_eq(&candidate, &expected) {
            return None;
        }
        drop(stored);

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let token = random_hex(32);

        let mut tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        // Prune expired and enforce an upper bound on active sessions.
        tokens.retain(|t| t.expires > now);
        while tokens.len() >= MAX_TOKENS {
            tokens.remove(0);
        }
        tokens.push(Token {
            value: token.clone(),
            expires: now + TOKEN_TTL_SECS,
        });
        Some(token)
    }

    /// Validate a bearer token in constant time across active sessions.
    pub fn validate(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        let mut matched = false;
        for t in tokens.iter() {
            if t.expires > now && ct_eq(t.value.as_bytes(), token.as_bytes()) {
                matched = true;
            }
        }
        matched
    }
}

mod hex {
    pub fn encode(bytes: impl AsRef<[u8]>) -> String {
        bytes
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_issues_unique_random_tokens_and_validates() {
        let auth = AuthState::new();
        assert!(!auth.has_password());
        assert!(auth.login("secret").is_none());

        auth.set_password("");
        assert!(!auth.has_password());

        auth.set_password("correct-horse-battery");
        assert!(auth.has_password());
        assert!(auth.login("wrong").is_none());

        let t1 = auth.login("correct-horse-battery").unwrap();
        let t2 = auth.login("correct-horse-battery").unwrap();
        assert_eq!(t1.len(), 64);
        assert_ne!(t1, t2, "tokens generated in the same second must differ");
        assert!(auth.validate(&t1));
        assert!(auth.validate(&t2));
        assert!(!auth.validate(""));
        assert!(!auth.validate("deadbeef"));
    }

    #[test]
    fn active_tokens_are_bounded() {
        let auth = AuthState::new();
        auth.set_password("pw");
        let first = auth.login("pw").unwrap();
        let mut last = String::new();
        for _ in 0..MAX_TOKENS {
            last = auth.login("pw").unwrap();
        }
        assert!(!auth.validate(&first), "oldest token should be evicted");
        assert!(auth.validate(&last));
    }

    #[test]
    fn login_throttle_triggers_after_max_failures() {
        let auth = AuthState::new();
        for _ in 0..LOGIN_MAX_FAILURES {
            assert!(!auth.is_login_throttled());
            auth.record_login_failure();
        }
        assert!(auth.is_login_throttled());
    }
}
