#!/usr/bin/env python3
"""stripchat-recorder - record a Stripchat live stream to disk with ffmpeg.

Standard library only. Requires ffmpeg (+ ffprobe) on PATH.

Usage:
    python stripchat_recorder.py <username|room-url> [options]
    python stripchat_recorder.py --check <username>
"""

from __future__ import annotations

import argparse
import atexit
import hashlib
import json
import os
import queue
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import deque
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path

PROG = "stripchat-recorder"
VERSION = "1.0.0"

# Exit codes used by --check and by a non-waiting recording attempt.
EXIT_OFFLINE = 3
EXIT_ADVERT = 4
# The one status text that means "the room may be live, the CDN served an
# advert/preview". Everything else (missing ENDLIST aside) is offline.
ADVERT_STATUS = "advert/preview only"

API_BASE = "https://stripchat.com"
CAM_API = API_BASE + "/api/front/v2/models/username/{}/cam"
USER_AGENT = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
    "(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
)
# .media is the current CDN domain; the others are kept as fallbacks.
HLS_HOSTS = ("edge-hls.doppiocdn.media", "edge-hls.doppiocdn.com", "edge-hls.strpst.com")
# Set once the JSON API refuses us; the public room page takes over for the run.
API_BLOCKED = False
HLS_SUFFIXES = ("_auto", "")
# A room that reports live but serves one looped clip: keep watching, but stop
# re-recording it at the same pace. The wait doubles up to this many seconds.
REPEAT_WAIT_MAX = 1800
# A 406/429 means the site is throttling this machine, not that the room is
# gone. In --wait mode, back off for minutes instead of spending a retry.
THROTTLE_WAIT = 300
THROTTLE_WAIT_MAX = 1800
# If the primary CDN serves a VOD, try one alternate host every this many
# seconds. This is deliberately much slower than the room poll: aliases are
# fallbacks for a disagreeing CDN, not another full lookup on every poll.
CDN_FALLBACK_WAIT = 600

# stream name -> (next alternate-host attempt, next host group index)
_cdn_fallback: dict[str, tuple[float, int]] = {}


# --------------------------------------------------------------------------- #
# errors / logging
# --------------------------------------------------------------------------- #


class RecorderError(Exception):
    """A problem we can explain to the user without a traceback."""


class Throttled(RecorderError):
    """Stripchat is rate-limiting this machine; wait it out, do not give up."""


def say(msg: str = "") -> None:
    print(msg, flush=True)


def status(msg: str) -> None:
    print(f"[{datetime.now():%H:%M:%S}] {msg}", flush=True)


def warn(msg: str) -> None:
    print(f"[{datetime.now():%H:%M:%S}] warning: {msg}", flush=True)


def set_state(
    kind: str,
    code: int | None = None,
    next_in: float | None = None,
    fallback_at: float | None = None,
) -> None:
    """Keep a status file so a restarted dashboard can re-attach to this run.

    next_in is a wait in seconds, so the dashboard can show when the next
    lookup is due. fallback_at is an absolute time for the slow alternate-CDN
    attempt. The dashboard sets $STRIPCHAT_JOB_FILE; a plain run writes nothing.
    """
    path = os.environ.get("STRIPCHAT_JOB_FILE")
    if not path:
        return
    data: dict[str, object] = {
        "pid": os.getpid(),
        "status": kind,
        "updated": time.time(),
    }
    if code is not None:
        data["code"] = code
    if next_in is not None:
        data["next_at"] = time.time() + next_in
    if fallback_at is not None:
        data["fallback_at"] = fallback_at
    tmp = f"{path}.tmp"
    try:
        Path(tmp).write_text(json.dumps(data), encoding="utf-8")
        os.replace(tmp, path)
    except OSError:
        pass


# --------------------------------------------------------------------------- #
# webhook notifications (optional, best effort)
# --------------------------------------------------------------------------- #

NOTIFY_EVENTS = (
    "recording_started",
    "recording_finished",
    "error",
    "low_disk",
    "repeated_clip",
)
LOW_DISK_COOLDOWN = 30 * 60


@dataclass
class NotifyConfig:
    url: str = field(repr=False)
    events: set[str] = field(default_factory=set)
    min_free_gb: float = 5.0
    timeout: float = 8.0


def notify_config_path() -> Path:
    """A git-ignored config file, or an explicit path from the environment."""
    override = os.environ.get("STRIPCHAT_NOTIFY_CONFIG")
    if override:
        return Path(override).expanduser()
    return Path(__file__).resolve().parent / ".ui" / "notify.json"


def load_notify_config() -> NotifyConfig | None:
    """Read the webhook config; no URL means notifications are off."""
    data: dict = {}
    try:
        raw = json.loads(notify_config_path().read_text(encoding="utf-8"))
        if isinstance(raw, dict):
            data = raw
    except (OSError, ValueError):
        pass

    url = str(os.environ.get("STRIPCHAT_WEBHOOK") or data.get("url") or "").strip()
    if not url.lower().startswith(("http://", "https://")):
        return None

    chosen = data.get("events")
    if isinstance(chosen, list):
        events = {str(item) for item in chosen} & set(NOTIFY_EVENTS)
    else:
        events = set(NOTIFY_EVENTS)

    try:
        min_free = float(data.get("min_free_gb", 5.0))
    except (TypeError, ValueError):
        min_free = 5.0
    if not (0 <= min_free <= 1_000_000):
        min_free = 5.0

    try:
        timeout = float(data.get("timeout", 8.0))
    except (TypeError, ValueError):
        timeout = 8.0
    if not (1 <= timeout <= 30):
        timeout = 8.0

    return NotifyConfig(url=url, events=events, min_free_gb=min_free, timeout=timeout)


_notify_queue: queue.Queue = queue.Queue()
_notify_thread: threading.Thread | None = None
_notify_lock = threading.Lock()
_last_low_disk = 0.0


