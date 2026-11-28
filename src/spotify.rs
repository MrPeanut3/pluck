//! The bits of the Spotify Web API that Pluck uses.

use crate::auth::{self, Token};
use crate::config::Config;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::Duration;

const API: &str = "https://api.spotify.com/v1";

pub struct Api {
    cfg: Config,
    token: Mutex<Token>,
    agent: ureq::Agent,
}

/// Something the list can show.
#[derive(Clone, Debug)]
pub struct Item {
    pub title: String,
    pub subtitle: String,
    pub meta: String,
    pub art_url: Option<String>,
    pub action: Action,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// Play a track inside a context (album/playlist) so music keeps going after it.
    Track {
        uri: String,
        context: Option<String>,
    },
    /// Open (Enter) or play (Ctrl+Enter) a playlist, album, artist or Liked Songs.
    Context(String),
    /// A song in the queue: skip forward this many times to reach it.
    QueueSkip(usize),
}

/// Search results, one list per tab.
pub struct SearchResults {
    pub songs: Vec<Item>,
    pub artists: Vec<Item>,
    pub albums: Vec<Item>,
}

#[derive(Clone, Debug)]
pub struct Playback {
    /// The song's URI (None for podcast episodes).
    pub uri: Option<String>,
    /// URI and name of its album and of its first artist, for the Song menu.
    pub album: Option<(String, String)>,
    pub artist_link: Option<(String, String)>,
    pub title: String,
    pub artist: String,
    pub art_url: Option<String>,
    pub is_playing: bool,
    pub progress_ms: u64,
    pub duration_ms: u64,
    /// None when the device can't change volume.
    pub volume: Option<u8>,
    pub shuffle: bool,
    /// "off", "context" (the playlist / album) or "track".
    pub repeat: String,
}

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .user_agent("pluck/0.1")
        .build()
}

impl Api {
    pub fn new(cfg: Config) -> Result<Api, String> {
        let token = auth::load_token(&cfg).ok_or("Not logged in. Run: pluck login")?;
        Ok(Api {
            cfg,
            token: Mutex::new(token),
            agent: agent(),
        })
    }

    fn bearer(&self, force_refresh: bool) -> Result<String, String> {
        let mut t = self.token.lock().map_err(|_| "token lock poisoned")?;
        if force_refresh || t.expires_at <= auth::now() + 30 {
            *t = auth::refresh(&self.cfg, &t)
                .map_err(|e| format!("Login expired ({e}). Run: pluck login"))?;
        }
        Ok(format!("Bearer {}", t.access_token))
    }

