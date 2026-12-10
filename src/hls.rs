use std::collections::HashMap;

use std::fs;

use anyhow::{bail, Result};
use base64::Engine as _;
use regex::Regex;
use sha2::{Digest, Sha256};
use url::Url;

pub const MOUFLON_URI_TAG: &str = "#EXT-X-MOUFLON:URI:";

/// Stripchat obfuscates some playlists ("Mouflon v2"). The master playlist
/// offers a public key name; this list maps it to the key that decodes the
/// segment names.
const MOUFLON_KEYS: [(&str, &str); 11] = [
    ("Zokee2OhPh9kugh4", "Quean4cai9boJa5a"),
    ("Zeechoej4aleeshi", "ubahjae7goPoodi6"),
    ("Ook7quaiNgiyuhai", "EQueeGh2kaewa3ch"),
    ("Fq6m2TO2ZeBkRPm9", "xb6di1NF9EFXHUwb"),
    ("GrRncsoByZmsiT6L", "NigHYyOD9l4rvAEb"),
    ("1Dzcc6OjP73LKbtI", "Y64UVwX5RrIWnOLp"),
    ("N2oLovTIXb0o28Uj", "ABE7Sj8jh3oPM2ae"),
    ("NTK9aqcLmNFMWrpQ", "tOcYOap4Ty1l9Jzb"),
    ("7uUnbD0jMCB9GH32", "lzCQ6QBTnLpB0zMF"),
    ("Ohi7eTRBpkAuML0l", "kExe29N2sLFrHGqu"),
    ("OLzu7QlySkG2fVRn", "CsovScFH9VirSJ4Z"),
];

#[derive(Clone, Debug)]
pub struct MouflonKey {
    pub scheme: String,
    pub pkey: String,
    pub pdkey: String,
}