def _notify_loop() -> None:
    while True:
        item = _notify_queue.get()
        try:
            if item is None:
                return
            url, payload, timeout = item
            request = urllib.request.Request(
                url,
                data=json.dumps(payload).encode("utf-8"),
                headers={"Content-Type": "application/json", "User-Agent": USER_AGENT},
                method="POST",
            )
            try:
                with urllib.request.urlopen(request, timeout=timeout):
                    pass
            except Exception:
                # A dead or slow webhook must never affect the recording.
                pass
        finally:
            _notify_queue.task_done()


def _deliver(
    cfg: NotifyConfig,
    event: str,
    title: str,
    message: str,
    fields: dict[str, object] | None = None,
) -> bool:
    text = f"{title}: {message}" if message else title
    payload: dict[str, object] = {
        "event": event,
        "title": title,
        "message": message,
        "text": text,
        "content": text,
        "time": datetime.now().astimezone().isoformat(timespec="seconds"),
        "source": "stripchat-recorder",
    }
    if fields:
        payload.update(fields)

    global _notify_thread
    with _notify_lock:
        if _notify_thread is None or not _notify_thread.is_alive():
            _notify_thread = threading.Thread(
                target=_notify_loop, name="webhook", daemon=True
            )
            _notify_thread.start()
    _notify_queue.put((cfg.url, payload, cfg.timeout))
    return True


def notify_event(event: str, title: str, message: str, **fields: object) -> bool:
    """Queue one webhook post. Never raises: recording keeps going."""
    try:
        cfg = load_notify_config()
        if cfg is None or event not in cfg.events:
            return False
        return _deliver(cfg, event, title, message, fields)
    except Exception:
        return False


def notify_error(target: str, reason: str) -> bool:
    return notify_event("error", f"Recording error: {target}", reason, target=target)


def disk_free(path: Path) -> int | None:
    """Free bytes on the nearest existing folder above the output path."""
    probe = path
    try:
        probe = path.resolve()
    except OSError:
        pass
    while not probe.exists() and probe != probe.parent:
        probe = probe.parent
    try:
        return shutil.disk_usage(probe).free
    except OSError:
        return None


def notify_low_disk(path: Path) -> bool:
    """Warn at most every 30 minutes while the output drive is low."""
    global _last_low_disk
    try:
        cfg = load_notify_config()
        if cfg is None or "low_disk" not in cfg.events:
            return False
        free = disk_free(path)
        if free is None or free >= cfg.min_free_gb * (1024 ** 3):
            return False
        now = time.time()
        if now - _last_low_disk < LOW_DISK_COOLDOWN:
            return False
        _last_low_disk = now
        free_gb = free / (1024 ** 3)
        return _deliver(
            cfg,
            "low_disk",
            "Low disk space",
            f"only {free_gb:.1f} GB free for {path} - recordings may fail",
            {"free_gb": round(free_gb, 1), "path": str(path)},
        )
    except Exception:
        return False


def flush_notifications(timeout: float = 15.0) -> None:
    """Let queued posts finish before the process exits."""
    global _notify_thread
    with _notify_lock:
        thread = _notify_thread
    if thread is None or not thread.is_alive():
        return
    _notify_queue.put(None)
    thread.join(timeout)
    if not thread.is_alive():
        with _notify_lock:
            if _notify_thread is thread:
                _notify_thread = None


atexit.register(flush_notifications)


def human_size(num: float) -> str:
    for unit in ("B", "KB", "MB", "GB", "TB"):
        if num < 1024 or unit == "TB":
            return f"{num:.0f} {unit}" if unit == "B" else f"{num:.1f} {unit}"
        num /= 1024.0
    return f"{num:.1f} TB"


def file_digest(path: Path) -> str | None:
    """SHA-256 of a finished capture, to spot a room repeating one clip."""
    digest = hashlib.sha256()
    try:
        with path.open("rb") as handle:
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                digest.update(chunk)
    except OSError:
        return None
    return digest.hexdigest()


def repeat_wait(poll: int, repeats: int) -> int:
    """Grow the gap between checks while the same clip keeps coming back."""
    return min(poll * 2 ** min(repeats - 1, 6), REPEAT_WAIT_MAX)


def throttle_wait(throttles: int) -> int:
    """5, 10, 20, then 30 minutes between lookups while the site throttles us."""
    return min(THROTTLE_WAIT * 2 ** (throttles - 1), THROTTLE_WAIT_MAX)


def cdn_fallback_at(stream_name: str | None) -> float | None:
    """Return the next alternate-CDN attempt for a stream, if scheduled."""
    if not stream_name:
        return None
    entry = _cdn_fallback.get(stream_name)
    return entry[0] if entry else None


def fallback_wait_text(at: float) -> str:
    """A minute-granularity countdown for the wait status."""
    remaining = max(0, int(at - time.time()))
    if remaining <= 0:
        return "alternate CDN fallback due now"
    return f"alternate CDN fallback in {max(1, (remaining + 59) // 60)}m"


# --------------------------------------------------------------------------- #
# HTTP
# --------------------------------------------------------------------------- #


def normalize_cookie(raw: str | None) -> str | None:
    """Accept a Cookie header value, a pasted `Cookie:` line, or a cookies.txt jar.

    A jar can list one name several times; only one value per name is sent.
    """
    text = (raw or "").strip()
    if text[:7].lower() == "cookie:":
        text = text[7:].strip()
    if not text:
        return None
    # Cookie values cannot contain tabs, so a tab means a Netscape cookie jar.
    if "\t" not in text:
        # An export with no cookies is only comment lines; send nothing.
        return None if text.startswith("#") else text

    pairs: dict[str, str] = {}
    # Parse the original text: stripping it would eat the trailing tab that
    # ends a jar line whose last cookie has an empty value.
    for line in (raw or "").splitlines():
        if line.startswith("#HttpOnly_"):
            line = line[len("#HttpOnly_"):]
        elif not line or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) < 7:
            continue
        domain = parts[0].lower()
        host = domain.lstrip(".")
        # Only ever forward this site's cookies, never the rest of the jar.
        if not any(host == base or host.endswith("." + base)
                   for base in ("stripchat.com", "strpst.com")):
            continue
        # A jar can list one name twice (stripchat.com, .stripchat.com, a
        # subdomain). Send one value, preferring an entry for the host itself;
        # otherwise keep the first. Among host entries the last one wins.
        name = parts[5]
        if not name:
            continue
        if name not in pairs or domain == "stripchat.com":
            pairs[name] = parts[6]
    return "; ".join(f"{name}={value}" for name, value in pairs.items()) or None


