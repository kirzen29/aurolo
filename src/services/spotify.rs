//! Spotify playlists for the island: play one shuffled or in order.
//!
//! Reads %USERPROFILE%\.aurolo\spotify\playlists.json ([{name, uri, cover}]) and a token in
//! %USERPROFILE%\.aurolo\spotify\token.json ({client_id, refresh_token, access_token, expires_at}),
//! written by the playlist organiser script. Playback goes through the Spotify Web API
//! (needs Premium); without a token, or if the API refuses, the playlist is opened in the
//! Spotify app instead so one click on play starts it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::platform;

#[derive(Clone, Debug, Deserialize)]
pub struct Playlist {
    pub name: String,
    pub uri: String,
    #[serde(default)]
    pub cover: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Token {
    client_id: String,
    refresh_token: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    expires_at: f64,
}

/// Outside %APPDATA% on purpose: tools run from packaged apps (like a Claude terminal)
/// get a private copy of %APPDATA%, but the user profile folder is shared.
pub fn dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".aurolo").join("spotify")
}

pub fn load_playlists() -> Vec<Playlist> {
    let d = dir();
    let Ok(s) = std::fs::read_to_string(d.join("playlists.json")) else { return vec![] };
    let mut v: Vec<Playlist> = serde_json::from_str(&s).unwrap_or_default();
    for p in &mut v {
        if let Some(c) = &p.cover {
            if c.is_relative() {
                p.cover = Some(d.join(c));
            }
        }
    }
    v
}

/// Outcome of a play request, shown as an island pop-up: (title, body).
pub type Outcome = Arc<Mutex<Option<(String, String)>>>;

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .build()
        .into()
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn access_token(a: &ureq::Agent) -> Option<String> {
    let path = dir().join("token.json");
    let mut t: Token = serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
    if t.access_token.is_empty() || now() > t.expires_at {
        let mut r = a
            .post("https://accounts.spotify.com/api/token")
            .send_form([("grant_type", "refresh_token"), ("refresh_token", t.refresh_token.as_str()), ("client_id", t.client_id.as_str())])
            .ok()?;
        if r.status() != 200 {
            return None;
        }
        let v: serde_json::Value = r.body_mut().read_json().ok()?;
        t.access_token = v["access_token"].as_str()?.to_string();
        if let Some(rt) = v["refresh_token"].as_str() {
            t.refresh_token = rt.to_string();
        }
        t.expires_at = now() + v["expires_in"].as_f64().unwrap_or(3600.0) - 60.0;
        let _ = std::fs::write(&path, serde_json::to_string(&t).unwrap_or_default());
    }
    Some(t.access_token)
}

/// The device to play on: the active one, else this PC's Spotify app.
fn device(a: &ureq::Agent, tok: &str) -> Option<String> {
    let mut r = a.get("https://api.spotify.com/v1/me/player/devices").header("Authorization", &format!("Bearer {tok}")).call().ok()?;
    if r.status() != 200 {
        return None;
    }
    let v: serde_json::Value = r.body_mut().read_json().ok()?;
    let list = v["devices"].as_array()?;
    let pick = list
        .iter()
        .find(|d| d["is_active"].as_bool() == Some(true))
        .or_else(|| list.iter().find(|d| d["type"].as_str() == Some("Computer")))
        .or_else(|| list.first())?;
    pick["id"].as_str().map(str::to_string)
}

fn api_play(a: &ureq::Agent, uri: &str, shuffle: bool) -> Result<(), String> {
    let tok = access_token(a).ok_or("not signed in")?;
    let mut dev = device(a, &tok);
    if dev.is_none() {
        // no Spotify running anywhere: start the desktop app and wait for it to show up
        platform::open("spotify:");
        for _ in 0..12 {
            std::thread::sleep(Duration::from_millis(750));
            dev = device(a, &tok);
            if dev.is_some() {
                break;
            }
        }
    }
    let dev = dev.ok_or("Spotify isn't open")?;
    let auth = format!("Bearer {tok}");
    // shuffle has to be set before play, or the first song is always track 1
    let r = a
        .put(&format!("https://api.spotify.com/v1/me/player/shuffle?state={shuffle}&device_id={dev}"))
        .header("Authorization", &auth)
        .send_empty()
        .map_err(|e| e.to_string())?;
    let st = r.status().as_u16();
    if st == 403 {
        return Err("needs Premium".into());
    }
    let body = serde_json::json!({ "context_uri": uri });
    let r = a
        .put(&format!("https://api.spotify.com/v1/me/player/play?device_id={dev}"))
        .header("Authorization", &auth)
        .send_json(&body)
        .map_err(|e| e.to_string())?;
    match r.status().as_u16() {
        200..=299 => {
            if shuffle {
                // Spotify sometimes resets shuffle when a new context starts: set it again
                let _ = a
                    .put(&format!("https://api.spotify.com/v1/me/player/shuffle?state=true&device_id={dev}"))
                    .header("Authorization", &auth)
                    .send_empty();
            }
            Ok(())
        }
        403 => Err("needs Premium".into()),
        s => Err(format!("Spotify said {s}")),
    }
}

