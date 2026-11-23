//! Phone drop: a small web page on the local network so a phone can swap files and text
//! with the PC by scanning a QR code, with no app or account.
//!
//! * The island's Shelf files are offered for download.
//! * Files uploaded from the phone are saved to `Downloads\Aurolo` and put on the Shelf.
//! * Text sent from the phone lands on the clipboard; recent clipboard text is offered back.
//!
//! Every request must carry the random key from the QR code. The server only runs while
//! sharing is switched on and turns itself off after a while with no requests.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;


/// Sharing turns itself off after this long without a request.
const IDLE_OFF: Duration = Duration::from_secs(15 * 60);
const MAX_UPLOAD: u64 = 4 * 1024 * 1024 * 1024;
const MAX_TEXT: usize = 1024 * 1024;
const PORTS: [u16; 4] = [47800, 47801, 47802, 0];

pub enum Received {
    File(PathBuf),
    Text(String),
    /// Status to show on the island (title, detail).
    Notice(String, String),
}

/// The PC's own Wi-Fi hotspot, for when the phone isn't on the same network.
#[derive(Clone, Default, PartialEq)]
pub enum Hotspot {
    #[default]
    Off,
    Starting,
    On { ssid: String, pass: String, ip: String },
    Failed(String),
}

#[derive(Default)]
struct Inner {
    port: u16,
    hotspot: Hotspot,
    /// Aurolo switched the hotspot on, so it switches it off again when sharing stops.
    started_hotspot: bool,
    /// Files offered to the phone (the island's Shelf).
    files: Vec<PathBuf>,
    /// Recent clipboard text offered to the phone.
    texts: Vec<String>,
    inbox: Vec<Received>,
    url: Option<String>,
    key: String,
    last_hit: Option<Instant>,
    error: Option<String>,
    phones: u32,
}

/// The one sharing session for the whole app.
pub fn share() -> &'static Arc<PhoneShare> {
    static S: std::sync::OnceLock<Arc<PhoneShare>> = std::sync::OnceLock::new();
    S.get_or_init(PhoneShare::new)
}

pub struct PhoneShare {
    inner: Mutex<Inner>,
    on: AtomicBool,
    /// bumped on every start so an old server thread knows to quit
    generation: Mutex<u64>,
}

impl PhoneShare {
    pub fn new() -> Arc<Self> {
        Arc::new(PhoneShare { inner: Mutex::new(Inner::default()), on: AtomicBool::new(false), generation: Mutex::new(0) })
    }

    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    /// Address to put in the QR code while sharing is on: the hotspot address once the
    /// hotspot is up, otherwise the PC's address on its current network.
    pub fn url(&self) -> Option<String> {
        let g = self.inner.lock();
        match &g.hotspot {
            Hotspot::On { ip, .. } if self.is_on() => Some(format!("http://{ip}:{}/?k={}", g.port, g.key)),
            _ => g.url.clone(),
        }
    }

    pub fn hotspot(&self) -> Hotspot {
        self.inner.lock().hotspot.clone()
    }

    /// Turn on Windows' Mobile Hotspot (or reuse it if it's already on) so the phone can
    /// join the PC directly.
    pub fn start_hotspot(self: &Arc<Self>) {
        {
            let mut g = self.inner.lock();
            if matches!(g.hotspot, Hotspot::Starting | Hotspot::On { .. }) {
                return;
            }
            g.hotspot = Hotspot::Starting;
        }
        let me = self.clone();
        std::thread::spawn(move || {
            let res = hotspot_on();
            let mut g = me.inner.lock();
            g.hotspot = match res {
                Ok((ssid, pass, ip, started)) => {
                    g.started_hotspot |= started;
                    crate::gfx::log(&format!("phone share: hotspot {ssid} on {ip}"));
                    Hotspot::On { ssid, pass, ip }
                }
                Err(e) => {
                    crate::gfx::log(&format!("phone share: hotspot failed: {e}"));
                    Hotspot::Failed(e)
                }
            };
        });
    }

    pub fn error(&self) -> Option<String> {
        self.inner.lock().error.clone()
    }

    /// Whether a phone has opened the page during this session.
    pub fn phone_seen(&self) -> bool {
        self.inner.lock().phones > 0
    }

    /// What the phone can take: the Shelf files and recent clipboard text.
    pub fn offer(&self, files: &[PathBuf], texts: &[String]) {
        let mut g = self.inner.lock();
        if g.files != files {
            g.files = files.to_vec();
        }
        let texts = &texts[..texts.len().min(5)];
        if g.texts != texts {
            g.texts = texts.to_vec();
        }
    }