def http_get(
    url: str,
    *,
    referer: str | None = None,
    cookie: str | None = None,
    extra: dict[str, str] | None = None,
    timeout: float = 15.0,
) -> tuple[int, bytes]:
    """GET a URL. Returns (status, body); HTTP errors come back as a status."""
    if not url.lower().startswith(("http://", "https://")):
        raise RecorderError(f"unsupported URL (not http/https): {url}")
    headers = {
        "User-Agent": USER_AGENT,
        "Accept": "*/*",
        "Accept-Language": "en-US,en;q=0.9",
    }
    if referer:
        headers["Referer"] = referer
    if cookie:
        headers["Cookie"] = cookie
    if extra:
        headers.update(extra)

    request = urllib.request.Request(url, headers=headers, method="GET")
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as exc:
        try:
            body = exc.read() or b""
        except Exception:
            body = b""
        return exc.code, body
    except urllib.error.URLError as exc:
        host = urllib.parse.urlsplit(url).netloc or url
        raise RecorderError(f"network error talking to {host}: {exc.reason}") from None
    except TimeoutError:
        raise RecorderError(f"timed out talking to {urllib.parse.urlsplit(url).netloc}") from None


def fetch_playlist(url: str, cookie: str | None, timeout: float = 12.0) -> str | None:
    """Return playlist text if the URL really serves an HLS playlist."""
    code, body = http_get(url, referer=API_BASE + "/", cookie=cookie, timeout=timeout)
    if code != 200:
        return None
    text = body.decode("utf-8", "replace")
    return text if "#EXTM3U" in text else None


# --------------------------------------------------------------------------- #
# stream model
# --------------------------------------------------------------------------- #


@dataclass
class Variant:
    url: str
    height: int
    bandwidth: int
    name: str


@dataclass
class CamState:
    username: str
    model_id: int | None = None
    stream_name: str | None = None
    is_live: bool = False
    status_text: str | None = None
    topic: str | None = None
    playlist: str | None = None
    variants: list[Variant] = field(default_factory=list)
    server: str | None = None


def parse_target(raw: str) -> tuple[str, str]:
    """Turn a username, room URL or direct playlist URL into ("user"|"url", value)."""
    value = raw.strip()
    if not value:
        raise RecorderError("no target given")

    if value.lower().startswith(("http://", "https://")):
        path = value.split("?", 1)[0].split("#", 1)[0]
        if path.lower().endswith(".m3u8"):
            return "url", value
        parts = urllib.parse.urlsplit(value)
        host = parts.netloc.lower()
        if "stripchat" not in host and "strpst" not in host:
            raise RecorderError(
                f"'{host}' is not a Stripchat host. Pass a model username, a "
                "stripchat.com room URL, or a direct .m3u8 URL."
            )
        segments = [seg for seg in parts.path.split("/") if seg]
        if not segments:
            raise RecorderError("that URL has no model name in it")
        return "user", segments[0].lstrip("@")

    if value.lower().endswith(".m3u8") or value.startswith(("/", "./", "..")):
        return "url", value
    return "user", value.lstrip("@")


def parse_variants(text: str, base_url: str) -> list[Variant]:
    variants: list[Variant] = []
    lines = text.splitlines()
    for index, line in enumerate(lines):
        if not line.startswith("#EXT-X-STREAM-INF:"):
            continue
        attrs = {
            key: val.strip('"')
            for key, val in re.findall(r'([A-Z0-9-]+)=("[^"]*"|[^,]*)', line)
        }
        uri = next(
            (ln.strip() for ln in lines[index + 1:] if ln.strip() and not ln.startswith("#")),
            None,
        )
        if not uri:
            continue
        height = 0
        resolution = attrs.get("RESOLUTION", "")
        if "x" in resolution:
            try:
                height = int(resolution.split("x", 1)[1])
            except ValueError:
                height = 0
        try:
            bandwidth = int(attrs.get("BANDWIDTH", "0"))
        except ValueError:
            bandwidth = 0
        variants.append(
            Variant(
                url=urllib.parse.urljoin(base_url, uri),
                height=height,
                bandwidth=bandwidth,
                name=attrs.get("NAME") or (f"{height}p" if height else "auto"),
            )
        )
    return variants


def pick_variant(variants: list[Variant], quality: str) -> Variant | None:
    usable = [v for v in variants if v.height or v.bandwidth]
    if not usable:
        return variants[0] if variants else None

    quality = quality.strip().lower()
    if quality in ("best", "max", "source"):
        return max(usable, key=lambda v: (v.height, v.bandwidth))
    if quality in ("worst", "min"):
        return min(usable, key=lambda v: (v.height or 10**9, v.bandwidth or 10**9))

    match = re.fullmatch(r"(\d{3,4})p?", quality)
    if not match:
        raise RecorderError("--quality must be 'best', 'worst', or a height such as 720p")
    target = int(match.group(1))
    return min(usable, key=lambda v: (abs((v.height or 0) - target), -(v.height or 0)))


def playlist_candidates(stream_name: str, view_servers: dict) -> list[str]:
    candidates: list[str] = []
    for host in HLS_HOSTS:
        for suffix in HLS_SUFFIXES:
            candidates.append(
                f"https://{host}/hls/{stream_name}/master/{stream_name}{suffix}.m3u8"
            )
        for suffix in HLS_SUFFIXES:
            candidates.append(f"https://{host}/hls/{stream_name}/{stream_name}{suffix}.m3u8")

    server = (view_servers or {}).get("flashphoner-hls")
    if server:
        for host in ("doppiocdn.com", "strpst.com"):
            for suffix in ("", "_auto"):
                candidates.append(
                    f"https://b-{server}.{host}/hls/{stream_name}/master/{stream_name}{suffix}.m3u8"
                )
            candidates.append(f"https://b-{server}.{host}/hls/{stream_name}/{stream_name}.m3u8")
    return candidates