/// Play a playlist on a background thread; the result lands in `out`.
pub fn play(p: &Playlist, shuffle: bool, out: Outcome) {
    let (uri, name) = (p.uri.clone(), p.name.clone());
    let _ = std::thread::Builder::new().name("spotify-play".into()).spawn(move || {
        let a = agent();
        let msg = match api_play(&a, &uri, shuffle) {
            Ok(()) => (if shuffle { "Shuffling" } else { "Playing in order" }.to_string(), name),
            Err(e) => {
                // fall back to opening the playlist in the app
                platform::open(&uri);
                ("Opened in Spotify".to_string(), format!("{name} · press play ({e})"))
            }
        };
        *out.lock() = Some(msg);
    });
}

// ------------------------------------------------------------------ live covers

fn hash(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

fn id_of(uri: &str) -> &str {
    uri.rsplit(':').next().unwrap_or(uri)
}

/// Fresh playlist list, delivered by `sync`.
pub type Synced = Arc<Mutex<Option<Vec<Playlist>>>>;

/// In the background: read the user's playlists from Spotify and pick up their current
/// names and cover pictures (downloaded once per picture into spotify\cache). Playlists
/// whose cover can't be fetched keep the one from playlists.json.
pub fn sync(out: Synced, running: Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::Ordering;
    if running.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new().name("spotify-sync".into()).spawn(move || {
        let mut list = load_playlists();
        let a = agent();
        if let Some(tok) = access_token(&a) {
            let auth = format!("Bearer {tok}");
            let mut live: std::collections::HashMap<String, (String, Option<String>)> = Default::default();
            let mut url = Some("https://api.spotify.com/v1/me/playlists?limit=50".to_string());
            while let Some(u) = url.take() {
                let Ok(mut r) = a.get(&u).header("Authorization", &auth).call() else { break };
                if r.status() != 200 {
                    break;
                }
                let Ok(v) = r.body_mut().read_json::<serde_json::Value>() else { break };
                for it in v["items"].as_array().into_iter().flatten() {
                    let (Some(id), Some(name)) = (it["id"].as_str(), it["name"].as_str()) else { continue };
                    // Spotify lists the biggest picture first
                    let img = it["images"].as_array().and_then(|im| im.first()).and_then(|i| i["url"].as_str()).map(str::to_string);
                    live.insert(id.to_string(), (name.to_string(), img));
                }
                url = v["next"].as_str().map(str::to_string);
            }
            let cache = dir().join("cache");
            let _ = std::fs::create_dir_all(&cache);
            for p in &mut list {
                let Some((name, img)) = live.get(id_of(&p.uri)) else { continue };
                p.name = name.clone();
                let Some(img) = img else { continue };
                let file = cache.join(format!("{}_{:016x}.jpg", id_of(&p.uri), hash(img)));
                if !file.exists() {
                    let Ok(mut r) = a.get(img).call() else { continue };
                    if r.status() != 200 {
                        continue;
                    }
                    let Ok(bytes) = r.body_mut().with_config().limit(8 << 20).read_to_vec() else { continue };
                    // drop older pictures of this playlist
                    if let Ok(rd) = std::fs::read_dir(&cache) {
                        for e in rd.flatten() {
                            if e.file_name().to_string_lossy().starts_with(&format!("{}_", id_of(&p.uri))) {
                                let _ = std::fs::remove_file(e.path());
                            }
                        }
                    }
                    if std::fs::write(&file, bytes).is_err() {
                        continue;
                    }
                }
                p.cover = Some(file);
            }
        }
        *out.lock() = Some(list);
        running.store(false, Ordering::SeqCst);
    });
}