    pub fn take_inbox(&self) -> Vec<Received> {
        std::mem::take(&mut self.inner.lock().inbox)
    }

    pub fn stop(&self) {
        self.on.store(false, Ordering::Relaxed);
        *self.generation.lock() += 1;
        let mut g = self.inner.lock();
        g.url = None;
        g.phones = 0;
        g.hotspot = Hotspot::Off;
        if std::mem::take(&mut g.started_hotspot) {
            std::thread::spawn(hotspot_off);
        }
    }

    pub fn start(self: &Arc<Self>) {
        if self.is_on() {
            return;
        }
        let my_gen = {
            let mut g = self.generation.lock();
            *g += 1;
            *g
        };
        // no network at all is fine: the hotspot can still connect the phone
        let ip = lan_ip();
        let listener = PORTS.iter().find_map(|p| TcpListener::bind(("0.0.0.0", *p)).ok());
        let Some(listener) = listener else {
            self.inner.lock().error = Some("Couldn't open a port".into());
            return;
        };
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        let _ = listener.set_nonblocking(true);
        let key = random_key();
        {
            let mut g = self.inner.lock();
            g.key = key.clone();
            g.url = ip.map(|ip| format!("http://{ip}:{port}/?k={key}"));
            g.port = port;
            g.error = None;
            g.last_hit = Some(Instant::now());
            g.phones = 0;
        }
        self.on.store(true, Ordering::Relaxed);
        crate::gfx::log(&format!("phone share on {ip:?}:{port}"));
        if crate::demo::is_demo() {
            crate::gfx::log(&format!("phone share demo link: http://{ip:?}:{port}/?k={key}"));
        }
        let me = self.clone();
        std::thread::spawn(move || {
            loop {
                if *me.generation.lock() != my_gen {
                    break;
                }
                let idle = me.inner.lock().last_hit.map(|t| t.elapsed() > IDLE_OFF).unwrap_or(true);
                if idle {
                    me.stop();
                    me.inner.lock().inbox.push(Received::Notice("Phone sharing off".into(), "Turned off after 15 min idle".into()));
                    break;
                }
                match listener.accept() {
                    Ok((s, _)) => {
                        let me = me.clone();
                        std::thread::spawn(move || {
                            let _ = s.set_nonblocking(false);
                            let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
                            if let Err(e) = me.handle(s) {
                                crate::gfx::log(&format!("phone share request failed: {e}"));
                            }
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(60)),
                }
            }
            crate::gfx::log("phone share off");
        });
    }

    fn handle(&self, stream: TcpStream) -> std::io::Result<()> {
        let mut r = BufReader::new(stream.try_clone()?);
        let mut w = stream;
        let mut line = String::new();
        r.read_line(&mut line)?;
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("/").to_string();
        let mut len: u64 = 0;
        loop {
            let mut h = String::new();
            if r.read_line(&mut h)? == 0 {
                break;
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
        let q = |name: &str| -> Option<String> {
            query.split('&').find_map(|kv| {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                (k == name).then(|| url_decode(v))
            })
        };
        let key = self.inner.lock().key.clone();
        if !self.is_on() || key.is_empty() || q("k").as_deref() != Some(key.as_str()) {
            return respond(&mut w, "403 Forbidden", "text/plain", b"This link has expired. Scan the code on the island again.");
        }
        self.inner.lock().last_hit = Some(Instant::now());

        match (method.as_str(), path) {
            ("GET", "/") => {
                let mut g = self.inner.lock();
                g.phones += 1;
                if g.phones == 1 {
                    g.inbox.push(Received::Notice("Phone connected".into(), "Ready to share".into()));
                }
                drop(g);
                respond(&mut w, "200 OK", "text/html; charset=utf-8", PAGE.as_bytes())
            }
            ("GET", "/list") => {
                let (files, clip) = {
                    let g = self.inner.lock();
                    (g.files.clone(), g.texts.clone())
                };
                let list: Vec<serde_json::Value> = files
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| p.is_file())
                    .map(|(i, p)| {
                        serde_json::json!({
                            "i": i,
                            "name": p.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
                            "size": std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
                        })
                    })
                    .collect();
                let body = serde_json::json!({ "files": list, "texts": clip }).to_string();
                respond(&mut w, "200 OK", "application/json", body.as_bytes())
            }
            ("GET", "/f") => {
                let idx: usize = q("i").and_then(|s| s.parse().ok()).unwrap_or(usize::MAX);
                let file = self.inner.lock().files.get(idx).cloned();
                let Some(p) = file.filter(|p| p.is_file()) else {
                    return respond(&mut w, "404 Not Found", "text/plain", b"That file isn't on the shelf any more.");
                };
                let mut f = std::fs::File::open(&p)?;
                let size = f.metadata()?.len();
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("file");
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {size}\r\nContent-Disposition: attachment; filename=\"{}\"; filename*=UTF-8''{}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                    mime(name),
                    name.replace(['"', '\\'], "_").chars().filter(|c| c.is_ascii() && !c.is_control()).collect::<String>(),
                    url_encode(name)
                );
                w.write_all(head.as_bytes())?;
                std::io::copy(&mut f, &mut w)?;
                Ok(())
            }
            ("POST", "/up") => {
                if len == 0 || len > MAX_UPLOAD {
                    return respond(&mut w, "413 Payload Too Large", "text/plain", b"File too large");
                }
                let name = safe_name(&q("name").unwrap_or_default());
                let Some(dir) = drop_dir() else {
                    return respond(&mut w, "500 Internal Server Error", "text/plain", b"No Downloads folder");
                };
                std::fs::create_dir_all(&dir)?;
                let dest = unique_path(&dir, &name);
                let part = dest.with_extension(format!("{}.part", dest.extension().and_then(|e| e.to_str()).unwrap_or("")));
                let ok = {
                    let mut out = std::fs::File::create(&part)?;
                    let copied = std::io::copy(&mut (&mut r).take(len), &mut out)?;
                    copied == len
                };
                if !ok {
                    let _ = std::fs::remove_file(&part);
                    return respond(&mut w, "400 Bad Request", "text/plain", b"Upload was cut off");
                }
                std::fs::rename(&part, &dest)?;
                crate::gfx::log(&format!("phone share: received {}", dest.display()));
                self.inner.lock().inbox.push(Received::File(dest));
                respond(&mut w, "200 OK", "text/plain", b"ok")
            }
            ("POST", "/text") => {
                if len as usize > MAX_TEXT {
                    return respond(&mut w, "413 Payload Too Large", "text/plain", b"Text too long");
                }
                let mut buf = vec![0u8; len as usize];
                r.read_exact(&mut buf)?;
                let text = String::from_utf8_lossy(&buf).trim().to_string();
                if !text.is_empty() {
                    self.inner.lock().inbox.push(Received::Text(text));
                }
                respond(&mut w, "200 OK", "text/plain", b"ok")
            }
            _ => respond(&mut w, "404 Not Found", "text/plain", b"Not found"),
        }
    }
}

fn respond(w: &mut TcpStream, status: &str, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        body.len()
    );
    w.write_all(head.as_bytes())?;
    w.write_all(body)?;
    w.flush()
}

/// The PC's address on the local network. Connecting a UDP socket sends nothing; it only
/// asks Windows which interface would carry traffic out.
fn lan_ip() -> Option<std::net::Ipv4Addr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    match s.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v) if !v.is_loopback() && !v.is_unspecified() => Some(v),
        _ => None,
    }
}

