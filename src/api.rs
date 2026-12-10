use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use reqwest::Client;
use serde_json::Value;
use url::Url;

use crate::hls::{self, MouflonKey, Variant};
use crate::options::{Options, USER_AGENT};

pub const API_BASE: &str = "https://stripchat.com";
const ADVERT_STATUS: &str = "advert/preview only";
const LIVE_STATUSES: [&str; 2] = ["public", "groupShow"];
const MASTER_HOST: &str = "edge-hls.doppiocdn.com";
const MOUFLON_KEYS_URL: &str =
    "https://raw.githubusercontent.com/kesamom/stripchat_mouflon/main/stripchat_mouflon_keys.json";
const MOUFLON_KEYS_FILE: &str = "mouflon_keys.json";

// Paths on stripchat.com that are site sections, not model profiles.
const RESERVED: [&str; 22] = [
    "api", "girls", "guys", "couples", "trans", "tags", "search", "auth", "login",
    "signup", "register", "settings", "support", "blog", "faq", "terms", "privacy",
    "dmca", "apps", "models", "stories", "contest",
];

#[derive(Clone, Debug, Default)]
pub struct Room {
    pub username: String,
    pub model_id: Option<u64>,
    pub stream_name: Option<String>,
    pub is_live: bool,
    pub status: Option<String>,
    pub playlist: Option<String>,
    pub variants: Vec<Variant>,
    pub server: Option<String>,
    pub mouflon_key: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ModelInfo {
    pub id: u64,
    pub username: String,
    pub status: String,
    pub live: bool,
}

impl Room {
    pub fn advert(&self) -> bool {
        self.status.as_deref() == Some(ADVERT_STATUS)
    }

    pub fn label(&self) -> String {
        if self.is_live {
            "LIVE".into()
        } else if self.advert() {
            format!("ADVERT/PREVIEW ({ADVERT_STATUS})")
        } else {
            format!("OFFLINE ({})", self.status.as_deref().unwrap_or("off"))
        }
    }
}

/// The site serves the master playlist from the numeric model id. For every
/// model tested the stream name equals the model id.
pub fn master_url(model_id: u64) -> String {
    format!("https://{MASTER_HOST}/hls/{model_id}/master/{model_id}_auto.m3u8")
}

pub fn client(opts: &Options) -> Result<Client> {
    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(opts.timeout))
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .context("could not build the HTTP client")
}

pub struct Fetch {
    pub status: u16,
    pub body: String,
}

pub async fn get(
    client: &Client,
    url: &str,
    referer: Option<&str>,
    accept: &str,
) -> Result<Fetch> {
    let mut request = client
        .get(url)
        .header("Accept", accept)
        .header("Accept-Language", "en-US,en;q=0.9");
    if let Some(referer) = referer {
        request = request.header("Referer", referer);
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("network error talking to {url}"))?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    Ok(Fetch { status, body })
}

pub async fn fetch_playlist(client: &Client, url: &str) -> Option<String> {
    let referer = format!("{API_BASE}/");
    match get(client, url, Some(&referer), "*/*").await {
        Ok(fetch) if fetch.status == 200 && fetch.body.contains("#EXTM3U") => Some(fetch.body),
        _ => None,
    }
}

enum Target {
    User(String),
    Url(String),
    File(String),
}

