use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::api::{self, Room};
use crate::hls::{self, Segment};
use crate::log;
use crate::options::Options;

pub const MAX_MARKER: &str = "maximum time reached";

/// First pause after a failed playlist read, then doubles up to the cap.
const RETRY_FIRST: f64 = 2.0;
const RETRY_MAX: f64 = 30.0;
/// Give up on a silent playlist only after this long, then close the file.
const PLAYLIST_PATIENCE: Duration = Duration::from_secs(10 * 60);

/// Problems seen while a recording was written. The Library reads this
/// summary from the sidecar and marks the recording.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct RecordingHealth {
    #[serde(default)]
    pub missed_segments: u32,
    #[serde(default)]
    pub failed_segments: u32,
}

impl RecordingHealth {
    pub fn any(self) -> bool {
        self.missed_segments > 0 || self.failed_segments > 0
    }
}

/// `<name>.health.json` sits next to `<name>.mp4` or `<name>.ts`.
pub fn health_path(video: &Path) -> PathBuf {
    video.with_extension("health.json")
}

/// Only recordings with a problem get a sidecar, so a clean folder stays clean.
pub fn write_health(video: &Path, health: RecordingHealth) -> std::io::Result<()> {
    let text = serde_json::to_string(&health)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err))?;
    std::fs::write(health_path(video), text)
}