fn win_err(e: windows::core::Error) -> String {
    let m = e.message().to_string();
    if m.trim().is_empty() { format!("{:#x}", e.code().0) } else { m.trim().to_string() }
}

fn tethering() -> Result<windows::Networking::NetworkOperators::NetworkOperatorTetheringManager, String> {
    use windows::Networking::Connectivity::NetworkInformation;
    use windows::Networking::NetworkOperators::NetworkOperatorTetheringManager;
    let prof = NetworkInformation::GetInternetConnectionProfile().map_err(|_| "The PC needs to be online to make a hotspot".to_string())?;
    NetworkOperatorTetheringManager::CreateFromConnectionProfile(&prof).map_err(|e| format!("This PC can't make a hotspot ({})", win_err(e)))
}

/// Returns (network name, password, PC address on the hotspot, whether we switched it on).
fn hotspot_on() -> Result<(String, String, String, bool), String> {
    use windows::Networking::NetworkOperators::{TetheringOperationStatus, TetheringOperationalState};
    let mgr = tethering()?;
    let mut started = false;
    if mgr.TetheringOperationalState().map_err(win_err)? != TetheringOperationalState::On {
        let res = mgr.StartTetheringAsync().and_then(|op| op.join()).map_err(win_err)?;
        if res.Status().map_err(win_err)? != TetheringOperationStatus::Success {
            let msg = res.AdditionalErrorMessage().map(|m| m.to_string()).unwrap_or_default();
            return Err(if msg.trim().is_empty() { "Windows couldn't start the hotspot".into() } else { msg });
        }
        started = true;
    }
    let cfg = mgr.GetCurrentAccessPointConfiguration().map_err(win_err)?;
    let ssid = cfg.Ssid().map_err(win_err)?.to_string();
    let pass = cfg.Passphrase().map_err(win_err)?.to_string();
    // the hotspot adapter takes a moment to get its address
    let mut ip = None;
    for _ in 0..20 {
        ip = hotspot_ip();
        if ip.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok((ssid, pass, ip.unwrap_or_else(|| "192.168.137.1".into()), started))
}

fn hotspot_off() {
    if let Ok(mgr) = tethering() {
        let _ = mgr.StopTetheringAsync().and_then(|op| op.join());
        crate::gfx::log("phone share: hotspot off");
    }
}

/// Windows gives its hotspot the 192.168.137.x range.
fn hotspot_ip() -> Option<String> {
    use windows::Networking::Connectivity::NetworkInformation;
    use windows::Networking::HostNameType;
    let names = NetworkInformation::GetHostNames().ok()?;
    for h in names {
        if h.Type().ok()? != HostNameType::Ipv4 {
            continue;
        }
        let s = h.CanonicalName().ok()?.to_string();
        if s.starts_with("192.168.137.") {
            return Some(s);
        }
    }
    None
}

/// Text for a "join this Wi-Fi" QR code, which phone cameras offer to connect to.
pub fn wifi_qr(ssid: &str, pass: &str) -> String {
    let esc = |s: &str| s.chars().flat_map(|c| if "\\;,:\"".contains(c) { vec!['\\', c] } else { vec![c] }).collect::<String>();
    format!("WIFI:T:WPA;S:{};P:{};;", esc(ssid), esc(pass))
}

fn random_key() -> String {
    const ALPHA: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let mut out = String::new();
    for round in 0..2u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(round);
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        let mut v = h.finish();
        for _ in 0..8 {
            out.push(ALPHA[(v % ALPHA.len() as u64) as usize] as char);
            v /= ALPHA.len() as u64;
        }
    }
    out
}