def is_advert(state: CamState) -> bool:
    """Did the CDN serve an advert/preview instead of the live stream?"""
    return state.status_text == ADVERT_STATUS


def is_live_playlist(text: str) -> bool:
    """A VOD or ENDLIST playlist is an advert/preview or a finished stream."""
    upper = text.upper()
    return (
        "#EXTM3U" in upper
        and "#EXT-X-ENDLIST" not in upper
        and "#EXT-X-PLAYLIST-TYPE:VOD" not in upper
    )


def inspect_playlist(
    text: str, base_url: str, opts: argparse.Namespace
) -> tuple[list[Variant], str, str | None]:
    """Pick a variant and return (variants, media URL, media playlist text).

    A remote master can point at a short advert, so probe its chosen media
    playlist. Local playlists are not probed (their variant URLs are not HTTP).
    """
    variants = parse_variants(text, base_url)
    chosen = pick_variant(variants, opts.quality)
    if chosen is None:
        return variants, base_url, text
    remote = chosen.url.lower().startswith(("http://", "https://"))
    if remote:
        try:
            media_text = fetch_playlist(
                chosen.url, opts.cookie, timeout=opts.timeout
            )
        except RecorderError:
            # The master already answered. A failed verification fetch must
            # not block a possibly live capture; ffmpeg reports real failures.
            media_text = None
    else:
        media_text = text
    return variants, chosen.url, media_text


def alternate_host_groups(candidates: list[str], primary: str) -> list[list[str]]:
    """Group fallback candidates by CDN host, excluding the primary host."""
    primary_host = urllib.parse.urlsplit(primary).netloc
    groups: list[list[str]] = []
    index: dict[str, int] = {}
    for candidate in candidates:
        host = urllib.parse.urlsplit(candidate).netloc
        if not host or host == primary_host:
            continue
        if host not in index:
            index[host] = len(groups)
            groups.append([])
        groups[index[host]].append(candidate)
    return groups


def try_alternate_hosts(
    state: CamState, opts: argparse.Namespace, groups: list[list[str]]
) -> CamState:
    """Probe one alternate host group, at most once per CDN_FALLBACK_WAIT."""
    key = state.stream_name
    assert key
    now = time.time()
    next_at, cursor = _cdn_fallback[key]
    if now < next_at:
        return state

    group = groups[cursor % len(groups)]
    for candidate in group:
        try:
            text = fetch_playlist(candidate, opts.cookie, timeout=opts.timeout)
        except RecorderError:
            continue
        if text is None:
            continue
        variants, media_url, media_text = inspect_playlist(text, candidate, opts)
        # An unanswered media probe is unknown, not proof of a VOD; mirror
        # the primary path and let ffmpeg try rather than staying offline.
        if media_text is None or is_live_playlist(media_text):
            state.is_live = True
            state.status_text = "alternate CDN"
            state.playlist = media_url
            state.variants = variants
            state.server = urllib.parse.urlsplit(candidate).netloc
            _cdn_fallback.pop(key, None)
            warn(
                f"{state.username}: primary CDN served a VOD; recording from "
                f"alternate CDN {state.server}"
            )
            return state

    _cdn_fallback[key] = (
        now + CDN_FALLBACK_WAIT, (cursor + 1) % len(groups)
    )
    warn(
        f"{state.username}: alternate CDN did not serve a live playlist; "
        f"next fallback in {CDN_FALLBACK_WAIT // 60}m"
    )
    return state


def find_playlist(
    state: CamState, opts: argparse.Namespace, view_servers: dict | None = None
) -> CamState:
    """Probe the known CDN shapes for this stream and pick a variant."""
    assert state.stream_name
    candidates = playlist_candidates(state.stream_name, view_servers or {})
    # The first candidate that answers decides. Treat a VOD there as the
    # stream's state; probing every CDN shape on each poll would multiply
    # requests. In --wait mode, alternate hosts are tried slowly below.
    for candidate in candidates:
        text = fetch_playlist(candidate, opts.cookie, timeout=opts.timeout)
        if text is None:
            continue
        variants, media_url, media_text = inspect_playlist(text, candidate, opts)
        state.variants = variants
        state.server = urllib.parse.urlsplit(candidate).netloc
        # The room can report live while the CDN serves a short advert or
        # preview. Do not record a 12-second VOD and call it a success.
        if media_text is not None and not is_live_playlist(media_text):
            state.is_live = False
            state.status_text = ADVERT_STATUS
            state.playlist = None
            key = state.stream_name
            if getattr(opts, "wait", False):
                groups = alternate_host_groups(candidates, candidate)
                if groups:
                    if key not in _cdn_fallback:
                        _cdn_fallback[key] = (
                            time.time() + CDN_FALLBACK_WAIT, 0
                        )
                        warn(
                            f"{state.username}: primary CDN is serving a VOD; "
                            f"alternate CDNs will be checked in "
                            f"{CDN_FALLBACK_WAIT // 60}m"
                        )
                        return state
                    state = try_alternate_hosts(state, opts, groups)
            return state
        _cdn_fallback.pop(state.stream_name, None)
        state.playlist = media_url
        return state

    # Live, but no playlist answered: the room may be in a private show.
    raise RecorderError(
        f"'{state.username}' reports live but no HLS playlist answered. The model may be "
        "in a private/exclusive show, or the CDN changed. Retry with --wait."
    )


def parse_page_state(username: str, html: str) -> CamState | None:
    """Read the public room page's viewCamBase block (the cam API's own data)."""
    at = html.lower().find('"viewcambase"')
    if at < 0:
        return None
    window = html[at:at + 4096]
    # The page carries one viewCamBase, for the room it is serving; make sure it
    # is this room before believing its stream name.
    name = re.search(r'"username"\s*:\s*"([^"]*)"', window)
    if not name or name.group(1).lower() != username.lower():
        return None

    live = re.search(r'"isLive"\s*:\s*(true|false)', window)
    stream = re.search(r'"streamName"\s*:\s*"?(\d+)"?', window)
    status_text = re.search(r'"status"\s*:\s*"([^"]*)"', window)
    model_id = re.search(r'"id"\s*:\s*(\d+)', window)
    return CamState(
        username=username,
        model_id=int(model_id.group(1)) if model_id else None,
        stream_name=stream.group(1) if stream else None,
        is_live=bool(live and live.group(1) == "true"),
        status_text=status_text.group(1) if status_text else None,
    )


