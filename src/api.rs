//! Native BingeBang / Afterglow client protocol (exact port of BingeAPI.swift).
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

use crate::net;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Media {
    pub id: i64,
    pub media_type: Option<String>,
    pub title: Option<String>,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub year: Option<i32>,
    pub runtime: Option<i32>,
    pub certification: Option<String>,
    pub vote_average: Option<f64>,
    pub play_url: Option<String>,
    pub url: Option<String>,
    pub seasons: Option<Vec<Season>>,
    pub genre_ids: Option<Vec<i32>>,
}

impl Media {
    pub fn display_title(&self) -> &str {
        self.title
            .as_deref()
            .or(self.name.as_deref())
            .unwrap_or("Untitled")
    }

    pub fn kind(&self) -> &str {
        if let Some(ref mt) = self.media_type {
            mt.as_str()
        } else if self.name.is_some() && self.title.is_none() {
            "tv"
        } else {
            "movie"
        }
    }

    pub fn key(&self) -> String {
        format!("{}:{}", self.kind(), self.id)
    }

    pub fn metadata_line(&self) -> String {
        let mut parts = Vec::new();
        if let Some(y) = self.year {
            parts.push(y.to_string());
        }
        if let Some(ref c) = self.certification {
            if !c.is_empty() {
                parts.push(c.clone());
            }
        }
        if let Some(r) = self.runtime {
            if r > 0 {
                parts.push(format!("{r} min"));
            }
        }
        if let Some(v) = self.vote_average {
            if v > 0.0 {
                parts.push(format!("{v:.1} / 10"));
            }
        }
        parts.join("  ·  ")
    }

    pub fn poster_url(&self) -> Option<String> {
        self.poster_path
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(|p| format!("https://image.tmdb.org/t/p/w342{p}"))
    }