pub fn drop_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Downloads").join("Aurolo"))
}

/// Keep only a plain file name: no folders, no characters Windows rejects.
fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = base
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect();
    s = s.trim().trim_matches('.').to_string();
    if s.is_empty() {
        s = "from-phone".into();
    }
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    if ["CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "LPT1", "LPT2"].contains(&stem.as_str()) {
        s = format!("_{s}");
    }
    s.chars().take(150).collect()
}

fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    (2..).map(|k| dir.join(format!("{stem} ({k}){ext}"))).find(|p| !p.exists()).unwrap()
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn mime(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        _ => "application/octet-stream",
    }
}

const PAGE: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover">
<meta name="color-scheme" content="dark">
<title>Aurolo</title>
<style>
:root{--bg:#0b0b0f;--card:#17171d;--line:#26262e;--text:#f2f2f5;--dim:#8c8c98;--accent:#3d8bff}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--text);font:16px/1.4 -apple-system,system-ui,Segoe UI,Roboto,sans-serif;padding:20px 16px 40px;max-width:560px;margin:auto}
h1{font-size:22px;margin:4px 0 2px}
.sub{color:var(--dim);font-size:14px;margin-bottom:20px}
.card{background:var(--card);border:1px solid var(--line);border-radius:18px;padding:16px;margin-bottom:14px}
h2{font-size:13px;letter-spacing:.06em;text-transform:uppercase;color:var(--dim);margin:0 0 12px}
.btn{display:flex;align-items:center;justify-content:center;width:100%;border:0;border-radius:14px;padding:14px;background:var(--accent);color:#fff;font:600 16px inherit;font-family:inherit}
.btn.ghost{background:#24242c}
input[type=file]{display:none}
.row{display:flex;align-items:center;gap:12px;padding:10px 0;border-top:1px solid var(--line)}
.row:first-child{border-top:0}
.name{flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.size{color:var(--dim);font-size:13px}
a.get{color:var(--accent);text-decoration:none;font-weight:600}
textarea{width:100%;min-height:84px;border-radius:12px;border:1px solid var(--line);background:#0f0f14;color:var(--text);font:inherit;padding:10px;margin-bottom:10px;resize:vertical}
.empty{color:var(--dim);font-size:14px}
.bar{height:6px;border-radius:3px;background:#24242c;overflow:hidden;margin-top:10px;display:none}
.bar>div{height:100%;width:0;background:var(--accent);transition:width .15s}
.status{font-size:14px;color:var(--dim);margin-top:8px;min-height:1.4em}
.txt{flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;color:#dcdce2}
button.copy{border:0;background:#24242c;color:var(--text);border-radius:10px;padding:8px 12px;font:600 14px inherit;font-family:inherit}
</style></head><body>
<h1>Aurolo</h1>
<div class="sub">Connected to your PC over Wi-Fi</div>

<div class="card">
  <h2>Send to PC</h2>
  <label class="btn" for="pick">Choose photos or files</label>
  <input id="pick" type="file" multiple>
  <div class="bar" id="bar"><div></div></div>
  <div class="status" id="status"></div>
</div>

<div class="card">
  <h2>On the PC's shelf</h2>
  <div id="files" class="empty">Loading…</div>
</div>

<div class="card">
  <h2>Text</h2>
  <textarea id="t" placeholder="Type or paste a link or note to send to the PC's clipboard"></textarea>
  <button class="btn ghost" id="send">Send text to PC</button>
  <div class="status" id="tstatus"></div>
  <div id="texts" style="margin-top:8px"></div>
</div>

<script>
const k = new URLSearchParams(location.search).get('k');
const $ = id => document.getElementById(id);
const fmt = n => n < 1024 ? n + ' B' : n < 1048576 ? (n/1024).toFixed(0) + ' KB' : n < 1073741824 ? (n/1048576).toFixed(1) + ' MB' : (n/1073741824).toFixed(2) + ' GB';
function el(tag, cls, text){ const e = document.createElement(tag); if(cls) e.className = cls; if(text != null) e.textContent = text; return e; }

async function refresh(){
  try{
    const r = await fetch('/list?k=' + k, {cache:'no-store'});
    if(!r.ok){ $('files').textContent = 'This link has expired. Scan the code on the island again.'; return; }
    const d = await r.json();
    const f = $('files'); f.textContent = ''; f.className = '';
    if(!d.files.length){ f.className = 'empty'; f.textContent = 'Drag files onto the island on your PC and they show up here.'; }
    for(const x of d.files){
      const row = el('div','row');
      row.append(el('div','name',x.name), el('div','size',fmt(x.size)));
      const a = el('a','get','Save'); a.href = '/f?k=' + k + '&i=' + x.i; a.setAttribute('download', x.name);
      row.append(a); f.append(row);
    }
    const t = $('texts'); t.textContent = '';
    for(const s of d.texts){
      const row = el('div','row');
      row.append(el('div','txt',s.replace(/\s+/g,' ')));
      const b = el('button','copy','Copy');
      b.onclick = async () => { try{ await navigator.clipboard.writeText(s); b.textContent = 'Copied'; }catch(e){ prompt('Copy this:', s); } setTimeout(()=>b.textContent='Copy',1500); };
      row.append(b); t.append(row);
    }
  }catch(e){ $('files').textContent = 'Can\'t reach the PC. Is sharing still on?'; }
}

function upload(file){
  return new Promise((ok, bad) => {
    const x = new XMLHttpRequest();
    x.open('POST', '/up?k=' + k + '&name=' + encodeURIComponent(file.name));
    x.upload.onprogress = e => { if(e.lengthComputable) $('bar').firstElementChild.style.width = (100*e.loaded/e.total) + '%'; };
    x.onload = () => x.status == 200 ? ok() : bad(new Error(x.responseText || x.status));
    x.onerror = () => bad(new Error('network'));
    x.send(file);
  });
}

$('pick').onchange = async e => {
  const files = [...e.target.files]; if(!files.length) return;
  $('bar').style.display = 'block';
  let done = 0;
  for(const f of files){
    $('status').textContent = 'Sending ' + f.name + (files.length > 1 ? ' (' + (done+1) + ' of ' + files.length + ')' : '') + '…';
    $('bar').firstElementChild.style.width = '0';
    try{ await upload(f); done++; }catch(err){ $('status').textContent = 'Couldn\'t send ' + f.name + ': ' + err.message; $('bar').style.display='none'; e.target.value=''; return; }
  }
  $('status').textContent = 'Sent ' + done + (done == 1 ? ' file' : ' files') + ' to Downloads\\Aurolo';
  $('bar').style.display = 'none'; e.target.value = '';
  refresh();
};

$('send').onclick = async () => {
  const v = $('t').value.trim(); if(!v) return;
  try{
    const r = await fetch('/text?k=' + k, {method:'POST', body:v});
    $('tstatus').textContent = r.ok ? 'Copied to the PC\'s clipboard' : 'Couldn\'t send';
    if(r.ok) $('t').value = '';
  }catch(e){ $('tstatus').textContent = 'Couldn\'t reach the PC'; }
};

refresh(); setInterval(refresh, 4000);
</script>
</body></html>
"##;