pub fn read_health(video: &Path) -> RecordingHealth {
    std::fs::read_to_string(health_path(video))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Download the live playlist until it ends or the user stops it.
///
/// Segments are fetched by a bounded pool (one semaphore, `--connections`
/// permits), and each byte is appended to the file as soon as its turn comes.
/// At most one sliding-window of segments sits in memory, never the whole run.
pub async fn record(room: &Room, opts: &Options) -> Result<Option<PathBuf>> {
    let playlist = room
        .playlist
        .clone()
        .context("no live playlist for this room")?;
    let client = api::client(opts)?;
    let safe = sanitize(&room.username);
    let dir = opts.out.join(&safe);
    tokio::fs::create_dir_all(&dir).await?;

    let stop_flag = Arc::new(AtomicBool::new(false));
    {
        let flag = Arc::clone(&stop_flag);
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                flag.store(true, Ordering::Relaxed);
            }
        });
    }
    let stop_file = std::env::var("STRIPCHAT_STOP_FILE").ok();

    let started = Instant::now();
    let mut file_started = Instant::now();
    let mut part_path = new_path(&dir, &safe);
    let mut file = open(&part_path).await?;
    let mut finished: Vec<(PathBuf, RecordingHealth)> = Vec::new();
    let mut fmp4 = false;
    let mut needs_init = true;
    let semaphore = Arc::new(Semaphore::new(opts.connections));

    let mut next_seq: Option<u64> = None;
    let mut target = 4.0f64;
    let mut pending: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let mut file_bytes = 0u64;
    let mut file_segments = 0u64;
    let mut total_segments = 0u64;
    let mut last_growth = Instant::now();
    let mut failures = 0u32;
    let mut missed_segments = 0u32;
    let mut failed_seqs: HashSet<u64> = HashSet::new();
    let mut init_failures = 0u32;
    let mut init_waiting_since: Option<Instant> = None;
    let mut answered_at = Instant::now();
    let mut last_logged = 0u64;

    loop {
        if stop_flag.load(Ordering::Relaxed)
            || stop_file
                .as_deref()
                .is_some_and(|path| Path::new(path).exists())
        {
            break;
        }
        if let Some(max) = opts.max_minutes {
            if started.elapsed().as_secs_f64() >= max * 60.0 {
                log::line(&format!("{MAX_MARKER} ({max:.2} min) - stopping"));
                break;
            }
        }
        if let Some(limit) = opts.segment_minutes {
            if file_segments > 0
                && pending.is_empty()
                && file_started.elapsed().as_secs_f64() >= limit * 60.0
            {
                file.flush().await?;
                drop(file);
                // The closed file keeps its own gaps; the next one starts clean.
                let closed = RecordingHealth {
                    missed_segments,
                    failed_segments: failed_seqs
                        .iter()
                        .filter(|seq| **seq < next_seq.unwrap_or(0))
                        .count() as u32,
                };
                finished.push((part_path.clone(), closed));
                part_path = new_path(&dir, &safe);
                file = open(&part_path).await?;
                file_started = Instant::now();
                file_bytes = 0;
                file_segments = 0;
                needs_init = true;
                missed_segments = 0;
                failed_seqs.clear();
                log::line("starting a new file");
            }
        }

        let text = match load_playlist(&client, &playlist).await {
            Some(text) => {
                failures = 0;
                answered_at = Instant::now();
                text
            }
            None => {
                failures += 1;
                if answered_at.elapsed() > PLAYLIST_PATIENCE {
                    log::warn("the playlist did not answer for ten minutes - ending the file");
                    break;
                }
                let delay = retry_delay(failures);
                log::warn(&format!(
                    "the playlist did not answer - retrying in {delay:.0}s"
                ));
                if !pause(&stop_flag, stop_file.as_deref(), delay).await {
                    break;
                }
                continue;
            }
        };

        if text.contains("#EXT-X-MOUFLON-ADVERT") {
            log::warn("the CDN switched to its advert loop - ending the file");
            break;
        }
        let text = match room.mouflon_key.as_deref() {
            Some(key) if text.contains(hls::MOUFLON_URI_TAG) => {
                hls::decode_mouflon(&text, key)
            }
            _ => text,
        };

        let media = hls::parse_media(&text, &playlist);
        if media.encrypted {
            bail!("this playlist is encrypted (AES-128); this recorder does not decrypt it");
        }
        if needs_init {
            if let Some(map) = &media.map {
                match download(&client, map, &format!("{}/", api::API_BASE)).await {
                    Ok(bytes) => {
                        file.write_all(&bytes).await?;
                        file_bytes += bytes.len() as u64;
                        fmp4 = true;
                        init_failures = 0;
                        init_waiting_since = None;
                    }
                    Err(err) => {
                        init_failures += 1;
                        let since = *init_waiting_since.get_or_insert_with(Instant::now);
                        if since.elapsed() > PLAYLIST_PATIENCE {
                            log::warn(
                                "the stream init segment did not answer for ten minutes - ending the file",
                            );
                            break;
                        }
                        let delay = retry_delay(init_failures);
                        log::warn(&format!(
                            "cannot read the stream init segment: {err} - retrying in {delay:.0}s"
                        ));
                        if !pause(&stop_flag, stop_file.as_deref(), delay).await {
                            break;
                        }
                        continue;
                    }
                }
            }
            needs_init = false;
        }
        if media.target_duration > 0.0 {
            target = media.target_duration;
        }
        if next_seq.is_none() {
            next_seq = media.segments.first().map(|segment| segment.seq);
            if let Some(seq) = next_seq {
                log::line(&format!("recording from segment {seq}"));
            }
        }

        let from = next_seq.unwrap_or(0);
        let new_segments: Vec<Segment> = media
            .segments
            .iter()
            .filter(|segment| segment.seq >= from && !pending.contains_key(&segment.seq))
            .cloned()
            .collect();
        if !new_segments.is_empty() {
            last_growth = Instant::now();
        }

        let mut set = JoinSet::new();
        for segment in new_segments {
            let client = client.clone();
            let permits = Arc::clone(&semaphore);
            let referer = format!("{}/", api::API_BASE);
            set.spawn(async move {
                let _permit = permits.acquire_owned().await;
                (segment.seq, download(&client, &segment, &referer).await)
            });
        }
        while let Some(result) = set.join_next().await {
            match result {
                Ok((seq, Ok(bytes))) => {
                    failed_seqs.remove(&seq);
                    pending.insert(seq, bytes);
                }
                Ok((seq, Err(err))) => {
                    failed_seqs.insert(seq);
                    log::warn(&format!("a segment failed: {err}"));
                }
                Err(err) => {
                    log::warn(&format!("a segment task failed: {err}"));
                }
            }
        }

        // If the window moved past the next segment, it will never arrive. Jump
        // forward instead of holding every later segment in memory forever.
        if let (Some(next), Some(first)) =
            (next_seq, media.segments.first().map(|segment| segment.seq))
        {
            if first > next && !pending.contains_key(&next) {
                missed_segments = missed_segments
                    .saturating_add((first - next).min(u32::MAX as u64) as u32);
                log::warn(&format!("missed segment {next} - continuing from {first}"));
                next_seq = Some(first);
                pending.retain(|seq, _| *seq >= first);
                failed_seqs.retain(|seq| *seq >= first);
                last_growth = Instant::now();
            }
        }

        // Append only a contiguous run, so a slow segment cannot reorder the file.
        while let Some(bytes) = next_seq.and_then(|seq| pending.remove(&seq)) {
            file.write_all(&bytes).await?;
            next_seq = next_seq.map(|seq| seq + 1);
            file_bytes += bytes.len() as u64;
            file_segments += 1;
            total_segments += 1;
        }
        if total_segments >= last_logged + 10 {
            log::line(&format!(
                "{total_segments} segments, {:.1} MB",
                file_bytes as f64 / 1e6
            ));
            last_logged = total_segments;
        }

        if media.end {
            break;
        }
        if last_growth.elapsed() > Duration::from_secs(120) {
            log::warn("the playlist stopped growing for two minutes - ending the file");
            break;
        }
        let wait = (target / 2.0).clamp(1.0, 5.0);
        tokio::time::sleep(Duration::from_secs_f64(wait)).await;
    }

    file.flush().await?;
    drop(file);
    finished.push((
        part_path,
        RecordingHealth {
            missed_segments,
            failed_segments: failed_seqs.len() as u32,
        },
    ));
    finish_files(finished, fmp4, opts)
}

