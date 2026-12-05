//! HTTP through the MMS PDN: the firmware ships curl, which binds to an interface and
//! talks to the carrier proxy without any routing changes on the box.

use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use super::bearer::{Link, Profile};

/// Hard ceiling on downloaded MMS payload size (10 MiB) to protect `/tmp` tmpfs.
const MAX_DOWNLOAD_BYTES: &str = "10485760";
const MAX_URL_LEN: usize = 2048;

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Validates an untrusted MMS `Content-Location` / MMSC URL before passing it to `curl`.
/// Rejects non-HTTP(S) schemes (e.g. `file://`, `gopher://`), leading `-` option injection,
/// control characters, whitespace, and missing hostnames.
pub(crate) fn validate_url(url: &str) -> Result<(), String> {
    if url.is_empty() || url.len() > MAX_URL_LEN {
        return Err("invalid MMS URL length".into());
    }
    if url.starts_with('-') {
        return Err("invalid MMS URL".into());
    }
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("MMS URL contains control characters or whitespace".into());
    }
    let lower = url.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("http://") {
        r
    } else if let Some(r) = lower.strip_prefix("https://") {
        r
    } else {
        return Err("MMS URL must use http or https".into());
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() || host.starts_with('@') || host.starts_with(':') {
        return Err("MMS URL missing host".into());
    }
    Ok(())
}

fn validate_proxy(proxy: &str) -> Result<(), String> {
    if proxy.is_empty() {
        return Ok(());
    }
    if proxy.len() > 256
        || proxy.starts_with('-')
        || proxy
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'/' | b'?' | b'#' | b'@'))
    {
        return Err("invalid MMS proxy".into());
    }
    Ok(())
}

fn write_private_file(path: &str, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("write body: {e}"))?;
    f.write_all(data).map_err(|e| format!("write body: {e}"))
}

fn run(p: &Profile, link: &Link, url: &str, post: Option<&[u8]>) -> Result<Reply, String> {
    validate_url(url)?;
    validate_proxy(&p.proxy)?;
    let seq = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let out_path = format!("/tmp/openu60-mms-{pid}-{seq}.out");
    let in_path = format!("/tmp/openu60-mms-{pid}-{seq}.in");
    let mut cmd = Command::new("curl");
    cmd.args([
        "-s",
        "-S",
        "-m",
        "90",
        "--proto",
        "=http,https",
        "--proto-redir",
        "=http,https",
        "--max-filesize",
        MAX_DOWNLOAD_BYTES,
        "--interface",
        &link.device,
        "-o",
        &out_path,
        "-w",
        "%{http_code}",
        "-H",
        "Accept: application/vnd.wap.mms-message, */*",
        "-H",
        "User-Agent: OpenU60/1.0",
        "-H",
        "Accept-Language: en",
        "--http1.1",
    ]);
    if !p.proxy.is_empty() {
        cmd.args(["-x", &format!("http://{}", p.proxy)]);
    }
    if let Some(body) = post {
        write_private_file(&in_path, body)?;
        cmd.args([
            "-X",
            "POST",
            "-H",
            "Content-Type: application/vnd.wap.mms-message",
            "--data-binary",
            &format!("@{in_path}"),
        ]);
    }
    cmd.arg("--");
    cmd.arg(url);
    let result = cmd.output();
    let _ = std::fs::remove_file(&in_path);
    let output = result.map_err(|e| format!("curl: {e}"))?;
    let code = String::from_utf8_lossy(&output.stdout).trim().parse::<u16>().unwrap_or(0);
    let body = std::fs::read(&out_path).unwrap_or_default();
    let _ = std::fs::remove_file(&out_path);
    if code == 0 {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let out = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Err(format!("no HTTP reply (exit {:?}; stderr: {err}; stdout: {out})", output.status.code()));
    }
    Ok(Reply { status: code, body })
}

pub fn get(p: &Profile, link: &Link, url: &str) -> Result<Reply, String> {
    run(p, link, url, None)
}

pub fn post(p: &Profile, link: &Link, url: &str, body: &[u8]) -> Result<Reply, String> {
    run(p, link, url, Some(body))
}

#[cfg(test)]
mod tests {
    use super::{validate_proxy, validate_url};

    #[test]
    fn accepts_normal_mmsc_urls() {
        assert!(validate_url("http://mmsc.carrier.example/mms/12345").is_ok());
        assert!(validate_url("https://mmsc.example.com:8080/get?id=abc&x=1").is_ok());
        assert!(validate_url("HTTP://10.0.0.172/mms/x").is_ok());
    }

    #[test]
    fn rejects_non_http_and_option_injection_urls() {
        for bad in [
            "",
            "-o/tmp/pwn",
            "--config=/etc/passwd",
            "file:///data/local/tmp/start_zte_agent.sh",
            "gopher://127.0.0.1:9090/",
            "ftp://example.com/a",
            "http://",
            "http:///path",
            "http://mmsc.example/a\nb",
            "http://mmsc.example/a b",
            "https://:80/a",
        ] {
            assert!(validate_url(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn validates_proxy_values() {
        assert!(validate_proxy("").is_ok());
        assert!(validate_proxy("10.0.0.172:80").is_ok());
        assert!(validate_proxy("-K/etc/passwd").is_err());
        assert!(validate_proxy("10.0.0.172:80\nfoo").is_err());
        assert!(validate_proxy("user@10.0.0.172:80").is_err());
    }
}