#[derive(Clone, Debug)]
pub struct Variant {
    pub url: String,
    pub height: u32,
    pub bandwidth: u64,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Segment {
    pub seq: u64,
    pub url: String,
    /// (start, length) for EXT-X-BYTERANGE.
    pub range: Option<(u64, u64)>,
}

#[derive(Clone, Debug)]
pub struct MediaPlaylist {
    pub target_duration: f64,
    pub segments: Vec<Segment>,
    /// The init segment of a fragmented MP4 stream (`EXT-X-MAP`).
    pub map: Option<Segment>,
    pub end: bool,
    pub encrypted: bool,
}

pub fn join(base: &str, uri: &str) -> String {
    if uri.starts_with("http://") || uri.starts_with("https://") {
        return uri.to_string();
    }
    if !base.starts_with("http://") && !base.starts_with("https://") {
        let parent = std::path::Path::new(base)
            .parent()
            .map(|path| path.to_path_buf())
            .unwrap_or_default();
        return parent.join(uri).to_string_lossy().to_string();
    }
    Url::parse(base)
        .ok()
        .and_then(|base_url| base_url.join(uri).ok())
        .map(|url| url.to_string())
        .unwrap_or_else(|| uri.to_string())
}

/// Pick the first offered Mouflon key that this build knows.
pub fn mouflon_key(master: &str) -> Result<Option<MouflonKey>> {
    let pattern = Regex::new(r"#EXT-X-MOUFLON:PSCH:(\w+):(\w+)")
        .expect("valid mouflon regex");
    let keys = load_mouflon_keys();
    let mut offered = false;
    for capture in pattern.captures_iter(master) {
        offered = true;
        let scheme = capture[1].to_string();
        let pkey = capture[2].to_string();
        if let Some((_, pdkey)) = keys.iter().find(|(name, _)| *name == pkey) {
            return Ok(Some(MouflonKey {
                scheme,
                pkey,
                pdkey: pdkey.clone(),
            }));
        }
    }
    if offered {
        bail!("this stream uses a new Mouflon key - update the key list");
    }
    Ok(None)
}

/// Public keys from the app, plus any newer ones saved by `refresh_mouflon_keys`.
fn load_mouflon_keys() -> Vec<(String, String)> {
    let mut keys: Vec<(String, String)> = MOUFLON_KEYS
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect();
    let Ok(text) = fs::read_to_string("mouflon_keys.json") else {
        return keys;
    };
    let Ok(extra) = serde_json::from_str::<std::collections::HashMap<String, String>>(&text)
    else {
        return keys;
    };
    for (name, value) in extra {
        if !keys.iter().any(|(known, _)| *known == name) {
            keys.push((name, value));
        }
    }
    keys
}

/// Replace the obfuscated segment names of a Mouflon media playlist.
pub fn decode_mouflon(text: &str, pdkey: &str) -> String {
    let digest = Sha256::digest(pdkey.as_bytes());
    let mut out = String::new();
    let mut pending: Option<String> = None;
    for line in text.lines() {
        if let Some(uri) = line.strip_prefix(MOUFLON_URI_TAG) {
            let parts: Vec<&str> = uri.split('_').collect();
            let encoded = if parts.len() >= 2 {
                parts[parts.len() - 2]
            } else {
                ""
            };
            if let Some(decoded) = decode_mouflon_name(encoded, &digest) {
                let replaced = uri.replace(encoded, &decoded);
                pending = replaced
                    .splitn(5, '/')
                    .nth(4)
                    .map(str::to_string)
                    .or(Some(decoded));
            } else {
                pending = None;
            }
            out.push_str(line);
        } else if line.ends_with("media.mp4") {
            match pending.take() {
                Some(name) => out.push_str(&line.replace("media.mp4", &name)),
                None => out.push_str(line),
            }
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

fn decode_mouflon_name(encoded: &str, digest: &[u8]) -> Option<String> {
    let reversed: String = encoded.chars().rev().filter(|ch| *ch != '=').collect();
    let raw = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(reversed.as_bytes())
        .ok()?;
    let plain: Vec<u8> = raw
        .iter()
        .zip(digest.iter().cycle())
        .map(|(byte, key)| byte ^ key)
        .collect();
    String::from_utf8(plain).ok()
}

pub fn parse_variants(text: &str, base: &str) -> Vec<Variant> {
    let attr = Regex::new(r#"([A-Z0-9-]+)=("[^"]*"|[^,]*)"#).expect("valid regex");
    let lines: Vec<&str> = text.lines().collect();
    let mut variants = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if !line.starts_with("#EXT-X-STREAM-INF:") {
            continue;
        }
        let mut height = 0u32;
        let mut bandwidth = 0u64;
        let mut name = String::new();
        for cap in attr.captures_iter(line) {
            let key = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let value = cap
                .get(2)
                .map(|m| m.as_str().trim_matches('"'))
                .unwrap_or("");
            match key {
                "RESOLUTION" => {
                    if let Some(h) = value.split('x').nth(1) {
                        height = h.parse().unwrap_or(0);
                    }
                }
                "BANDWIDTH" => bandwidth = value.parse().unwrap_or(0),
                "NAME" => name = value.to_string(),
                _ => {}
            }
        }
        let uri = lines[index + 1..]
            .iter()
            .map(|line| line.trim())
            .find(|line| !line.is_empty() && !line.starts_with('#'));
        let Some(uri) = uri else { continue };
        if name.is_empty() {
            name = if height > 0 {
                format!("{height}p")
            } else {
                "auto".into()
            };
        }
        variants.push(Variant {
            url: join(base, uri),
            height,
            bandwidth,
            name,
        });
    }
    variants
}

pub fn pick_variant<'a>(
    variants: &'a [Variant],
    quality: &str,
) -> anyhow::Result<Option<&'a Variant>> {
    if variants.is_empty() {
        return Ok(None);
    }
    let usable: Vec<&Variant> = variants
        .iter()
        .filter(|v| v.height > 0 || v.bandwidth > 0)
        .collect();
    let pool: Vec<&Variant> = if usable.is_empty() {
        variants.iter().collect()
    } else {
        usable
    };
    let quality = quality.trim().to_lowercase();
    let ranked = |v: &&Variant| (v.height, v.bandwidth);
    match quality.as_str() {
        "best" | "max" | "source" => Ok(pool.iter().copied().max_by_key(ranked)),
        "worst" | "min" => Ok(pool.iter().copied().min_by_key(|v| {
            let height = if v.height == 0 { u32::MAX } else { v.height };
            let bandwidth = if v.bandwidth == 0 { u64::MAX } else { v.bandwidth };
            (height, bandwidth)
        })),
        other => {
            let digits = other.trim_end_matches('p');
            let Ok(target) = digits.parse::<i64>() else {
                bail!("quality must be best, worst, or a height such as 720p");
            };
            Ok(pool.iter().copied().min_by_key(|v| {
                ((v.height as i64 - target).abs(), -(v.height as i64))
            }))
        }
    }
}

pub fn is_live(text: &str) -> bool {
    let upper = text.to_uppercase();
    upper.contains("#EXTM3U")
        && upper.contains("#EXTINF")
        && !upper.contains("#EXT-X-ENDLIST")
        && !upper.contains("#EXT-X-PLAYLIST-TYPE:VOD")
        && !upper.contains("MOUFLON-ADVERT")
}

pub fn media_sequence(text: &str) -> u64 {
    text.lines()
        .find_map(|line| line.trim().strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
}

pub fn parse_media(text: &str, base: &str) -> MediaPlaylist {
    let mut playlist = MediaPlaylist {
        target_duration: 4.0,
        segments: Vec::new(),
        map: None,
        end: false,
        encrypted: false,
    };
    let mut byte_range: Option<(u64, Option<u64>)> = None;
    let mut last_end: HashMap<String, u64> = HashMap::new();
    let sequence = media_sequence(text);

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            playlist.target_duration = value.trim().parse().unwrap_or(4.0);
        } else if line == "#EXT-X-ENDLIST" {
            playlist.end = true;
        } else if let Some(value) = line.strip_prefix("#EXT-X-KEY:") {
            if !value.contains("METHOD=NONE") {
                playlist.encrypted = true;
            }
        } else if let Some(value) = line.strip_prefix("#EXT-X-MAP:") {
            let attr = |name: &str| {
                value.split(',').find_map(|part| {
                    part.trim()
                        .strip_prefix(name)
                        .and_then(|rest| rest.strip_prefix("=\""))
                        .and_then(|rest| rest.split('"').next())
                })
            };
            if let Some(uri) = attr("URI") {
                let range = attr("BYTERANGE").and_then(parse_range);
                playlist.map = Some(Segment {
                    seq: 0,
                    url: join(base, uri),
                    range,
                });
            }
        } else if let Some(value) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let mut parts = value.split('@');
            let length = parts.next().unwrap_or("0").trim().parse().unwrap_or(0);
            let offset = parts.next().and_then(|v| v.trim().parse().ok());
            byte_range = Some((length, offset));
        } else if !line.starts_with('#') {
            let url = join(base, line);
            let mut range = None;
            if let Some((length, offset)) = byte_range.take() {
                let start = offset.unwrap_or_else(|| *last_end.get(&url).unwrap_or(&0));
                last_end.insert(url.clone(), start + length);
                range = Some((start, length));
            }
            let seq = sequence + playlist.segments.len() as u64;
            playlist.segments.push(Segment { seq, url, range });
        }
    }