    fn call(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Option<Value>, String> {
        for attempt in 0..2 {
            let mut req = self
                .agent
                .request(method, &format!("{API}{path}"))
                .set("Authorization", &self.bearer(attempt > 0)?);
            for (k, v) in query {
                req = req.query(k, v);
            }
            let result = match &body {
                Some(b) => req.send_json(b.clone()),
                None if method == "GET" => req.call(),
                None => req.send_string(""),
            };
            match result {
                Ok(resp) => {
                    let text = resp.into_string().unwrap_or_default();
                    if text.trim().is_empty() {
                        return Ok(None);
                    }
                    return Ok(serde_json::from_str(&text).ok());
                }
                Err(ureq::Error::Status(401, _)) if attempt == 0 => continue,
                Err(ureq::Error::Status(code, resp)) => {
                    let text = resp.into_string().unwrap_or_default();
                    return Err(api_error(code, &text));
                }
                Err(ureq::Error::Transport(_)) => {
                    return Err("Can't reach Spotify. Check your connection.".into());
                }
            }
        }
        Err("Spotify rejected the login. Run: pluck login".into())
    }

    /// Any call, for `pluck api` while developing.
    pub fn raw(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Option<Value>, String> {
        self.call(method, path, query, body)
    }

    pub fn search(&self, q: &str) -> Result<SearchResults, String> {
        // Dev-mode apps get at most 10 results per type (Feb 2026).
        let v = self
            .call(
                "GET",
                "/search",
                &[("q", q), ("type", "track,artist,album"), ("limit", "10")],
                None,
            )?
            .unwrap_or(Value::Null);
        let list = |key: &str, f: fn(&Value) -> Option<Item>| -> Vec<Item> {
            v[key]["items"]
                .as_array()
                .map(|a| a.iter().filter_map(f).collect())
                .unwrap_or_default()
        };
        Ok(SearchResults {
            songs: list("tracks", track_item),
            artists: list("artists", artist_item),
            albums: list("albums", |a| album_item(a, true)),
        })
    }

    /// An album's songs, in order.
    pub fn album_tracks(&self, uri: &str) -> Result<Vec<Item>, String> {
        let id = uri.rsplit(':').next().unwrap_or("");
        let album = self
            .call("GET", &format!("/albums/{id}"), &[], None)?
            .unwrap_or(Value::Null);
        // Songs listed under an album don't repeat its cover, so give them the album's.
        let art = pick_image(&album["images"], 64);
        let mut page = album["tracks"].clone();
        let mut out = Vec::new();
        loop {
            for t in page["items"].as_array().into_iter().flatten() {
                let Some(mut item) = track_item(t) else {
                    continue;
                };
                item.subtitle = artists(t).unwrap_or_default();
                item.art_url = art.clone();
                if let Action::Track { context, .. } = &mut item.action {
                    *context = Some(uri.to_string());
                }
                out.push(item);
            }
            if page["next"].is_null() || out.len() >= 500 {
                break;
            }
            let off = out.len().to_string();
            let path = format!("/albums/{id}/tracks");
            match self.call("GET", &path, &[("limit", "50"), ("offset", &off)], None)? {
                Some(next) => page = next,
                None => break,
            }
        }
        Ok(out)
    }

    /// An artist's albums and singles, newest first (top tracks were removed from the API).
    pub fn artist_albums(&self, uri: &str) -> Result<Vec<Item>, String> {
        let id = uri.rsplit(':').next().unwrap_or("");
        let path = format!("/artists/{id}/albums");
        let mut out = Vec::new();
        let mut offset = 0usize;
        // Dev-mode apps get at most 10 per page here too.
        while offset < 60 {
            let off = offset.to_string();
            let q = [
                ("include_groups", "album,single"),
                ("limit", "10"),
                ("offset", off.as_str()),
            ];
            let Some(v) = self.call("GET", &path, &q, None)? else {
                break;
            };
            let page = v["items"].as_array().cloned().unwrap_or_default();
            out.extend(page.iter().filter_map(|a| album_item(a, false)));
            offset += 10;
            if page.is_empty() || v["next"].is_null() {
                break;
            }
        }
        Ok(out)
    }

    /// What plays next (Spotify returns up to about 20), each tagged with how far to skip.
    pub fn queue_list(&self) -> Result<Vec<Item>, String> {
        let v = self
            .call("GET", "/me/player/queue", &[], None)?
            .unwrap_or(Value::Null);
        let mut out = Vec::new();
        for (i, t) in v["queue"].as_array().into_iter().flatten().enumerate() {
            if let Some(mut item) = track_item(t) {
                item.action = Action::QueueSkip(i + 1);
                out.push(item);
            }
        }
        if out.is_empty() {
            return Err("Nothing queued. Shift+Enter on a song adds it.".into());
        }
        Ok(out)
    }

    /// Skip forward `n` songs (the API can't jump to a queue position directly).
    pub fn skip_n(&self, n: usize) -> Result<(), String> {
        for _ in 0..n {
            self.skip(true)?;
        }
        Ok(())
    }

    pub fn set_volume(&self, percent: u8) -> Result<(), String> {
        let p = percent.min(100).to_string();
        self.call("PUT", "/me/player/volume", &[("volume_percent", &p)], None)
            .map(|_| ())
    }

    pub fn recent(&self) -> Result<Vec<Item>, String> {
        let v = self.call(
            "GET",
            "/me/player/recently-played",
            &[("limit", "30")],
            None,
        )?;
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for entry in v
            .as_ref()
            .and_then(|v| v["items"].as_array())
            .into_iter()
            .flatten()
        {
            let Some(mut item) = track_item(&entry["track"]) else {
                continue;
            };
            if !seen.insert(item.title.clone() + &item.subtitle) {
                continue;
            }
            // Resume from where you heard it (playlist), else its album.
            if let (Action::Track { context, .. }, Some(ctx)) =
                (&mut item.action, entry["context"]["uri"].as_str())
            {
                *context = Some(ctx.to_string());
            }
            out.push(item);
        }
        Ok(out)
    }

    pub fn playlists(&self) -> Result<Vec<Item>, String> {
        let v = self.call("GET", "/me/playlists", &[("limit", "50")], None)?;
        // Liked Songs is a source of its own in the dock, so it isn't listed here.
        let mut out = Vec::new();
        for p in v
            .as_ref()
            .and_then(|v| v["items"].as_array())
            .into_iter()
            .flatten()
        {
            let (Some(name), Some(uri)) = (p["name"].as_str(), p["uri"].as_str()) else {
                continue;
            };
            // Field is `items` since Feb 2026, `tracks` before.
            let count = p["items"]["total"]
                .as_u64()
                .or(p["tracks"]["total"].as_u64());
            out.push(Item {
                title: name.into(),
                subtitle: p["owner"]["display_name"].as_str().unwrap_or("").into(),
                meta: count.map(|c| format!("{c} songs")).unwrap_or_default(),
                art_url: pick_image(&p["images"], 64),
                action: Action::Context(uri.into()),
            });
        }
        Ok(out)
    }

    /// All songs of a playlist (or Liked Songs for "spotify:collection"), up to 2000.
    pub fn playlist_tracks(&self, uri: &str) -> Result<Vec<Item>, String> {
        let liked = uri == "spotify:collection";
        let path = if liked {
            "/me/tracks".to_string()
        } else {
            let id = uri.rsplit(':').next().unwrap_or("");
            format!("/playlists/{id}/items")
        };
        let mut out = Vec::new();
        let mut offset = 0usize;
        while offset < 2000 {
            let off = offset.to_string();
            let v = self
                .call("GET", &path, &[("limit", "50"), ("offset", &off)], None)
                .map_err(|e| {
                    if e.contains("(403)") || e.contains("(404)") {
                        "Spotify only lets apps list songs of playlists you made or collaborate on. Ctrl+Enter still plays it.".to_string()
                    } else {
                        e
                    }
                })?;
            let Some(v) = v else { break };
            let page = v["items"].as_array().cloned().unwrap_or_default();
            for entry in &page {
                // `item` since Feb 2026, `track` before (and still for /me/tracks).
                let t = if entry["item"].is_object() {
                    &entry["item"]
                } else {
                    &entry["track"]
                };
                if t["is_local"].as_bool() == Some(true) || t["type"].as_str() == Some("episode") {
                    continue;
                }
                if let Some(mut item) = track_item(t) {
                    if let Action::Track { context, .. } = &mut item.action {
                        *context = Some(uri.to_string());
                    }
                    out.push(item);
                }
            }
            offset += page.len();
            if page.is_empty() || v["next"].is_null() {
                break;
            }
        }
        Ok(out)
    }

    /// Play a list of songs in order (used for Liked Songs, which has no playable context).
    pub fn play_uris(&self, uris: &[String]) -> Result<(), String> {
        let device = self.device_id()?;
        self.call(
            "PUT",
            "/me/player/play",
            &[("device_id", &device)],
            Some(json!({ "uris": uris })),
        )
        .map(|_| ())
    }

    pub fn playback(&self) -> Result<Option<Playback>, String> {
        let Some(v) = self.call(
            "GET",
            "/me/player",
            &[("additional_types", "episode")],
            None,
        )?
        else {
            return Ok(None);
        };
        let item = &v["item"];
        if item.is_null() {
            return Ok(None);
        }
        let art = if item["album"].is_object() {
            &item["album"]["images"]
        } else {
            &item["images"]
        };
        let link = |v: &Value| {
            Some((
                v["uri"].as_str()?.to_string(),
                v["name"].as_str()?.to_string(),
            ))
        };
        Ok(Some(Playback {
            uri: (item["type"].as_str() == Some("track"))
                .then(|| item["uri"].as_str().map(str::to_owned))
                .flatten(),
            album: link(&item["album"]),
            artist_link: link(&item["artists"][0]),
            title: item["name"].as_str().unwrap_or("").into(),
            artist: artists(item)
                .unwrap_or_else(|| item["show"]["name"].as_str().unwrap_or("").into()),
            art_url: pick_image(art, 160),
            is_playing: v["is_playing"].as_bool().unwrap_or(false),
            progress_ms: v["progress_ms"].as_u64().unwrap_or(0),
            duration_ms: item["duration_ms"].as_u64().unwrap_or(0),
            volume: (v["device"]["supports_volume"].as_bool() != Some(false))
                .then(|| v["device"]["volume_percent"].as_u64())
                .flatten()
                .map(|p| p.min(100) as u8),
            shuffle: v["shuffle_state"].as_bool().unwrap_or(false),
            repeat: v["repeat_state"].as_str().unwrap_or("off").into(),
        }))
    }

    /// The device to play on: whatever is active, else our librespot, else anything.
    fn device_id(&self) -> Result<String, String> {
        let v = self.call("GET", "/me/player/devices", &[], None)?;
        let devices: Vec<Value> = v
            .and_then(|v| v["devices"].as_array().cloned())
            .unwrap_or_default();
        let usable = devices
            .iter()
            .filter(|d| !d["is_restricted"].as_bool().unwrap_or(false));
        let pick = usable
            .clone()
            .find(|d| d["is_active"].as_bool() == Some(true))
            .or_else(|| {
                usable.clone().find(|d| {
                    d["name"]
                        .as_str()
                        .is_some_and(|n| n.eq_ignore_ascii_case(&self.cfg.device_name))
                })
            })
            .or_else(|| usable.clone().next());
        pick.and_then(|d| d["id"].as_str().map(str::to_owned))
            .ok_or_else(|| {
                "No Spotify player found. Start one: systemctl --user start pluck-player".into()
            })
    }

    pub fn play(&self, action: &Action) -> Result<(), String> {
        let device = self.device_id()?;
        let body = match action {
            Action::Track {
                uri,
                context: Some(ctx),
            } if ctx != "spotify:collection" => {
                json!({ "context_uri": ctx, "offset": { "uri": uri } })
            }
            Action::Track { uri, .. } => json!({ "uris": [uri] }),
            Action::Context(ctx) if ctx == "spotify:collection" => return self.play_liked(&device),
            Action::Context(ctx) => json!({ "context_uri": ctx }),
            Action::QueueSkip(_) => {
                return Err("That isn't something to play.".into());
            }
        };
        self.call(
            "PUT",
            "/me/player/play",
            &[("device_id", &device)],
            Some(body),
        )
        .map(|_| ())
    }

    /// Liked Songs has no context URI the API accepts, so play the newest 50 in order.
    fn play_liked(&self, device: &str) -> Result<(), String> {
        let v = self.call("GET", "/me/tracks", &[("limit", "50")], None)?;
        let uris: Vec<&str> = v
            .as_ref()
            .and_then(|v| v["items"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|i| i["track"]["uri"].as_str())
            .collect();
        if uris.is_empty() {
            return Err("No liked songs yet.".into());
        }
        self.call(
            "PUT",
            "/me/player/play",
            &[("device_id", device)],
            Some(json!({ "uris": uris })),
        )
        .map(|_| ())
    }

    pub fn queue(&self, uri: &str) -> Result<(), String> {
        let device = self.device_id()?;
        self.call(
            "POST",
            "/me/player/queue",
            &[("uri", uri), ("device_id", &device)],
            None,
        )
        .map(|_| ())
    }

    pub fn set_playing(&self, play: bool) -> Result<(), String> {
        if play {
            let device = self.device_id()?;
            self.call("PUT", "/me/player/play", &[("device_id", &device)], None)
                .map(|_| ())
        } else {
            self.call("PUT", "/me/player/pause", &[], None).map(|_| ())
        }
    }

    pub fn set_shuffle(&self, on: bool) -> Result<(), String> {
        let state = if on { "true" } else { "false" };
        self.call("PUT", "/me/player/shuffle", &[("state", state)], None)
            .map(|_| ())
    }

    /// `mode`: "off", "context" or "track".
    pub fn set_repeat(&self, mode: &str) -> Result<(), String> {
        self.call("PUT", "/me/player/repeat", &[("state", mode)], None)
            .map(|_| ())
    }

    pub fn skip(&self, forward: bool) -> Result<(), String> {
        let path = if forward {
            "/me/player/next"
        } else {
            "/me/player/previous"
        };
        self.call("POST", path, &[], None).map(|_| ())
    }

    /// Whether a song is in Liked Songs.
    pub fn is_liked(&self, uri: &str) -> Result<bool, String> {
        let v = self.call("GET", "/me/library/contains", &[("uris", uri)], None)?;
        Ok(v.and_then(|v| v[0].as_bool()).unwrap_or(false))
    }

    /// Add a song to Liked Songs, or take it out.
    pub fn set_liked(&self, uri: &str, liked: bool) -> Result<(), String> {
        let method = if liked { "PUT" } else { "DELETE" };
        self.call(method, "/me/library", &[("uris", uri)], None)
            .map(|_| ())
    }

    /// Playlists a song can be added to: the ones you made or collaborate on.
    pub fn own_playlists(&self) -> Result<Vec<Item>, String> {
        let me = self
            .call("GET", "/me", &[], None)?
            .and_then(|v| v["id"].as_str().map(str::to_owned));
        let v = self.call("GET", "/me/playlists", &[("limit", "50")], None)?;
        let mut out = Vec::new();
        for p in v
            .as_ref()
            .and_then(|v| v["items"].as_array())
            .into_iter()
            .flatten()
        {
            let mine = me.is_some() && p["owner"]["id"].as_str() == me.as_deref();
            if !mine && p["collaborative"].as_bool() != Some(true) {
                continue;
            }
            let (Some(name), Some(uri)) = (p["name"].as_str(), p["uri"].as_str()) else {
                continue;
            };
            let count = p["items"]["total"]
                .as_u64()
                .or(p["tracks"]["total"].as_u64());
            out.push(Item {
                title: name.into(),
                subtitle: count.map(|c| format!("{c} songs")).unwrap_or_default(),
                meta: String::new(),
                art_url: pick_image(&p["images"], 64),
                action: Action::Context(uri.into()),
            });
        }
        Ok(out)
    }

    pub fn add_to_playlist(&self, playlist: &str, uri: &str) -> Result<(), String> {
        let id = playlist.rsplit(':').next().unwrap_or("");
        self.call(
            "POST",
            &format!("/playlists/{id}/items"),
            &[],
            Some(json!({ "uris": [uri] })),
        )
        .map(|_| ())
    }

    pub fn devices_summary(&self) -> Result<Vec<String>, String> {
        let v = self.call("GET", "/me/player/devices", &[], None)?;
        Ok(v.and_then(|v| v["devices"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .map(|d| {
                format!(
                    "{}{}",
                    d["name"].as_str().unwrap_or("?"),
                    if d["is_active"].as_bool() == Some(true) {
                        " (active)"
                    } else {
                        ""
                    }
                )
            })
            .collect())
    }
}

fn api_error(code: u16, body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let msg = v["error"]["message"].as_str().unwrap_or("");
    let reason = v["error"]["reason"].as_str().unwrap_or("");
    match (code, reason) {
        (403, "PREMIUM_REQUIRED") => "Spotify Premium is needed to control playback.".into(),
        (404, _) if msg.contains("device") || reason == "NO_ACTIVE_DEVICE" => {
            "No Spotify player found. Start one: systemctl --user start pluck-player".into()
        }
        (403, _) if msg.contains("scope") => {
            "Pluck needs one more permission for this. Run: pluck login".into()
        }
        (429, _) => "Spotify says: too many requests. Wait a moment.".into(),
        _ if !msg.is_empty() => format!("Spotify: {msg} ({code})"),
        _ => format!("Spotify error {code}"),
    }
}

fn artists(v: &Value) -> Option<String> {
    let names: Vec<&str> = v["artists"]
        .as_array()?
        .iter()
        .filter_map(|a| a["name"].as_str())
        .collect();
    (!names.is_empty()).then(|| names.join(", "))
}

/// Smallest image that is still at least `min` px wide (Spotify lists largest first).
fn pick_image(images: &Value, min: u64) -> Option<String> {
    let list = images.as_array()?;
    list.iter()
        .rev()
        .find(|i| i["width"].as_u64().is_none_or(|w| w >= min))
        .or_else(|| list.first())
        .and_then(|i| i["url"].as_str().map(str::to_owned))
}

fn artist_item(a: &Value) -> Option<Item> {
    Some(Item {
        title: a["name"].as_str()?.into(),
        subtitle: "Artist".into(),
        meta: String::new(),
        art_url: pick_image(&a["images"], 64),
        action: Action::Context(a["uri"].as_str()?.into()),
    })
}

/// `with_artist`: search results name the artist; an artist's own page names the type instead.
fn album_item(a: &Value, with_artist: bool) -> Option<Item> {
    let year = a["release_date"]
        .as_str()
        .unwrap_or("")
        .get(..4)
        .unwrap_or("");
    let first = if with_artist {
        artists(a).unwrap_or_default()
    } else {
        match a["album_type"].as_str() {
            Some("single") => "Single".into(),
            Some("compilation") => "Compilation".into(),
            _ => "Album".into(),
        }
    };
    let subtitle = if year.is_empty() {
        first
    } else {
        format!("{first} · {year}")
    };
    let n = a["total_tracks"].as_u64().unwrap_or(0);
    Some(Item {
        title: a["name"].as_str()?.into(),
        subtitle,
        meta: match n {
            0 => String::new(),
            1 => "1 song".into(),
            n => format!("{n} songs"),
        },
        art_url: pick_image(&a["images"], 64),
        action: Action::Context(a["uri"].as_str()?.into()),
    })
}

fn track_item(t: &Value) -> Option<Item> {
    let uri = t["uri"].as_str()?;
    // A single's name is usually the song's own name: don't repeat it.
    let single = t["album"]["album_type"].as_str() == Some("single");
    let album = if single {
        ""
    } else {
        t["album"]["name"].as_str().unwrap_or("")
    };
    let artist = artists(t).unwrap_or_default();
    let ms = t["duration_ms"].as_u64().unwrap_or(0);
    Some(Item {
        title: t["name"].as_str().unwrap_or("").into(),
        subtitle: if album.is_empty() {
            artist
        } else {
            format!("{artist} · {album}")
        },
        meta: fmt_time(ms),
        art_url: pick_image(&t["album"]["images"], 64),
        action: Action::Track {
            uri: uri.into(),
            context: t["album"]["uri"].as_str().map(str::to_owned),
        },
    })
}

pub fn fmt_time(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}