fn parse_target(raw: &str) -> Result<Target> {
    let value = raw.trim();
    if value.is_empty() {
        bail!("no target given");
    }
    if value.starts_with("http://") || value.starts_with("https://") {
        let path = value.split(['?', '#']).next().unwrap_or(value);
        if path.to_lowercase().ends_with(".m3u8") {
            return Ok(Target::Url(value.to_string()));
        }
        let parsed = Url::parse(value).context("that is not a valid URL")?;
        let host = parsed.host_str().unwrap_or("").to_lowercase();
        if !host.contains("stripchat") && !host.contains("strpst") {
            bail!(
                "'{host}' is not a Stripchat host. Pass a model username, a room URL, \
                 or a direct .m3u8 URL."
            );
        }
        let name = parsed
            .path_segments()
            .and_then(|mut segments| segments.find(|segment| !segment.is_empty()))
            .map(|segment| segment.trim_start_matches('@').to_string())
            .or_else(|| {
                parsed
                    .fragment()
                    .map(|fragment| fragment.trim_start_matches('!').trim_start_matches('/'))
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
            })
            .ok_or_else(|| anyhow!("that URL has no model name in it"))?;
        return Ok(Target::User(name));
    }
    let path = std::path::Path::new(value);
    if path.is_file() {
        return Ok(Target::File(value.to_string()));
    }
    if value.to_lowercase().ends_with(".m3u8") {
        bail!("'{value}' is not a local file and is not an http URL");
    }
    Ok(Target::User(value.trim_start_matches('@').to_string()))
}

/// Accept a model name, `@name` or a profile URL. Reject site sections and
/// playlist URLs, because those are not models to follow.
pub fn normalize_username(text: &str) -> Result<String> {
    let raw = text.trim();
    if raw.is_empty() {
        bail!("Enter a model name or profile URL.");
    }
    let name = if raw.starts_with("http://") || raw.starts_with("https://") {
        let pattern = Regex::new(r"(?i)stripchat\.com/(?:#!?/)?([^/?#\s]+)")
            .expect("valid profile regex");
        pattern
            .captures(raw)
            .and_then(|capture| capture.get(1))
            .map(|group| group.as_str().to_string())
            .ok_or_else(|| anyhow!("that URL has no model name in it"))?
    } else {
        raw.trim_start_matches('@').trim_end_matches('/').to_string()
    };
    let name = name.trim_start_matches('@').to_string();
    let valid = Regex::new(r"^[A-Za-z0-9_.-]{2,40}$").expect("valid name regex");
    if !valid.is_match(&name) {
        bail!("'{text}' is not a valid model name.");
    }
    if RESERVED.contains(&name.to_lowercase().as_str()) {
        bail!("'{name}' is a section of the site, not a model.");
    }
    Ok(name)
}

pub async fn resolve(target: &str, opts: &Options) -> Result<Room> {
    let client = client(opts)?;
    match parse_target(target)? {
        Target::User(name) => resolve_user(&client, &name, opts).await,
        Target::Url(url) => resolve_direct(&client, &url, opts).await,
        Target::File(path) => resolve_direct(&client, &path, opts).await,
    }
}

pub async fn model_id(client: &Client, username: &str) -> Result<u64> {
    let url = format!(
        "{API_BASE}/api/front/users/user-ids/{}",
        encode_path(username)
    );
    let referer = format!("{API_BASE}/");
    let fetch = get(
        client,
        &url,
        Some(&referer),
        "application/json, text/plain, */*",
    )
    .await?;
    match fetch.status {
        200..=299 => {}
        404 => bail!("no model named '{username}' (HTTP 404)"),
        429 => bail!("rate limited by Stripchat (HTTP 429) - slow down and retry"),
        code => bail!("Stripchat answered HTTP {code} for '{username}'"),
    }
    let payload: Value = serde_json::from_str(&fetch.body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| anyhow!("unreadable answer for '{username}'"))?;
    let id = payload.get("id").and_then(Value::as_u64).unwrap_or(0);
    if id == 0 {
        bail!("model '{username}' does not exist");
    }
    Ok(id)
}

fn model_info(fallback: &str, id: u64, data: &Value) -> ModelInfo {
    let status = data
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("offline")
        .to_string();
    let live = data
        .get("isLive")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && LIVE_STATUSES.contains(&status.as_str());
    ModelInfo {
        id,
        username: data
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or(fallback)
            .to_string(),
        status,
        live,
    }
}