def fetch_page_state(
    username: str, opts: argparse.Namespace, cookie: str | None
) -> CamState | None:
    """Return the room's state from its public page, or None if it did not render."""
    code, body = http_get(
        f"{API_BASE}/{urllib.parse.quote(username, safe='')}",
        referer=API_BASE + "/",
        cookie=cookie,
        extra={"Accept": "text/html,application/xhtml+xml"},
        timeout=opts.timeout,
    )
    if code == 404:
        raise RecorderError(f"no model named '{username}' (HTTP 404)")
    if code in (406, 429):
        # An empty 406 page, or a 429, is this site throttling the IP; an
        # unknown name is a 404, handled above.
        raise Throttled(
            f"Stripchat throttled the room page for '{username}' (HTTP {code}) - "
            "the site is limiting this machine"
        )
    if code != 200:
        return None
    return parse_page_state(username, body.decode("utf-8", "replace"))


def resolve_from_page(username: str, opts: argparse.Namespace) -> CamState:
    """Fallback for when the JSON API is blocked: the room page still serves."""
    state = fetch_page_state(username, opts, opts.cookie)
    if state is None and opts.cookie:
        # A stale session cookie gets the page challenged; plain access still works.
        warn("the room page did not render with the cookie - retrying without it")
        state = fetch_page_state(username, opts, None)
    if state is None:
        raise RecorderError(
            f"could not read the room data for '{username}' - the page was "
            "challenged or its layout changed. Pass the .m3u8 URL instead."
        )

    if not state.is_live or not state.stream_name:
        return state
    return find_playlist(state, opts)


def resolve_user(username: str, opts: argparse.Namespace) -> CamState:
    global API_BLOCKED
    if API_BLOCKED:
        return resolve_from_page(username, opts)

    api_url = CAM_API.format(urllib.parse.quote(username, safe=""))
    code, body = http_get(
        api_url,
        referer=f"{API_BASE}/{username}",
        cookie=opts.cookie,
        extra={
            "X-Requested-With": "XMLHttpRequest",
            "Content-Type": "application/x-www-form-urlencoded",
            "Accept": "application/json, text/plain, */*",
        },
        timeout=opts.timeout,
    )

    if code in (401, 403, 418):
        # Cloudflare refuses the JSON endpoint but serves the room page, which
        # carries the same stream name. No cookie needed for public rooms.
        API_BLOCKED = True
        warn(f"the cam API is blocked (HTTP {code}) - reading the room page instead")
        return resolve_from_page(username, opts)
    if code == 404:
        raise RecorderError(f"no model named '{username}' (HTTP 404)")
    if code == 429:
        raise Throttled("rate limited by Stripchat (HTTP 429) - slow down and retry")
    if code >= 400:
        raise RecorderError(f"Stripchat API returned HTTP {code} for '{username}'")

    try:
        payload = json.loads(body.decode("utf-8", "replace"))
    except json.JSONDecodeError:
        # Cloudflare sometimes answers 200 with a challenge page instead of 403.
        API_BLOCKED = True
        warn("the cam API answered with HTML, not JSON - reading the room page instead")
        return resolve_from_page(username, opts)

    data = payload.get("item") if isinstance(payload.get("item"), dict) else payload
    cam = data.get("cam") or {}
    user = ((data.get("user") or {}).get("user") or {})

    state = CamState(
        username=username,
        model_id=user.get("id"),
        stream_name=cam.get("streamName"),
        is_live=bool(user.get("isLive")),
        status_text=user.get("status"),
        topic=cam.get("topic") or None,
    )

    if not state.is_live or not state.stream_name:
        return state

    view_servers = cam.get("viewServers") or {}
    return find_playlist(state, opts, view_servers)


def resolve_target(target: str, opts: argparse.Namespace) -> CamState:
    kind, value = parse_target(target)
    if kind == "user":
        return resolve_user(value, opts)

    local = Path(value)
    local_file = local.is_file()
    if local_file:
        text = local.read_text(encoding="utf-8", errors="replace")
    else:
        text = fetch_playlist(value, opts.cookie, timeout=opts.timeout)
    if text is None or "#EXTM3U" not in text:
        raise RecorderError(f"'{value}' does not serve an HLS playlist")
    variants, media_url, media_text = inspect_playlist(text, value, opts)
    # A remote direct URL can also point at an advert/VOD; local test
    # playlists are kept recordable.
    if (not local_file and media_text is not None
            and not is_live_playlist(media_text)):
        return CamState(
            username="stream",
            is_live=False,
            status_text="VOD playlist (not live)",
            playlist=None,
            variants=variants,
            server=urllib.parse.urlsplit(value).netloc or "local",
        )
    return CamState(
        username="stream",
        is_live=True,
        status_text="playlist",
        playlist=media_url,
        variants=variants,
        server=urllib.parse.urlsplit(value).netloc or "local",
    )


# --------------------------------------------------------------------------- #
# ffmpeg
# --------------------------------------------------------------------------- #


def find_binary(name: str, override: str | None = None) -> str:
    if override:
        path = Path(override)
        if path.is_file():
            return str(path)
        raise RecorderError(f"--{name} points at '{override}', which does not exist")
    found = shutil.which(name)
    if not found:
        raise RecorderError(
            f"{name} was not found on PATH. Install ffmpeg "
            "(Windows: winget install Gyan.FFmpeg | macOS: brew install ffmpeg | "
            "Debian: sudo apt install ffmpeg) or pass --ffmpeg <path>."
        )
    return found