    playlist
}

fn parse_range(value: &str) -> Option<(u64, u64)> {
    let mut parts = value.split('@');
    let length = parts.next()?.trim().parse().ok()?;
    let start = parts.next().unwrap_or("0").trim().parse().ok()?;
    Some((start, length))
}

pub fn summary(variants: &[Variant], chosen: Option<&Variant>) -> String {
    let names: Vec<String> = variants.iter().map(|v| v.name.clone()).collect();
    let mut text = if names.is_empty() {
        "single playlist".to_string()
    } else {
        names.join(", ")
    };
    if let Some(chosen) = chosen {
        text.push_str(&format!("  (chosen: {})", chosen.name));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASTER: &str = "#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=720x1280,NAME=source\n\
/media/stream.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=480x854,NAME=480p\n\
/media/stream_480.m3u8\n";

    const MEDIA: &str = "#EXTM3U\n\
#EXT-X-VERSION:6\n\
#EXT-X-TARGETDURATION:4\n\
#EXT-X-MEDIA-SEQUENCE:42\n\
#EXTINF:4.0,\n\
seg42.ts\n\
#EXTINF:4.0,\n\
seg43.ts\n\
";

    #[test]
    fn parses_and_picks_variants() {
        let variants = parse_variants(MASTER, "https://cdn.example/hls/master.m3u8");
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0].height, 1280);
        let best = pick_variant(&variants, "best").unwrap().unwrap();
        assert_eq!(best.name, "source");
        let low = pick_variant(&variants, "480p").unwrap().unwrap();
        assert_eq!(low.height, 854);
        assert!(pick_variant(&variants, "4k").is_err());
    }

    #[test]
    fn parses_live_media() {
        let media = parse_media(MEDIA, "https://cdn.example/live/index.m3u8");
        assert_eq!(media.segments.len(), 2);
        assert_eq!(media.segments[0].seq, 42);
        assert_eq!(media.segments[1].seq, 43);
        assert!(!media.end);
        assert!(is_live(MEDIA));
        assert!(!is_live("#EXTM3U\n#EXT-X-ENDLIST\n"));
        assert!(!is_live("#EXTM3U\n#EXT-X-MOUFLON-ADVERT\n#EXT-X-ENDLIST\n"));
        assert!(!is_live("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n"));
    }

    #[test]
    fn finds_a_known_mouflon_key() {
        let master = "#EXTM3U\n#EXT-X-MOUFLON:PSCH:abcdef:Zokee2OhPh9kugh4\n";
        let key = mouflon_key(master).unwrap().unwrap();
        assert_eq!(key.scheme, "abcdef");
        assert_eq!(key.pdkey, "Quean4cai9boJa5a");
        assert!(mouflon_key("#EXTM3U\n").unwrap().is_none());
        assert!(mouflon_key("#EXT-X-MOUFLON:PSCH:abcdef:unknown\n").is_err());
    }

    #[test]
    fn decodes_mouflon_segment_names() {
        let pdkey = "Quean4cai9boJa5a";
        let name = "part-0001.ts";
        let digest = Sha256::digest(pdkey.as_bytes());
        let xored: Vec<u8> = name
            .bytes()
            .zip(digest.iter().cycle())
            .map(|(byte, key)| byte ^ key)
            .collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(xored);
        let reversed: String = encoded.trim_end_matches('=').chars().rev().collect();
        let text = format!(
            "#EXTM3U\n{MOUFLON_URI_TAG}/a/b/c/prefix_{reversed}_tail\nmedia.mp4\n"
        );
        let decoded = decode_mouflon(&text, pdkey);
        assert!(decoded.contains(name), "{decoded}");
        assert!(!decoded.lines().any(|line| line == "media.mp4"));
    }

    #[test]
    fn parses_the_init_segment() {
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"100@0\"\n#EXTINF:2,\nseg1.m4s\n";
        let media = parse_media(text, "https://cdn.example/live/index.m3u8");
        let map = media.map.expect("an init segment");
        assert_eq!(map.range, Some((0, 100)));
        assert!(map.url.ends_with("/live/init.mp4"));
    }

    #[test]
    fn parses_byte_ranges() {
        let text = "#EXTM3U\n#EXTINF:4,\n#EXT-X-BYTERANGE:100@0\npart.ts\n\
#EXTINF:4,\n#EXT-X-BYTERANGE:50\npart.ts\n";
        let media = parse_media(text, "https://cdn.example/live.m3u8");
        assert_eq!(media.segments[0].range, Some((0, 100)));
        assert_eq!(media.segments[1].range, Some((100, 50)));
    }
}