/// Bulk live status. Models that the site does not return are omitted.
pub async fn statuses(client: &Client, ids: &[u64]) -> Result<Vec<ModelInfo>> {
    let mut result = Vec::new();
    for chunk in ids.chunks(50) {
        let query: Vec<String> = chunk
            .iter()
            .map(|id| format!("modelIds%5B%5D={id}"))
            .collect();
        let url = format!("{API_BASE}/api/front/models/list?{}", query.join("&"));
        let referer = format!("{API_BASE}/");
        let fetch = get(
            client,
            &url,
            Some(&referer),
            "application/json, text/plain, */*",
        )
        .await?;
        if fetch.status == 429 {
            bail!("rate limited by Stripchat (HTTP 429) - slow down and retry");
        }
        if !(200..300).contains(&fetch.status) {
            bail!("Stripchat status API answered HTTP {}", fetch.status);
        }
        let payload: Value =
            serde_json::from_str(&fetch.body).context("unreadable status answer")?;
        for model in payload
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let id = model.get("id").and_then(Value::as_u64).unwrap_or(0);
            if id > 0 {
                result.push(model_info("", id, model));
            }
        }
    }
    Ok(result)
}

async fn fetch_status(client: &Client, model_id: u64) -> Result<Value> {
    let url = format!("{API_BASE}/api/front/models/list?modelIds%5B%5D={model_id}");
    let referer = format!("{API_BASE}/");
    let fetch = get(
        client,
        &url,
        Some(&referer),
        "application/json, text/plain, */*",
    )
    .await?;
    if fetch.status == 429 {
        bail!("rate limited by Stripchat (HTTP 429) - slow down and retry");
    }
    if !(200..300).contains(&fetch.status) {
        bail!("Stripchat status API answered HTTP {}", fetch.status);
    }
    let payload: Value =
        serde_json::from_str(&fetch.body).context("unreadable status answer")?;
    let found = payload
        .get("models")
        .and_then(Value::as_array)
        .and_then(|models| {
            models
                .iter()
                .find(|model| model.get("id").and_then(Value::as_u64) == Some(model_id))
        })
        .cloned()
        .unwrap_or(Value::Null);
    Ok(found)
}

/// Fetch the community key list once when the site offers a new key.
async fn refresh_mouflon_keys(client: &Client) -> bool {
    let referer = format!("{API_BASE}/");
    let Ok(fetch) = get(
        client,
        MOUFLON_KEYS_URL,
        Some(&referer),
        "application/json",
    )
    .await
    else {
        return false;
    };
    if fetch.status != 200 {
        return false;
    }
    let Ok(payload) = serde_json::from_str::<Value>(&fetch.body) else {
        return false;
    };
    if !payload
        .as_object()
        .is_some_and(|object| !object.is_empty())
    {
        return false;
    }
    if let Ok(text) = serde_json::to_string_pretty(&payload) {
        let _ = std::fs::write(MOUFLON_KEYS_FILE, text);
    }
    true
}

