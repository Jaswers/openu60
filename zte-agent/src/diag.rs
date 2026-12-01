//! Qualcomm DIAG client over the firmware's own `diag_socket_log` bridge.
//!
//! QPST reads and writes NV items and EFS files through the DIAG port that only the USB
//! factory composition exposes. On the router itself the same protocol is reachable without
//! USB: `diag_socket_log -a <ip> -p <port>` switches the diag router to socket mode and
//! connects out to a TCP listener, carrying HDLC-framed DIAG packets. We listen on loopback,
//! start it, talk, then `diag_socket_log -k` puts diag back the way it was.
//!
//! Verified on a U60 Pro (MPSS.DE.7.0) on 2026-11-17: version query, NV_READ of item 5280 and
//! EFS2 GET of /nv/item_files/modem/mmode/sms_only. The write commands (NV_WRITE, EFS2 PUT)
//! follow the same documented layouts but are only checked by reading back after the write.
//!
//! EFS2 PUT has no mode field (the modem always uses 0777): the request is
//! `data_length u32 | flags u32 | sequence u16 | data | path\0`. An earlier version sent a
//! mode after the flags, which made the modem read an empty path and answer errno 22.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One DIAG session at a time: the diag router has a single socket client.
static LOCK: Mutex<()> = Mutex::new(());

const NV_READ: u8 = 0x26;
const NV_WRITE: u8 = 0x27;
const SPC: u8 = 0x41;
const BAD_SECURITY_MODE: u8 = 0x42;
const SUBSYS: u8 = 0x4B;
const SUBSYS_FS: u8 = 0x13;
const EFS2_PUT: u16 = 38;
const EFS2_GET: u16 = 39;
const EFS2_SYNC_NO_WAIT: u16 = 48;
const EFS2_SYNC_GET_STATUS: u16 = 49;
/// EFS2's own O_CREAT (same value as Linux).
const EFS_O_CREAT: u32 = 0o100;
/// `sync_status` of EFS2_SYNC_GET_STATUS once the file system is on flash.
const EFS_SYNC_COMPLETE: u8 = 1;
/// NV item payloads are always 128 bytes on the wire.
pub const NV_DATA_LEN: usize = 128;

pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= b as u16;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0x8408 } else { crc >> 1 };
        }
    }
    !crc
}

pub fn hdlc_encode(payload: &[u8]) -> Vec<u8> {
    let mut raw = payload.to_vec();
    raw.extend_from_slice(&crc16(payload).to_le_bytes());
    let mut out = Vec::with_capacity(raw.len() + 4);
    for b in raw {
        if b == 0x7D || b == 0x7E {
            out.push(0x7D);
            out.push(b ^ 0x20);
        } else {
            out.push(b);
        }
    }
    out.push(0x7E);
    out
}

/// One frame without its 0x7E terminator; None when the CRC does not match.
pub fn hdlc_decode(frame: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(frame.len());
    let mut esc = false;
    for &b in frame {
        if esc {
            out.push(b ^ 0x20);
            esc = false;
        } else if b == 0x7D {
            esc = true;
        } else {
            out.push(b);
        }
    }
    if out.len() < 3 {
        return None;
    }
    let (body, crc) = out.split_at(out.len() - 2);
    (crc16(body) == u16::from_le_bytes([crc[0], crc[1]])).then(|| body.to_vec())
}