def build_ffmpeg_cmd(
    ffmpeg: str,
    playlist: str,
    out_path: Path,
    *,
    referer: str,
    cookie: str | None,
    live: bool,
) -> list[str]:
    headers = f"Referer: {referer}\r\nOrigin: {API_BASE}\r\n"
    if cookie:
        headers += f"Cookie: {cookie}\r\n"

    # -headers/-reconnect/-user_agent only exist for network protocols; a local
    # playlist makes ffmpeg fail with "Option not found" if they are passed.
    is_http = playlist.lower().startswith(("http://", "https://"))

    cmd = [ffmpeg, "-hide_banner", "-nostats", "-loglevel", "warning", "-progress", "pipe:1"]
    if is_http:
        cmd += ["-user_agent", USER_AGENT, "-headers", headers]
        cmd += ["-reconnect", "1", "-reconnect_streamed", "1", "-reconnect_delay_max", "10"]
    if live:
        cmd += ["-live_start_index", "-3"]
    # No bitstream filter: HLS already carries AAC in ADTS, which is what MPEG-TS
    # wants. aac_adtstoasc is for mp4/mkv and corrupts this audio.
    cmd += ["-i", playlist, "-c", "copy", "-f", "mpegts", "-y", str(out_path)]
    return cmd


def _send_quit(proc: subprocess.Popen) -> None:
    """Ask ffmpeg to finalise the file, then escalate if it ignores us."""
    if proc.poll() is not None:
        return
    try:
        if proc.stdin and not proc.stdin.closed:
            proc.stdin.write(b"q")
            proc.stdin.flush()
    except Exception:
        pass
    try:
        proc.wait(timeout=20)
    except subprocess.TimeoutExpired:
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def record_stream(
    state: CamState,
    opts: argparse.Namespace,
    stop_event: threading.Event,
    *,
    ffmpeg: str,
    max_seconds: float | None,
) -> Path | None:
    """Record one file. Returns its path, or None if nothing was written."""
    assert state.playlist
    stamp = datetime.now().strftime("%Y%m%d_%H%M%S")
    safe_name = re.sub(r"[^\w.-]+", "_", state.username) or "stream"
    out_dir = Path(opts.out) / safe_name
    out_dir.mkdir(parents=True, exist_ok=True)
    notify_low_disk(out_dir)
    out_path = out_dir / f"{safe_name}_{stamp}.ts"

    live = state.status_text != "playlist"
    started = time.time()
    attempt = 0
    while True:
        attempt += 1
        cmd = build_ffmpeg_cmd(
            ffmpeg,
            state.playlist,
            out_path,
            referer=f"{API_BASE}/{state.username}",
            cookie=opts.cookie,
            live=live,
        )
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=0,
        )

        errors: deque[str] = deque(maxlen=30)

        def drain_stderr() -> None:
            assert proc.stderr
            for raw in proc.stderr:
                line = raw.decode("utf-8", "replace").strip()
                if line:
                    errors.append(line)

        def watch() -> None:
            while proc.poll() is None:
                if stop_event.is_set():
                    break
                if max_seconds is not None and time.time() - started >= max_seconds:
                    break
                time.sleep(0.4)
            _send_quit(proc)

        threading.Thread(target=drain_stderr, daemon=True).start()
        threading.Thread(target=watch, daemon=True).start()

        progress = {"time": "00:00:00", "size": 0, "speed": ""}
        last_report = time.time()
        assert proc.stdout
        for raw in proc.stdout:
            line = raw.decode("utf-8", "replace").strip()
            if "=" not in line:
                continue
            key, value = line.split("=", 1)
            if key == "out_time":
                progress["time"] = value
            elif key == "total_size" and value.isdigit():
                progress["size"] = int(value)
            elif key == "speed":
                progress["speed"] = value
            elif key == "progress" and value == "continue":
                if time.time() - last_report >= opts.status_every:
                    last_report = time.time()
                    status(
                        f"recording {state.username}: {progress['time']} "
                        f"({human_size(progress['size'])}, {progress['speed']})"
                    )
                    notify_low_disk(out_dir)

        code = proc.wait()
        size = out_path.stat().st_size if out_path.exists() else 0

        if size > 0:
            # progress['time'] is the stream's timestamp, not a duration.
            status(f"recording stopped: {human_size(size)} written")
            return out_path

        detail = errors[-1] if errors else f"ffmpeg exit code {code}"
        if attempt < 2 and not stop_event.is_set():
            warn(f"ffmpeg wrote no data ({detail}), retrying once")
            if stop_event.wait(2):
                break
            continue
        raise RecorderError(f"ffmpeg produced no data ({detail})")


def remux_to_mp4(ffmpeg: str, ts_path: Path, opts: argparse.Namespace) -> Path | None:
    mp4_path = ts_path.with_suffix(".mp4")
    cmd = [
        ffmpeg, "-hide_banner", "-loglevel", "error", "-y",
        "-i", str(ts_path), "-c", "copy", "-movflags", "+faststart", str(mp4_path),
    ]
    result = subprocess.run(cmd, capture_output=True, text=True)
    if result.returncode != 0 or not mp4_path.exists() or mp4_path.stat().st_size == 0:
        detail = (result.stderr or "").strip().splitlines()
        warn(f"could not remux to mp4: {detail[-1] if detail else 'unknown error'}")
        return None

    if opts.delete_ts:
        try:
            ts_path.unlink()
        except OSError:
            pass
    return mp4_path


def probe_duration(ffprobe: str | None, path: Path) -> str | None:
    if not ffprobe:
        return None
    try:
        result = subprocess.run(
            [ffprobe, "-v", "error", "-show_entries", "format=duration",
             "-of", "default=nw=1:nk=1", str(path)],
            capture_output=True, text=True, timeout=60,
        )
        if result.returncode == 0 and result.stdout.strip():
            seconds = float(result.stdout.strip())
            return time.strftime("%H:%M:%S", time.gmtime(seconds))
    except Exception:
        return None
    return None


# --------------------------------------------------------------------------- #
# commands
# --------------------------------------------------------------------------- #