async fn resolve_user(client: &Client, username: &str, opts: &Options) -> Result<Room> {
    let model_id = model_id(client, username).await?;
    let info = fetch_status(client, model_id).await?;
    let model = model_info(username, model_id, &info);
    let mut room = Room {
        username: model.username,
        model_id: Some(model_id),
        stream_name: Some(model_id.to_string()),
        is_live: model.live,
        status: Some(model.status),
        ..Default::default()
    };
    if !room.is_live {
        return Ok(room);
    }

    let master = master_url(model_id);
    let Some(master_text) = fetch_playlist(client, &master).await else {
        bail!(
            "'{}' reports live but the HLS master playlist did not answer - retry with --wait",
            room.username
        );
    };
    let variants = hls::parse_variants(&master_text, &master);
    if variants.is_empty() {
        bail!("'{}' has no playable HLS variant", room.username);
    }
    let chosen = hls::pick_variant(&variants, &opts.quality)?
        .cloned()
        .ok_or_else(|| anyhow!("no usable HLS variant for '{}'", room.username))?;

    let key = match hls::mouflon_key(&master_text) {
        Ok(key) => key,
        Err(err) => {
            if refresh_mouflon_keys(client).await {
                hls::mouflon_key(&master_text)?
            } else {
                return Err(err);
            }
        }
    };
    let mut media_url = chosen.url;
    if let Some(key) = &key {
        media_url.push(if media_url.contains('?') { '&' } else { '?' });
        media_url.push_str(&format!("psch={}&pkey={}", key.scheme, key.pkey));
    }
    let Some(text) = fetch_playlist(client, &media_url).await else {
        bail!(
            "'{}' reports live but the HLS playlist did not answer - retry with --wait",
            room.username
        );
    };

    room.variants = variants;
    room.server = host_of(&media_url);
    if !hls::is_live(&text) {
        room.is_live = false;
        room.status = Some(ADVERT_STATUS.into());
        return Ok(room);
    }
    if let Some(key) = &key {
        if text.contains(hls::MOUFLON_URI_TAG) {
            hls::decode_mouflon(&text, &key.pdkey);
        }
    }
    room.playlist = Some(media_url);
    room.mouflon_key = key.map(|MouflonKey { pdkey, .. }| pdkey);
    Ok(room)
}

async fn resolve_direct(client: &Client, value: &str, opts: &Options) -> Result<Room> {
    let is_file = std::path::Path::new(value).is_file();
    let (text, base) = if is_file {
        (
            std::fs::read_to_string(value)
                .with_context(|| format!("cannot read {value}"))?,
            value.to_string(),
        )
    } else {
        match fetch_playlist(client, value).await {
            Some(text) => (text, value.to_string()),
            None => bail!("'{value}' does not serve an HLS playlist"),
        }
    };

    let variants = hls::parse_variants(&text, &base);
    let (media_url, media_text) = if variants.is_empty() {
        (base.clone(), text)
    } else {
        let chosen = hls::pick_variant(&variants, &opts.quality)?
            .cloned()
            .ok_or_else(|| anyhow!("no usable variant"))?;
        let media = if is_file {
            text.clone()
        } else {
            fetch_playlist(client, &chosen.url)
                .await
                .ok_or_else(|| anyhow!("the chosen variant does not serve a playlist"))?
        };
        (chosen.url, media)
    };

    let mut room = Room {
        username: "stream".into(),
        server: host_of(&base).or_else(|| Some("local".into())),
        variants,
        stream_name: None,
        ..Default::default()
    };
    if !is_file && media_text.contains("#EXT-X-MOUFLON-ADVERT") {
        room.status = Some(ADVERT_STATUS.into());
        return Ok(room);
    }
    if !is_file && !hls::is_live(&media_text) {
        room.status = Some("VOD playlist (not live)".into());
        return Ok(room);
    }
    room.is_live = true;
    room.status = Some("playlist".into());
    room.playlist = Some(media_url);
    Ok(room)
}

fn host_of(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
}

fn encode_path(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_the_master_url_from_the_model_id() {
        assert_eq!(
            master_url(123456),
            "https://edge-hls.doppiocdn.com/hls/123456/master/123456_auto.m3u8"
        );
    }

    #[test]
    fn reads_a_model_from_a_hash_url() {
        match parse_target("https://stripchat.com/#!SomeModel").unwrap() {
            Target::User(name) => assert_eq!(name, "SomeModel"),
            _ => panic!("expected a model name"),
        }
    }

    #[test]
    fn normalizes_model_names() {
        assert_eq!(normalize_username(" @SomeModel ").unwrap(), "SomeModel");
        assert_eq!(
            normalize_username("https://ita.stripchat.com/SomeModel/profile")
                .unwrap(),
            "SomeModel"
        );
        assert!(normalize_username("a").is_err());
        assert!(normalize_username("girls").is_err());
        assert!(normalize_username("https://cdn.example/live.m3u8").is_err());
    }
}
