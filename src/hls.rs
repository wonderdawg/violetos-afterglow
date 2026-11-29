//! HLS (.m3u8) master and media playlist parser.
use crate::net;

#[derive(Clone, Debug)]
pub struct Variant {
    pub bandwidth: u64,
    pub width: u32,
    pub height: u32,
    pub url: String,
    pub audio_group: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Segment {
    pub url: String,
    pub duration_ms: u32,
    pub start_ms: u32,
}

#[derive(Clone, Debug)]
pub struct MediaPlaylist {
    pub init_url: Option<String>,
    pub segments: Vec<Segment>,
    pub total_ms: u32,
}

#[derive(Clone, Debug)]
pub struct ResolvedHls {
    pub video: MediaPlaylist,
    pub audio: Option<MediaPlaylist>,
    pub quality_label: String,
}

pub fn load_hls(master_url: &str, referer: &str) -> Result<ResolvedHls, String> {
    let hdrs = [("Referer", referer), ("User-Agent", net::SAFARI_UA)];
    let resp = net::get_timeout(master_url, &hdrs, 20)
        .map_err(|e| format!("Stream playlist error: {e}"))?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("Stream playlist returned HTTP {}", resp.status));
    }
    let text = resp.text();
    let base = resp.final_url;

    if text.contains("#EXT-X-STREAM-INF") {
        let mut audio_groups: Vec<(String, String)> = Vec::new();
        let mut variants: Vec<Variant> = Vec::new();
        let lines: Vec<&str> = text.lines().map(|l| l.trim()).collect();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if let Some(attrs) = line.strip_prefix("#EXT-X-MEDIA:") {
                if attrs.contains("TYPE=AUDIO") {
                    if let (Some(gid), Some(uri)) =
                        (attr_quoted(attrs, "GROUP-ID"), attr_quoted(attrs, "URI"))
                    {
                        let is_default = attrs.contains("DEFAULT=YES");
                        let full = net::resolve_url(&base, &uri);
                        if is_default {
                            audio_groups.insert(0, (gid, full));
                        } else {
                            audio_groups.push((gid, full));
                        }
                    }
                }
            } else if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                let bw = attr_num(attrs, "BANDWIDTH").unwrap_or(0);
                let (w, h) = attr_res(attrs).unwrap_or((0, 0));
                let audio_group = attr_quoted(attrs, "AUDIO");
                // Next non-empty non-comment line is URI
                let mut j = i + 1;
                while j < lines.len() && (lines[j].is_empty() || lines[j].starts_with('#')) {
                    j += 1;
                }
                if j < lines.len() {
                    variants.push(Variant {
                        bandwidth: bw,
                        width: w,
                        height: h,
                        url: net::resolve_url(&base, lines[j]),
                        audio_group,
                    });
                    i = j;
                }
            }
            i += 1;
        }

        if variants.is_empty() {
            return Err("HLS master playlist had no playable variants.".into());
        }

        // Pick the best variant for phone playback:
        // Prefer <= 480p (native 854x480 with 1:1 NEON -> locked 24.00 fps on Cortex-A53),
        // falling back to <= 720p, otherwise lowest bandwidth variant.
        variants.sort_by_key(|v| (v.height, v.bandwidth));
        let chosen = variants
            .iter()
            .rfind(|v| v.height > 0 && v.height <= 480)
            .or_else(|| variants.iter().rfind(|v| v.height > 0 && v.height <= 720))
            .or_else(|| variants.first())
            .unwrap()
            .clone();

        let quality_label = if chosen.height > 0 {
            format!("{}p", chosen.height)
        } else {
            "Auto".to_string()
        };

        let video = fetch_media_playlist(&chosen.url, referer)?;
        let audio = if let Some(ref gid) = chosen.audio_group {
            if let Some((_, aurl)) = audio_groups.iter().find(|(g, _)| g == gid) {
                fetch_media_playlist(aurl, referer).ok()
            } else {
                None
            }
        } else {
            None
        };

        Ok(ResolvedHls {
            video,
            audio,
            quality_label,
        })
    } else {
        let video = parse_media_playlist(&text, &base)?;
        Ok(ResolvedHls {
            video,
            audio: None,
            quality_label: "Auto".to_string(),
        })
    }
}

fn fetch_media_playlist(url: &str, referer: &str) -> Result<MediaPlaylist, String> {
    let hdrs = [("Referer", referer), ("User-Agent", net::SAFARI_UA)];
    let resp = net::get_timeout(url, &hdrs, 20)
        .map_err(|e| format!("Media playlist error: {e}"))?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("Media playlist returned HTTP {}", resp.status));
    }
    parse_media_playlist(&resp.text(), &resp.final_url)
}

fn parse_media_playlist(text: &str, base: &str) -> Result<MediaPlaylist, String> {
    let mut init_url = None;
    let mut segments = Vec::new();
    let mut cur_dur_ms: u32 = 4000;
    let mut start_ms: u32 = 0;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            if let Some(uri) = attr_quoted(attrs, "URI") {
                init_url = Some(net::resolve_url(base, &uri));
            }
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let num = rest.split(',').next().unwrap_or("4").trim();
            if let Ok(sec) = num.parse::<f64>() {
                cur_dur_ms = (sec * 1000.0).round().max(100.0) as u32;
            }
        } else if !line.starts_with('#') {
            segments.push(Segment {
                url: net::resolve_url(base, line),
                duration_ms: cur_dur_ms,
                start_ms,
            });
            start_ms = start_ms.saturating_add(cur_dur_ms);
        }
    }

    if segments.is_empty() {
        return Err("Media playlist contained no segments.".into());
    }

    Ok(MediaPlaylist {
        init_url,
        segments,
        total_ms: start_ms,
    })
}

fn attr_quoted(attrs: &str, key: &str) -> Option<String> {
    let pat = format!("{key}=\"");
    let pos = attrs.find(&pat)?;
    let rest = &attrs[pos + pat.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn attr_num(attrs: &str, key: &str) -> Option<u64> {
    let pat = format!("{key}=");
    let pos = attrs.find(&pat)?;
    let rest = &attrs[pos + pat.len()..];
    let tok = rest.split(',').next()?.trim();
    tok.parse().ok()
}

fn attr_res(attrs: &str) -> Option<(u32, u32)> {
    let pat = "RESOLUTION=";
    let pos = attrs.find(pat)?;
    let rest = &attrs[pos + pat.len()..];
    let tok = rest.split(',').next()?.trim();
    let (w, h) = tok.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}