def describe(state: CamState, opts: argparse.Namespace) -> None:
    if state.is_live:
        label = "LIVE"
    elif is_advert(state):
        label = "ADVERT/PREVIEW"
    else:
        label = "OFFLINE"
    say(f"Model:   {state.username}" + (f"  (#{state.model_id})" if state.model_id else ""))
    say(f"Status:  {label}"
        + (f" ({state.status_text})" if state.status_text else ""))
    if state.topic:
        say(f"Topic:   {state.topic}")
    if state.stream_name:
        say(f"Stream:  {state.stream_name}")
    if state.server:
        say(f"Server:  {state.server}")
    if state.variants:
        heights = ", ".join(v.name for v in state.variants)
        chosen = pick_variant(state.variants, opts.quality)
        say(f"Quality: {heights}" + (f"  (chosen: {chosen.name})" if chosen else ""))
    if state.playlist:
        say(f"Playlist: {state.playlist}")


def cmd_check(target: str, opts: argparse.Namespace) -> int:
    state = resolve_target(target, opts)
    describe(state, opts)
    if state.is_live and state.playlist:
        return 0
    return EXIT_ADVERT if is_advert(state) else EXIT_OFFLINE


def cmd_record(
    target: str, opts: argparse.Namespace, stop_event: threading.Event
) -> int:
    ffmpeg = find_binary("ffmpeg", opts.ffmpeg)
    ffprobe = shutil.which("ffprobe")

    overall_deadline = (
        time.time() + opts.max_minutes * 60 if opts.max_minutes else None
    )
    per_file = opts.segment_minutes * 60 if opts.segment_minutes else None
    failures = 0
    throttles = 0
    files = 0
    skipped = 0
    repeats = 0
    # Only a run that loops can have a previous capture to compare against.
    compare_captures = bool(opts.wait or per_file)
    previous: tuple[str, Path] | None = None

    def pause(seconds: float) -> bool:
        """Wait out a backoff, waking for a stop and never past --max-minutes."""
        if overall_deadline:
            seconds = min(seconds, max(0.0, overall_deadline - time.time()))
        return stop_event.wait(seconds)

    while not stop_event.is_set():
        if overall_deadline and time.time() >= overall_deadline:
            status("reached --max-minutes, stopping")
            break
        notify_low_disk(Path(opts.out))

        try:
            state = resolve_target(target, opts)
        except Throttled as exc:
            # A throttle is not an answer about the room, so it must not use
            # up the retry budget that exists for real lookup failures.
            throttles += 1
            wait_s = throttle_wait(throttles)
            warn(str(exc))
            if not opts.wait:
                notify_error(target, str(exc))
                return 2
            set_state("waiting", next_in=wait_s)
            status(f"throttled - backing off for {wait_s}s before the next lookup")
            if pause(wait_s):
                break
            continue
        except RecorderError as exc:
            failures += 1
            warn(str(exc))
            if not opts.wait or failures >= 5:
                notify_error(target, str(exc))
                return 2
            if pause(opts.poll):
                break
            continue

        throttles = 0
        if not state.is_live or not state.playlist:
            failures = 0
            advert = is_advert(state)
            if not opts.wait:
                describe(state, opts)
                warn(
                    "the CDN is serving an advert/preview, not the live stream; "
                    "rerun with --wait to keep checking"
                    if advert else
                    "offline right now - rerun with --wait to record when it starts"
                )
                return EXIT_ADVERT if advert else EXIT_OFFLINE
            fallback_at = (
                cdn_fallback_at(state.stream_name) if advert else None
            )
            fallback = (
                f"; {fallback_wait_text(fallback_at)}" if fallback_at else ""
            )
            # Both reasons follow the name: "model is offline ..." and
            # "model reports live but the CDN ...".
            reason = (
                "reports live but the CDN is serving an advert/preview" if advert
                else f"is offline ({state.status_text or 'unknown'})"
            )
            status(f"{state.username} {reason}, rechecking in {opts.poll}s{fallback}")
            set_state("waiting", next_in=opts.poll, fallback_at=fallback_at)
            if pause(opts.poll):
                break
            continue

        failures = 0
        set_state("recording")
        chosen = pick_variant(state.variants, opts.quality)
        status(f"{state.username} is live - recording from {state.server}"
               + (f" at {chosen.name}" if chosen else ""))
        notify_event(
            "recording_started",
            f"Recording started: {state.username}",
            f"{state.username} is live - capturing at "
            f"{chosen.name if chosen else 'source'}",
            target=state.username,
            quality=chosen.name if chosen else "source",
            server=state.server,
        )
        started = time.time()
        cap = per_file
        if overall_deadline:
            remaining = max(1.0, overall_deadline - time.time())
            cap = remaining if cap is None else min(cap, remaining)
        try:
            path = record_stream(
                state, opts, stop_event, ffmpeg=ffmpeg, max_seconds=cap
            )
        except RecorderError as exc:
            warn(str(exc))
            failures += 1
            if not opts.wait and not per_file:
                notify_error(target, str(exc))
                return 2
            if failures >= 5:
                notify_error(target, str(exc))
                return 2
            if pause(opts.poll):
                break
            continue

        duplicate = False
        if path:
            digest = file_digest(path) if compare_captures else None
            if digest and previous and digest == previous[0]:
                duplicate = True
                skipped += 1
                repeats += 1
                try:
                    path.unlink(missing_ok=True)
                except OSError as exc:
                    warn(f"could not delete the repeated clip {path.name}: {exc}")
                warn(
                    f"this capture is identical to {previous[1].name} - the room is "
                    "repeating one clip, so the duplicate was not kept"
                )
                if repeats == 1:
                    notify_event(
                        "repeated_clip",
                        f"Repeated clip: {state.username}",
                        "the room is serving the same clip again - the duplicate "
                        f"was skipped and checks will back off from {opts.poll}s",
                        target=state.username,
                        file=path.name,
                        repeats=repeats,
                    )
            else:
                # A file we could not hash is kept, and cannot seed a comparison.
                previous = (digest, path) if digest else None
                repeats = 0
                files += 1
                final = path
                if opts.mp4:
                    remuxed = remux_to_mp4(ffmpeg, path, opts)
                    if remuxed:
                        final = remuxed
                duration = probe_duration(ffprobe, final)
                size = final.stat().st_size
                status(
                    f"saved {final}"
                    + (f" ({duration})" if duration else "")
                    + f" - {human_size(size)}"
                )
                notify_event(
                    "recording_finished",
                    f"Recording finished: {state.username}",
                    f"saved {final.name} - {human_size(size)}"
                    + (f" ({duration})" if duration else ""),
                    target=state.username,
                    file=str(final),
                    size=size,
                    duration=duration,
                )

        short_take = time.time() - started < 15
        if stop_event.is_set() or (not opts.wait and not per_file):
            break
        if duplicate:
            wait_s = repeat_wait(opts.poll, repeats)
            set_state("waiting", next_in=wait_s)
            status(
                f"the same clip keeps coming back ({repeats} in a row) - "
                f"checking again in {wait_s}s"
            )
            if pause(wait_s):
                break
            continue
        if short_take and files:
            # Stream likely ended or dropped right after starting.
            status(f"{state.username} seems to have gone offline")
            if not opts.wait:
                break
        if pause(min(opts.poll, 10)):
            break

    if files or skipped:
        extra = f", {skipped} repeated clip(s) skipped" if skipped else ""
        status(f"done - {files} file(s) under {Path(opts.out).resolve()}{extra}")
    return 0