pub struct Session {
    stream: TcpStream,
    /// None in tests, which talk to a stand-in modem instead of the firmware's bridge.
    bridge: Option<Child>,
    buf: Vec<u8>,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl Session {
    /// Starts the bridge and waits for it to connect (up to 15 s).
    pub fn open() -> Result<Session, String> {
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let mut bridge = Command::new("diag_socket_log")
            .args(["-a", "127.0.0.1", "-p", &port.to_string(), "-r", "3", "-m", "2"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("diag_socket_log: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(15);
        let stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() > deadline || matches!(bridge.try_wait(), Ok(Some(_))) {
                        stop_bridge(&mut bridge);
                        return Err("diag bridge did not connect".into());
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => {
                    stop_bridge(&mut bridge);
                    return Err(format!("accept: {e}"));
                }
            }
        };
        stream.set_nonblocking(false).ok();
        stream.set_read_timeout(Some(Duration::from_millis(500))).ok();
        Ok(Session { stream, bridge: Some(bridge), buf: Vec::new(), _guard: guard })
    }

    #[cfg(test)]
    fn over(stream: TcpStream) -> Session {
        stream.set_read_timeout(Some(Duration::from_millis(500))).ok();
        Session { stream, bridge: None, buf: Vec::new(), _guard: LOCK.lock().unwrap_or_else(|e| e.into_inner()) }
    }

    /// Sends one request and returns the first reply that starts with `want` (other traffic,
    /// such as log packets, is skipped). 4 s timeout.
    pub fn request(&mut self, payload: &[u8], want: &[u8]) -> Result<Vec<u8>, String> {
        self.stream.write_all(&hdlc_encode(payload)).map_err(|e| format!("send: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut chunk = [0u8; 8192];
        loop {
            while let Some(pos) = self.buf.iter().position(|&b| b == 0x7E) {
                let frame: Vec<u8> = self.buf.drain(..=pos).collect();
                if let Some(p) = hdlc_decode(&frame[..frame.len() - 1]) {
                    if p.starts_with(want) {
                        return Ok(p);
                    }
                    // Error replies echo the request after their own code.
                    if matches!(p.first(), Some(0x13..=0x15) | Some(&BAD_SECURITY_MODE))
                        && p.get(1..1 + want.len()) == Some(want)
                    {
                        return Ok(p);
                    }
                }
            }
            if Instant::now() > deadline {
                return Err("no reply".into());
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err("bridge closed".into()),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(e) => return Err(format!("read: {e}")),
            }
        }
    }

    /// NV item contents (128 bytes) and the NV status (0 = done, 5 = never written).
    pub fn nv_read(&mut self, item: u16) -> Result<(u16, Vec<u8>), String> {
        let mut req = vec![NV_READ];
        req.extend_from_slice(&item.to_le_bytes());
        req.extend_from_slice(&[0u8; NV_DATA_LEN + 2]);
        let r = self.request(&req, &[NV_READ])?;
        if r[0] != NV_READ || r.len() < 3 + NV_DATA_LEN + 2 {
            return Err(format!("nv read rejected (0x{:02x})", r[0]));
        }
        let status = u16::from_le_bytes([r[3 + NV_DATA_LEN], r[4 + NV_DATA_LEN]]);
        Ok((status, r[3..3 + NV_DATA_LEN].to_vec()))
    }

    /// Writes all 128 bytes of an NV item. Sends the default SPC once if the modem asks.
    pub fn nv_write(&mut self, item: u16, data: &[u8]) -> Result<(), String> {
        if data.len() != NV_DATA_LEN {
            return Err("nv data must be 128 bytes".into());
        }
        let mut req = vec![NV_WRITE];
        req.extend_from_slice(&item.to_le_bytes());
        req.extend_from_slice(data);
        req.extend_from_slice(&[0, 0]);
        let mut r = self.request(&req, &[NV_WRITE])?;
        if r[0] == BAD_SECURITY_MODE {
            self.send_spc()?;
            r = self.request(&req, &[NV_WRITE])?;
        }
        if r[0] != NV_WRITE || r.len() < 3 + NV_DATA_LEN + 2 {
            return Err(format!("nv write rejected (0x{:02x})", r[0]));
        }
        match u16::from_le_bytes([r[3 + NV_DATA_LEN], r[4 + NV_DATA_LEN]]) {
            0 => Ok(()),
            s => Err(format!("nv write status {s}")),
        }
    }

    /// The default service code, which the modem wants before some writes.
    fn send_spc(&mut self) -> Result<(), String> {
        let mut spc = vec![SPC];
        spc.extend_from_slice(b"000000");
        let s = self.request(&spc, &[SPC])?;
        if s.first() != Some(&SPC) || s.get(1) != Some(&1) {
            return Err("modem refused the service code".into());
        }
        Ok(())
    }

    /// One EFS2 command (`req` is the whole packet). Sends the default SPC once if the modem
    /// asks for it, as EFS writes do on a locked modem.
    fn efs(&mut self, req: &[u8]) -> Result<Vec<u8>, String> {
        let head = &req[..4];
        let mut r = self.request(req, head)?;
        if r[0] == BAD_SECURITY_MODE {
            self.send_spc()?;
            r = self.request(req, head)?;
        }
        if !r.starts_with(head) {
            return Err(format!("efs command rejected (0x{:02x})", r[0]));
        }
        Ok(r)
    }

    /// An EFS item file of exactly `len` bytes. Err("ENOENT") when it does not exist.
    pub fn efs_get(&mut self, path: &str, len: u32) -> Result<Vec<u8>, String> {
        let r = self.efs(&efs_get_request(path, len, 1))?;
        if r.len() < 14 {
            return Err("short efs reply".into());
        }
        let n = i32::from_le_bytes(r[4..8].try_into().unwrap());
        let errno = i32::from_le_bytes(r[8..12].try_into().unwrap());
        match (n, errno) {
            (_, 2) => Err("ENOENT".into()),
            (n, 0) if n >= 0 && r.len() >= 14 + n as usize => Ok(r[14..14 + n as usize].to_vec()),
            (_, e) => Err(format!("efs get errno {e}")),
        }
    }

    /// Replaces an EFS item file.
    pub fn efs_put(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        const SEQ: u16 = 2;
        let r = self.efs(&efs_put_request(path, data, SEQ))?;
        if r.len() < 10 {
            return Err("short efs reply".into());
        }
        // The reply echoes our sequence number. A different one means the modem read the
        // request with another layout, so its "errno 0" would not be about our file.
        let seq = u16::from_le_bytes([r[4], r[5]]);
        match i32::from_le_bytes(r[6..10].try_into().unwrap()) {
            0 if seq == SEQ => Ok(()),
            0 => Err(format!("efs put answered out of step (sequence {seq})")),
            e => Err(format!("efs put errno {e}")),
        }
    }

    /// Asks the modem to flush EFS to flash and waits (up to 10 s) until it says it has.
    /// Without this a write can still be in RAM when the router reboots.
    pub fn efs_sync(&mut self) -> Result<(), String> {
        let r = self.efs(&efs_sync_request(3))?;
        if r.len() < 14 {
            return Err("short efs sync reply".into());
        }
        let token = u32::from_le_bytes(r[6..10].try_into().unwrap());
        match i32::from_le_bytes(r[10..14].try_into().unwrap()) {
            0 => {}
            e => return Err(format!("efs sync errno {e}")),
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let r = self.efs(&efs_sync_status_request(token, 4))?;
            if r.len() < 11 {
                return Err("short efs sync status reply".into());
            }
            match (r[6], i32::from_le_bytes(r[7..11].try_into().unwrap())) {
                (EFS_SYNC_COMPLETE, 0) => return Ok(()),
                (_, 0) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(300)),
                (_, 0) => return Err("efs sync still pending after 10 s".into()),
                (_, e) => return Err(format!("efs sync status errno {e}")),
            }
        }
    }
}

fn efs_header(cmd: u16) -> Vec<u8> {
    let mut req = vec![SUBSYS, SUBSYS_FS];
    req.extend_from_slice(&cmd.to_le_bytes());
    req
}

/// EFS2 GET: `data_length u32 | path_length u32 | sequence u16 | path\0`.
pub fn efs_get_request(path: &str, len: u32, seq: u16) -> Vec<u8> {
    let p = c_path(path);
    let mut req = efs_header(EFS2_GET);
    req.extend_from_slice(&len.to_le_bytes());
    req.extend_from_slice(&(p.len() as u32).to_le_bytes());
    req.extend_from_slice(&seq.to_le_bytes());
    req.extend_from_slice(&p);
    req
}

/// EFS2 PUT: `data_length u32 | flags u32 | sequence u16 | data | path\0`. There is no mode
/// field; the modem creates item files with 0777 itself.
pub fn efs_put_request(path: &str, data: &[u8], seq: u16) -> Vec<u8> {
    let mut req = efs_header(EFS2_PUT);
    req.extend_from_slice(&(data.len() as u32).to_le_bytes());
    req.extend_from_slice(&EFS_O_CREAT.to_le_bytes());
    req.extend_from_slice(&seq.to_le_bytes());
    req.extend_from_slice(data);
    req.extend_from_slice(&c_path(path));
    req
}

/// EFS2 SYNC_NO_WAIT on the root file system: `sequence u16 | path\0`.
pub fn efs_sync_request(seq: u16) -> Vec<u8> {
    let mut req = efs_header(EFS2_SYNC_NO_WAIT);
    req.extend_from_slice(&seq.to_le_bytes());
    req.extend_from_slice(&c_path("/"));
    req
}

/// EFS2 SYNC_GET_STATUS: `sequence u16 | token u32 | path\0`.
pub fn efs_sync_status_request(token: u32, seq: u16) -> Vec<u8> {
    let mut req = efs_header(EFS2_SYNC_GET_STATUS);
    req.extend_from_slice(&seq.to_le_bytes());
    req.extend_from_slice(&token.to_le_bytes());
    req.extend_from_slice(&c_path("/"));
    req
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        if let Some(bridge) = self.bridge.as_mut() {
            stop_bridge(bridge);
        }
    }
}

fn c_path(path: &str) -> Vec<u8> {
    let mut p = path.as_bytes().to_vec();
    p.push(0);
    p
}

/// `diag_socket_log -k` hands diag back to its previous mode; then reap our child.
fn stop_bridge(child: &mut Child) {
    let _ = Command::new("diag_socket_log")
        .arg("-k")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    for _ in 0..20 {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdlc_round_trips_escaped_bytes() {
        let payload = [0x26, 0x7E, 0x7D, 0x00, 0x14];
        let enc = hdlc_encode(&payload);
        assert_eq!(*enc.last().unwrap(), 0x7E);
        assert!(!enc[..enc.len() - 1].contains(&0x7E));
        assert_eq!(hdlc_decode(&enc[..enc.len() - 1]).unwrap(), payload);
    }

    #[test]
    fn crc_matches_the_frame_seen_from_the_modem() {
        // Version query: 0x00 encodes to 00 78 F0 7E (QPST/libqcdm reference).
        assert_eq!(hdlc_encode(&[0x00]), vec![0x00, 0x78, 0xF0, 0x7E]);
    }

    #[test]
    fn efs_put_has_no_mode_field() {
        // 4B 13 26 00 | length 1 | O_CREAT | sequence 2 | the byte | path and its NUL.
        let req = efs_put_request("/nv/item_files/modem/mmode/sms_only", &[0x00], 2);
        let mut want = vec![0x4B, 0x13, 38, 0, 1, 0, 0, 0, 0x40, 0, 0, 0, 2, 0, 0x00];
        want.extend_from_slice(b"/nv/item_files/modem/mmode/sms_only\0");
        assert_eq!(req, want);
        // What the modem reads: data at offset 14, then the path straight after it.
        let len = u32::from_le_bytes(req[4..8].try_into().unwrap()) as usize;
        assert_eq!(&req[14 + len..14 + len + 4], b"/nv/");
        assert_eq!(*req.last().unwrap(), 0);
    }

    #[test]
    fn efs_get_layout_is_the_one_verified_on_the_router() {
        let req = efs_get_request("/a", 1, 1);
        assert_eq!(req, vec![0x4B, 0x13, 39, 0, 1, 0, 0, 0, 3, 0, 0, 0, 1, 0, b'/', b'a', 0]);
    }

    #[test]
    fn efs_sync_layouts() {
        assert_eq!(efs_sync_request(3), vec![0x4B, 0x13, 48, 0, 3, 0, b'/', 0]);
        assert_eq!(
            efs_sync_status_request(0x0102_0304, 4),
            vec![0x4B, 0x13, 49, 0, 4, 0, 4, 3, 2, 1, b'/', 0]
        );
    }

    /// A stand-in modem that parses requests the way the EFS2 DIAG packet definitions say:
    /// PUT is `data_length u32 | flags u32 | sequence u16 | data | path`, and EFS writes are
    /// refused with 0x42 until the service code has been sent.
    struct FakeModem {
        files: std::collections::HashMap<String, Vec<u8>>,
        unlocked: bool,
        spc_seen: u32,
        sync_polls: u32,
    }

    fn cstr(b: &[u8]) -> String {
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        String::from_utf8_lossy(&b[..end]).into_owned()
    }

    impl FakeModem {
        fn answer(&mut self, req: &[u8]) -> Vec<u8> {
            let u32at = |o: usize| u32::from_le_bytes(req[o..o + 4].try_into().unwrap());
            if req[0] == SPC {
                self.spc_seen += 1;
                self.unlocked = &req[1..7] == b"000000";
                return vec![SPC, self.unlocked as u8];
            }
            assert_eq!(&req[..2], &[SUBSYS, SUBSYS_FS]);
            let mut rsp = req[..4].to_vec();
            match u16::from_le_bytes([req[2], req[3]]) {
                EFS2_GET => {
                    let found = self.files.get(&cstr(&req[14..]));
                    let n = found.map_or(-1i32, |d| d.len() as i32);
                    rsp.extend_from_slice(&n.to_le_bytes());
                    rsp.extend_from_slice(&(if found.is_some() { 0i32 } else { 2 }).to_le_bytes());
                    rsp.extend_from_slice(&req[12..14]);
                    rsp.extend_from_slice(found.map_or(&[][..], |d| d));
                }
                EFS2_PUT => {
                    if !self.unlocked {
                        let mut refused = vec![BAD_SECURITY_MODE];
                        refused.extend_from_slice(req);
                        return refused;
                    }
                    let len = u32at(4) as usize;
                    let path = cstr(&req[14 + len..]);
                    let errno: i32 = if path.is_empty() { 22 } else { 0 };
                    if errno == 0 {
                        self.files.insert(path, req[14..14 + len].to_vec());
                    }
                    rsp.extend_from_slice(&req[12..14]);
                    rsp.extend_from_slice(&errno.to_le_bytes());
                }
                EFS2_SYNC_NO_WAIT => {
                    rsp.extend_from_slice(&req[4..6]);
                    rsp.extend_from_slice(&7u32.to_le_bytes());
                    rsp.extend_from_slice(&0i32.to_le_bytes());
                }
                EFS2_SYNC_GET_STATUS => {
                    assert_eq!(u32at(6), 7, "the token from SYNC_NO_WAIT comes back");
                    self.sync_polls += 1;
                    rsp.extend_from_slice(&req[4..6]);
                    rsp.push(if self.sync_polls >= 2 { EFS_SYNC_COMPLETE } else { 0 });
                    rsp.extend_from_slice(&0i32.to_le_bytes());
                }
                other => panic!("unexpected efs command {other}"),
            }
            rsp
        }
    }

    /// Runs `modem` behind a loopback socket and returns a session connected to it.
    fn fake_session(mut modem: FakeModem) -> (Session, std::thread::JoinHandle<FakeModem>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
            loop {
                match sock.read(&mut chunk) {
                    Ok(0) | Err(_) => return modem,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
                while let Some(pos) = buf.iter().position(|&b| b == 0x7E) {
                    let frame: Vec<u8> = buf.drain(..=pos).collect();
                    let req = hdlc_decode(&frame[..frame.len() - 1]).expect("valid frame");
                    sock.write_all(&hdlc_encode(&modem.answer(&req))).unwrap();
                }
            }
        });
        (Session::over(TcpStream::connect(addr).unwrap()), handle)
    }

    const SMS_ONLY: &str = "/nv/item_files/modem/mmode/sms_only";

    fn locked_modem() -> FakeModem {
        let mut files = std::collections::HashMap::new();
        files.insert(SMS_ONLY.to_string(), vec![0x01]);
        FakeModem { files, unlocked: false, spc_seen: 0, sync_polls: 0 }
    }

    #[test]
    fn put_reaches_the_file_sends_the_service_code_once_and_syncs() {
        let (mut s, modem) = fake_session(locked_modem());
        assert_eq!(s.efs_get(SMS_ONLY, 1).unwrap(), vec![0x01]);
        s.efs_put(SMS_ONLY, &[0x00]).unwrap();
        assert_eq!(s.efs_get(SMS_ONLY, 1).unwrap(), vec![0x00]);
        s.efs_sync().unwrap();
        drop(s);
        let modem = modem.join().unwrap();
        assert_eq!(modem.files[SMS_ONLY], vec![0x00]);
        assert_eq!(modem.spc_seen, 1);
        assert_eq!(modem.sync_polls, 2);
    }

    #[test]
    fn the_old_request_with_a_mode_field_is_what_gave_errno_22() {
        // The layout sent up to 0.2.7: a 0777 mode between the flags and the sequence number.
        let mut old = efs_header(EFS2_PUT);
        old.extend_from_slice(&1u32.to_le_bytes());
        old.extend_from_slice(&0o100u32.to_le_bytes());
        old.extend_from_slice(&0o777u32.to_le_bytes());
        old.extend_from_slice(&2u16.to_le_bytes());
        old.push(0x00);
        old.extend_from_slice(&c_path(SMS_ONLY));
        let mut modem = locked_modem();
        modem.unlocked = true;
        let rsp = modem.answer(&old);
        assert_eq!(i32::from_le_bytes(rsp[6..10].try_into().unwrap()), 22);
        assert_eq!(modem.files[SMS_ONLY], vec![0x01], "nothing was written");
        // The current request, same modem: accepted.
        let rsp = modem.answer(&efs_put_request(SMS_ONLY, &[0x00], 2));
        assert_eq!(i32::from_le_bytes(rsp[6..10].try_into().unwrap()), 0);
        assert_eq!(modem.files[SMS_ONLY], vec![0x00]);
    }

    #[test]
    fn corrupt_frames_are_dropped() {
        let mut enc = hdlc_encode(&[0x26, 0xA0, 0x14]);
        enc[1] ^= 1;
        assert!(hdlc_decode(&enc[..enc.len() - 1]).is_none());
    }
}