    pub fn backdrop_url(&self) -> Option<String> {
        self.backdrop_path
            .as_deref()
            .filter(|p| !p.is_empty())
            .or(self.poster_path.as_deref().filter(|p| !p.is_empty()))
            .map(|p| format!("https://image.tmdb.org/t/p/w780{p}"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Season {
    pub season_number: i32,
    pub name: Option<String>,
    pub available_episodes: Option<i32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Episode {
    pub id: i64,
    pub episode_number: i32,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub play_url: Option<String>,
    pub still_path: Option<String>,
}

#[derive(Deserialize)]
struct MediaResults {
    results: Vec<Media>,
}

#[derive(Deserialize)]
struct EpisodeResults {
    episodes: Vec<Episode>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Server {
    pub id: String,
    pub label: String,
    pub quality: Option<String>,
    pub source_url: String,
}

#[derive(Deserialize)]
struct ServersResponse {
    ok: bool,
    servers: Option<Vec<Server>>,
    error: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Rendition {
    pub label: String,
    pub url: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ResolvedSource {
    pub ok: bool,
    pub url: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub qualities: Option<Vec<Rendition>>,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PlaybackTicket {
    pub value: String,
    pub page_url: String,
}

#[derive(Clone)]
pub struct BingeAPI {
    pub base_url: String,
}

impl BingeAPI {
    pub fn new(base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    fn request(&self, path: &str, ticket: Option<&PlaybackTicket>) -> Result<Vec<u8>, String> {
        let full = if path.starts_with('/') {
            format!("{}{}", self.base_url, path)
        } else {
            format!("{}/{}", self.base_url, path)
        };
        let referer = ticket
            .map(|t| t.page_url.as_str())
            .unwrap_or(self.base_url.as_str());
        let mut hdrs: Vec<(&str, &str)> = vec![
            ("User-Agent", net::SAFARI_UA),
            ("Referer", referer),
        ];
        if let Some(t) = ticket {
            hdrs.push(("X-BB-Player", "1"));
            hdrs.push(("X-BB-Ticket", t.value.as_str()));
        }
        let resp = net::get(&full, &hdrs).map_err(|e| format!("Connection error: {e}"))?;
        if !(200..300).contains(&resp.status) {
            if resp.status == 429 {
                return Err("Source server rate limited. Wait a moment and try again.".into());
            }
            return Err(format!("Source server returned HTTP {}.", resp.status));
        }
        if let Some(t) = ticket {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
                if let Some(enc) = val.get("enc").and_then(|v| v.as_str()) {
                    return decrypt(enc, &t.value);
                }
            }
        }
        Ok(resp.body)
    }

    pub fn list(&self, name: &str, kind: &str) -> Result<Vec<Media>, String> {
        let data = self.request(&format!("/api/list/{name}?limit=20"), None)?;
        let mut res: MediaResults =
            serde_json::from_slice(&data).map_err(|e| format!("Decode error: {e}"))?;
        for item in &mut res.results {
            item.media_type = Some(kind.to_string());
        }
        Ok(res.results)
    }

    pub fn search(&self, query: &str) -> Result<Vec<Media>, String> {
        let q = net::url_encode(query);
        let data = self.request(&format!("/api/search/multi?query={q}"), None)?;
        let res: MediaResults =
            serde_json::from_slice(&data).map_err(|e| format!("Decode error: {e}"))?;
        Ok(res
            .results
            .into_iter()
            .filter(|m| m.kind() == "movie" || m.kind() == "tv")
            .collect())
    }

    pub fn detail(&self, media: &Media) -> Result<Media, String> {
        let data = self.request(&format!("/api/{}/{}", media.kind(), media.id), None)?;
        let mut m: Media =
            serde_json::from_slice(&data).map_err(|e| format!("Decode error: {e}"))?;
        if m.media_type.is_none() {
            m.media_type = Some(media.kind().to_string());
        }
        Ok(m)
    }

    pub fn episodes(&self, media: &Media, season: i32) -> Result<Vec<Episode>, String> {
        let data = self.request(&format!("/api/tv/{}/season/{season}", media.id), None)?;
        let res: EpisodeResults =
            serde_json::from_slice(&data).map_err(|e| format!("Decode error: {e}"))?;
        Ok(res.episodes)
    }

    pub fn ticket(&self, path: &str) -> Result<PlaybackTicket, String> {
        let data = self.request(path, None)?;
        let html = String::from_utf8_lossy(&data);
        let cfg = player_configuration(&html)?;
        let val = extract_ticket(&cfg).ok_or_else(|| {
            "The source server changed its player or this title is unavailable.".to_string()
        })?;
        let page_url = if path.starts_with('/') {
            format!("{}{}", self.base_url, path)
        } else {
            format!("{}/{}", self.base_url, path)
        };
        Ok(PlaybackTicket {
            value: val,
            page_url,
        })
    }

    pub fn servers(&self, ticket: &PlaybackTicket) -> Result<Vec<Server>, String> {
        let data = self.request("/api/player/sources", Some(ticket))?;
        let res: ServersResponse =
            serde_json::from_slice(&data).map_err(|e| format!("Decode servers: {e}"))?;
        if !res.ok {
            return Err(res
                .error
                .unwrap_or_else(|| "No streaming servers available.".into()));
        }
        let list = res.servers.unwrap_or_default();
        if list.is_empty() {
            return Err("No streaming servers available for this title.".into());
        }
        Ok(list)
    }

    pub fn resolve(&self, server: &Server, ticket: &PlaybackTicket) -> Result<ResolvedSource, String> {
        let q = net::url_encode(&server.source_url);
        let data = self.request(&format!("/api/player/resolve?src={q}"), Some(ticket))?;
        let res: ResolvedSource =
            serde_json::from_slice(&data).map_err(|e| format!("Decode resolve: {e}"))?;
        if !res.ok || res.url.is_none() {
            return Err(res
                .error
                .unwrap_or_else(|| "This server is unavailable. Try another server.".into()));
        }
        Ok(res)
    }
}

fn player_configuration(html: &str) -> Result<String, String> {
    if html.contains("window.__BB_PLAYER__ = {") {
        return Ok(html.to_string());
    }
    let key = extract_byte_array(html, "var k")
        .or_else(|| extract_byte_array(html, "k="))
        .ok_or_else(|| "Player format changed (missing key).".to_string())?;
    let bytes = extract_byte_array(html, "d=")
        .or_else(|| extract_byte_array(html, "d ="))
        .ok_or_else(|| "Player format changed (missing data).".to_string())?;
    if key.is_empty() || bytes.is_empty() {
        return Err("Invalid player configuration.".into());
    }
    let decoded: Vec<u8> = bytes
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ key[i % key.len()])
        .collect();
    String::from_utf8(decoded).map_err(|_| "Invalid player configuration encoding.".into())
}

fn extract_byte_array(html: &str, marker: &str) -> Option<Vec<u8>> {
    let mut search = html;
    while let Some(pos) = search.find(marker) {
        let rest = &search[pos + marker.len()..];
        let trimmed = rest.trim_start();
        let after_eq = if marker.ends_with('=') {
            trimmed
        } else if let Some(r) = trimmed.strip_prefix('=') {
            r.trim_start()
        } else {
            search = &search[pos + marker.len()..];
            continue;
        };
        if let Some(after_open) = after_eq.strip_prefix('[') {
            if let Some(end) = after_open.find(']') {
                let inner = &after_open[..end];
                let nums: Vec<u8> = inner
                    .split(',')
                    .filter_map(|p| p.trim().parse::<u8>().ok())
                    .collect();
                if !nums.is_empty() {
                    return Some(nums);
                }
            }
        }
        search = &search[pos + marker.len()..];
    }
    None
}

fn extract_ticket(cfg: &str) -> Option<String> {
    let mut rest = cfg;
    while let Some(pos) = rest.find("ticket") {
        let after = rest[pos + 6..].trim_start();
        if let Some(after_colon) = after.strip_prefix(':') {
            let after_ws = after_colon.trim_start();
            if let Some(after_q) = after_ws.strip_prefix('"') {
                if let Some(end) = after_q.find('"') {
                    let val = &after_q[..end];
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
        }
        rest = &rest[pos + 6..];
    }
    None
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut ctx = Context::new(&SHA256);
    ctx.update(data);
    let d = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

fn decode_b64url(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4 + 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\r' | b'\n' | b' ' => continue,
            _ => return Err("Invalid base64 character".into()),
        };
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

fn decrypt(encoded: &str, ticket: &str) -> Result<Vec<u8>, String> {
    let raw = decode_b64url(encoded)?;
    if raw.len() < 16 {
        return Err("Invalid encrypted server response.".into());
    }
    let key_src = format!("9e2b7c41a0f6d85b3c1e7a94f25d0b86{ticket}");
    let key = sha256(key_src.as_bytes());
    let nonce = &raw[..16];
    let cipher = &raw[16..];
    let mut plain = vec![0u8; cipher.len()];

    let mut input = [0u8; 32 + 16 + 4];
    input[..32].copy_from_slice(&key);
    input[32..48].copy_from_slice(nonce);

    for offset in (0..cipher.len()).step_by(32) {
        let counter = (offset / 32) as u32;
        input[48..52].copy_from_slice(&counter.to_be_bytes());
        let block = sha256(&input);
        let n = 32.min(cipher.len() - offset);
        for i in 0..n {
            plain[offset + i] = cipher[offset + i] ^ block[i];
        }
    }
    Ok(plain)
}