# --------------------------------------------------------------------------- #
# CLI
# --------------------------------------------------------------------------- #


class StopFlag:
    def __init__(self) -> None:
        self.event = threading.Event()
        self.presses = 0

    def handle(self, _signum, _frame) -> None:
        self.presses += 1
        if self.presses >= 2:
            say("\nForce quitting.")
            os._exit(130)
        self.event.set()
        say("\nStopping after the current data chunk (Ctrl+C again to force quit)...")


def watch_stop_file(path: str, stop_event: threading.Event) -> None:
    """Stop on a file the dashboard touches, which survives a dashboard restart."""
    while not stop_event.wait(1):
        if not Path(path).exists():
            continue
        try:
            Path(path).unlink()
        except OSError:
            pass
        say("\nstop requested by the dashboard - finishing the current file...")
        stop_event.set()
        return


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog=PROG,
        description="Record a Stripchat live stream to disk using ffmpeg.",
        epilog=(
            "examples:\n"
            "  %(prog)s some_model\n"
            "  %(prog)s https://stripchat.com/some_model --wait -q 720p\n"
            "  %(prog)s --check some_model\n"
            "  %(prog)s https://edge-hls.doppiocdn.com/hls/123/master/123_720p.m3u8 -o clips\n"
        ),
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("target", help="model username, room URL, or direct .m3u8 URL")
    parser.add_argument("-o", "--out", default="recordings",
                        help="output folder (default: recordings)")
    parser.add_argument("-q", "--quality", default="best",
                        help="best, worst, or a height like 720p (default: best)")
    parser.add_argument("--wait", action="store_true",
                        help="keep waiting and record whenever the model goes live")
    parser.add_argument("--poll", type=int, default=60, metavar="SEC",
                        help="seconds between offline checks (default: 60)")
    parser.add_argument("--segment-minutes", type=float, default=0, metavar="N",
                        help="start a new file every N minutes (crash safety)")
    parser.add_argument("--max-minutes", type=float, default=0, metavar="N",
                        help="stop after N minutes in total")
    parser.add_argument("--mp4", action=argparse.BooleanOptionalAction, default=True,
                        help="remux the .ts to a seekable .mp4 when done (default: yes)")
    parser.add_argument("--delete-ts", action="store_true",
                        help="delete the .ts after a successful mp4 remux")
    parser.add_argument("--cookie", default=os.environ.get("STRIPCHAT_COOKIE"),
                        help="Cookie header value, or @file containing it "
                             "(default: $STRIPCHAT_COOKIE)")
    parser.add_argument("--ffmpeg", default=None, help="path to the ffmpeg binary")
    parser.add_argument("--timeout", type=float, default=15, metavar="SEC",
                        help="HTTP timeout for API/CDN requests (default: 15)")
    parser.add_argument("--status-every", type=float, default=30, metavar="SEC",
                        help="seconds between progress lines (default: 30)")
    parser.add_argument("--check", action="store_true",
                        help="only report live status and the resolved playlist")
    parser.add_argument("--version", action="version", version=f"{PROG} {VERSION}")
    return parser


def main(argv: list[str] | None = None) -> int:
    opts = build_parser().parse_args(argv)
    if opts.cookie and opts.cookie.startswith("@"):
        try:
            # Keep the raw text: stripping it would eat the trailing tab that
            # ends a jar line whose last cookie has an empty value.
            opts.cookie = Path(opts.cookie[1:]).read_text(encoding="utf-8")
        except OSError as exc:
            warn(f"could not read cookie file: {exc}")
            opts.cookie = None
    opts.cookie = normalize_cookie(opts.cookie)
    opts.poll = max(5, opts.poll)

    flag = StopFlag()
    for sig in ("SIGINT", "SIGBREAK", "SIGTERM"):
        handler = getattr(signal, sig, None)
        if handler is not None:
            try:
                signal.signal(handler, flag.handle)
            except (OSError, ValueError):
                pass

    stop_file = os.environ.get("STRIPCHAT_STOP_FILE")
    if stop_file:
        threading.Thread(
            target=watch_stop_file, args=(stop_file, flag.event), daemon=True
        ).start()

    say(f"{PROG} {VERSION} - record only streams you have the right to record.")
    try:
        if opts.check:
            return cmd_check(opts.target, opts)
        # Share the signal handler's event with the recording loop so Ctrl+C
        # (and the UI's stop button) actually stop it.
        return cmd_record(opts.target, opts, flag.event)
    except RecorderError as exc:
        warn(str(exc))
        if not opts.check:
            notify_error(opts.target, str(exc))
        return 1
    except Exception as exc:
        notify_error(opts.target, f"unexpected {type(exc).__name__}: {exc}")
        raise
    except KeyboardInterrupt:
        say("\nInterrupted.")
        return 130


if __name__ == "__main__":
    exit_code = 1
    try:
        exit_code = main()
    finally:
        set_state("exited", exit_code)
        flush_notifications()
    sys.exit(exit_code)