/// The pause after a failed read: 2, 4, 8, 16, then 30 seconds.
fn retry_delay(failures: u32) -> f64 {
    let step = 2f64.powi(failures.saturating_sub(1).min(4) as i32);
    (RETRY_FIRST * step).min(RETRY_MAX)
}

/// Sleep in one second steps, so a stop request is not missed during a retry.
async fn pause(stop: &AtomicBool, stop_file: Option<&str>, seconds: f64) -> bool {
    let mut left = seconds.max(0.0);
    while left > 0.0 {
        if stop.load(Ordering::Relaxed)
            || stop_file.is_some_and(|path| Path::new(path).exists())
        {
            return false;
        }
        let step = left.min(1.0);
        tokio::time::sleep(Duration::from_secs_f64(step)).await;
        left -= step;
    }
    true
}

async fn load_playlist(client: &Client, playlist: &str) -> Option<String> {
    if playlist.starts_with("http://") || playlist.starts_with("https://") {
        api::fetch_playlist(client, playlist).await
    } else {
        tokio::fs::read_to_string(playlist)
            .await
            .ok()
            .filter(|text| text.contains("#EXTM3U"))
    }
}

fn finish_files(
    paths: Vec<(PathBuf, RecordingHealth)>,
    fmp4: bool,
    opts: &Options,
) -> Result<Option<PathBuf>> {
    let mut last = None;
    for (path, health) in paths {
        let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        if size == 0 {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        log::line(&format!(
            "stopped: {} ({:.1} MB)",
            path.display(),
            size as f64 / 1e6
        ));
        let fallback = path.with_extension(if fmp4 { "mp4" } else { "ts" });
        let saved = if opts.mp4 {
            let target = path.with_extension("mp4");
            match remux(&path, &target, opts) {
                Ok(mp4) => {
                    log::line(&format!("saved {}", mp4.display()));
                    if fmp4 || opts.delete_ts {
                        let _ = std::fs::remove_file(&path);
                    } else {
                        let _ = std::fs::rename(&path, &fallback);
                    }
                    mp4
                }
                Err(err) => {
                    log::warn(&format!(
                        "remux failed: {err} - the raw recording is intact"
                    ));
                    if fallback != path {
                        let _ = std::fs::remove_file(&fallback);
                        let _ = std::fs::rename(&path, &fallback);
                    }
                    fallback
                }
            }
        } else {
            if fallback != path {
                match std::fs::rename(&path, &fallback) {
                    Ok(()) => fallback,
                    Err(_) => path.clone(),
                }
            } else {
                path.clone()
            }
        };
        if health.any() {
            if let Err(err) = write_health(&saved, health) {
                log::warn(&format!("cannot save the recording health: {err}"));
            }
        }
        last = Some(saved);
    }
    Ok(last)
}

async fn download(client: &Client, segment: &Segment, referer: &str) -> Result<Vec<u8>> {
    if segment.url.starts_with("http://") || segment.url.starts_with("https://") {
        let mut request = client
            .get(&segment.url)
            .header("Referer", referer)
            .header("Accept", "*/*");
        if let Some((start, length)) = segment.range {
            let end = start + length.saturating_sub(1);
            request = request.header("Range", format!("bytes={start}-{end}"));
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("cannot fetch {}", segment.url))?;
        if !response.status().is_success() {
            bail!("segment answered HTTP {}", response.status());
        }
        Ok(response.bytes().await?.to_vec())
    } else {
        let mut bytes = tokio::fs::read(&segment.url)
            .await
            .with_context(|| format!("cannot read {}", segment.url))?;
        if let Some((start, length)) = segment.range {
            let start = start as usize;
            let end = (start + length as usize).min(bytes.len());
            bytes = if start <= bytes.len() {
                bytes[start..end].to_vec()
            } else {
                Vec::new()
            };
        }
        Ok(bytes)
    }
}

fn remux(source: &Path, target: &Path, opts: &Options) -> Result<PathBuf> {
    let status = std::process::Command::new(&opts.ffmpeg)
        .arg("-y")
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(source)
        .arg("-c")
        .arg("copy")
        .arg("-movflags")
        .arg("+faststart")
        .arg(target)
        .status()
        .context("could not start ffmpeg")?;
    if !status.success() {
        bail!("ffmpeg exited with {status}");
    }
    Ok(target.to_path_buf())
}

async fn open(path: &Path) -> Result<tokio::fs::File> {
    Ok(tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?)
}

fn new_path(dir: &Path, safe: &str) -> PathBuf {
    let stamp = chrono::Local::now()
        .format("%Y%m%d_%H%M%S_%3f")
        .to_string();
    dir.join(format!("{safe}_{stamp}.part"))
}

fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.trim_matches('_').is_empty() {
        "stream".into()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::{load_playlist, pause, retry_delay};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;

    #[test]
    fn names_the_health_file_after_the_recording() {
        assert_eq!(
            super::health_path(Path::new("a.mp4")),
            PathBuf::from("a.health.json")
        );
        assert_eq!(
            super::health_path(Path::new("a.ts")),
            PathBuf::from("a.health.json")
        );
    }

    #[test]
    fn reads_a_health_summary_and_defaults_to_complete() {
        let dir = std::env::temp_dir().join(format!("stripchat-health-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let video = dir.join("rec.mp4");
        std::fs::write(&video, b"x").expect("write video");
        assert!(!super::read_health(&video).any());
        super::write_health(
            &video,
            super::RecordingHealth {
                missed_segments: 2,
                failed_segments: 5,
            },
        )
        .expect("write health");
        let health = super::read_health(&video);
        assert_eq!(health.missed_segments, 2);
        assert_eq!(health.failed_segments, 5);
        assert_eq!(super::health_path(&video), dir.join("rec.health.json"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn grows_the_retry_pause_up_to_the_cap() {
        assert_eq!(retry_delay(1), 2.0);
        assert_eq!(retry_delay(2), 4.0);
        assert_eq!(retry_delay(3), 8.0);
        assert_eq!(retry_delay(4), 16.0);
        assert_eq!(retry_delay(5), 30.0);
        assert_eq!(retry_delay(60), 30.0);
    }

    #[tokio::test]
    async fn a_stop_request_ends_a_retry_pause() {
        let stop = AtomicBool::new(true);
        let started = std::time::Instant::now();
        assert!(!pause(&stop, None, 30.0).await);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_stop_file_ends_a_retry_pause() {
        let dir = std::env::temp_dir().join(format!("stripchat-stop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let file = dir.join("stop");
        std::fs::write(&file, b"1").expect("write stop");
        let stop = AtomicBool::new(false);
        let started = std::time::Instant::now();
        assert!(!pause(&stop, file.to_str(), 30.0).await);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reads_a_local_playlist_only_when_it_is_one() {
        let dir = std::env::temp_dir().join(format!("stripchat-playlist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let good = dir.join("good.m3u8");
        std::fs::write(&good, "#EXTM3U\n#EXT-X-TARGETDURATION:4\n").expect("write good");
        let bad = dir.join("bad.m3u8");
        std::fs::write(&bad, "not a playlist").expect("write bad");
        let client = reqwest::Client::new();
        assert!(load_playlist(&client, good.to_str().expect("path"))
            .await
            .is_some());
        assert!(load_playlist(&client, bad.to_str().expect("path"))
            .await
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
