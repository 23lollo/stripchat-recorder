#!/usr/bin/env python3
"""stripchat-recorder-gui - a Tkinter desktop app for stripchat_recorder.py.

Standard library only (Tkinter ships with Python). Jobs run as child processes
of this window, so the CLI keeps working exactly as before and closing the app
never interrupts a recording.

Usage:
    python stripchat_gui.py
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import queue
import re
import signal
import subprocess
import sys
import threading
import time
import tkinter as tk
import tkinter.font as tkfont
from collections import deque
from dataclasses import dataclass, field
from pathlib import Path
from tkinter import messagebox, ttk

from stripchat_recorder import ADVERT_STATUS, EXIT_ADVERT, EXIT_OFFLINE, parse_target

PROG = "stripchat-recorder-gui"
VERSION = "2.0.0"
ADVERT_NOTE = "the model may be live; the CDN served only an advert/preview"
# A rejected session and a fallback with no session both need the same fix:
# the cookie file is stale. The window reports that and nothing more - it never
# retries with other headers to get past the challenge.
COOKIE_REJECT_MARK = "did not render with the cookie"
API_BLOCK_MARK = "cam API is blocked"
FALLBACK_MARKS = (
    "alternate CDNs will be checked",
    "alternate CDN did not serve a live playlist",
    "next fallback in",
)
COOKIE_REJECTED_NOTE = (
    "the saved cookie was rejected - refresh cookies.txt with a fresh export "
    "from your browser; this app will not try to bypass the protection"
)
FALLBACK_SESSION_NOTE = (
    "the alternate CDN fallback is running without a valid session - refresh "
    "cookies.txt with a fresh export from your browser; this app will not "
    "try to bypass the protection"
)

STATUS_LABELS = {
    "starting": "starting",
    "recording": "recording",
    "waiting": "waiting",
    "stopping": "stopping",
    "restarting": "restarting",
    "stopped": "stopped",
    "finished": "done",
    "offline": "offline",
    "advert": "advert only",
    "error": "error",
}

QUALITIES = ("best", "1080p", "720p", "480p", "360p", "worst")

ROOT = Path(__file__).resolve().parent
RECORDER = ROOT / "stripchat_recorder.py"
PYTHON = sys.executable
DEFAULT_OUT = ROOT / "recordings"
COOKIE_FILES = (ROOT / "cookie.txt", ROOT / "cookies.txt")
# Job records, logs, status files and locks live on disk, so a restarted app
# can re-attach to recorders that are still running. Git-ignored.
STATE = ROOT / ".ui"
JOBS_FILE = STATE / "jobs.json"
UI_LOCK = STATE / "gui.lock"
PREFS_FILE = STATE / "gui.json"
KEEP_JOBS = 20
# A recorder that dies unexpectedly is relaunched a few times with a growing
# delay. A run this long earns a fresh budget, so unrelated crashes over days
# do not permanently exhaust a job's retries.
MAX_RESTARTS = 3
RESTART_DELAY = 5
RESTART_DELAY_MAX = 60
RESTART_STABLE = 600

QUALITY_RE = re.compile(r"^(best|worst|\d{3,4}p?)$")
MAX_JOBS = 6
LOG_LINES = 300
# Rescanning the output tree runs on the Tk thread; keep it infrequent so a
# large library cannot make the window stutter every couple of seconds.
RECORDINGS_TTL = 10.0
REFRESH_MS = 1000

MEDIA_SUFFIXES = (".mp4", ".m4v", ".ts", ".mkv", ".mov", ".flv")

# Flat, light palette: white cards on soft gray, one rose accent for the main
# action, muted gray for labels. Tk's "clam" theme honours these.
BG = "#eef0f4"
CARD = "#ffffff"
TEXT = "#16181d"
MUTED = "#6b7280"
BORDER = "#e3e6eb"
ACCENT = "#e11d48"
ACCENT_DARK = "#be123c"
OK = "#0a7a4f"
WARN = "#a15c00"
DANGER = "#b3261e"


# --------------------------------------------------------------------------- #
# small helpers
# --------------------------------------------------------------------------- #


def display_path(path: Path) -> str:
    try:
        rel = path.relative_to(ROOT)
    except ValueError:
        return str(path)
    return "." if str(rel) == "." else str(rel)


def resolve_out(raw: object) -> Path:
    text = str(raw or "").strip() or "recordings"
    path = Path(text).expanduser()
    if not path.is_absolute():
        path = ROOT / path
    return path.resolve()


def clean_target(raw: object) -> str:
    """Validate a stream target once, for both new jobs and the status check."""
    text = str(raw or "").strip()
    if not text:
        raise ValueError("enter a model name or a stream URL")
    # A leading dash would be parsed as an option by the recorder's argparse.
    if text.startswith("-") or any(ch in text for ch in "\r\n\0"):
        raise ValueError("that does not look like a model name or a stream URL")
    return text


def number(payload: dict, key: str, default: float = 0.0) -> float:
    raw = payload.get(key)
    if raw in (None, ""):
        return default
    try:
        value = float(raw)
    except (TypeError, ValueError):
        raise ValueError(f"{key} must be a number") from None
    if not math.isfinite(value):
        raise ValueError(f"{key} must be a number")
    return value


def read_json(path: Path) -> object | None:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None


def write_json(path: Path, data: object) -> None:
    tmp = path.with_name(path.name + ".tmp")
    try:
        tmp.write_text(json.dumps(data), encoding="utf-8")
        os.replace(tmp, path)
    except OSError:
        pass


def human_size(num: float) -> str:
    for unit in ("B", "KB", "MB"):
        if num < 1024:
            return f"{num:.0f} {unit}" if unit == "B" else f"{num:.1f} {unit}"
        num /= 1024.0
    return f"{num:.1f} GB"


def fmt_duration(seconds: float) -> str:
    total = max(0, int(seconds))
    return f"{total // 3600:02d}:{total % 3600 // 60:02d}:{total % 60:02d}"


def fmt_short(seconds: float) -> str:
    total = max(0, int(round(seconds)))
    hours, rest = divmod(total, 3600)
    minutes, secs = divmod(rest, 60)
    if hours:
        return f"{hours}h {minutes:02d}m"
    if minutes:
        return f"{minutes}m {secs:02d}s"
    return f"{secs}s"


def _state_times(info: dict) -> tuple[float | None, float | None]:
    """Decode the optional absolute next and fallback times from a state file."""
    def stamp(key: str) -> float | None:
        value = info.get(key)
        return float(value) if isinstance(value, (int, float)) else None

    return stamp("next_at"), stamp("fallback_at")


def _exit_outcome(code: int) -> tuple[str, str] | None:
    """Map a normal recorder exit to its job label."""
    if code == 0:
        return "finished", ""
    if code == EXIT_OFFLINE:
        return "offline", "the model is offline"
    if code == EXIT_ADVERT:
        return "advert", ADVERT_NOTE
    return None


def _session_warning(
    lines: list[str] | deque[str], used_cookie: bool, falling_back: bool = False
) -> str:
    """Explain a rejected cookie, or a fallback that has no session behind it."""
    text = "\n".join(lines)
    if COOKIE_REJECT_MARK in text or (used_cookie and API_BLOCK_MARK in text):
        return COOKIE_REJECTED_NOTE
    if falling_back and any(mark in text for mark in FALLBACK_MARKS):
        return FALLBACK_SESSION_NOTE
    return ""


def _mark_legacy_advert(job: "Job") -> None:
    """Older jobs recorded advert exits as offline; correct their label."""
    if job.status == "offline" and any(
        ADVERT_STATUS in line for line in job.log
    ):
        job.status, job.note = "advert", ADVERT_NOTE


def pid_alive(pid: int) -> bool:
    """Is this process still there? (os.kill(pid, 0) would kill it on Windows.)"""
    if pid <= 0:
        return False
    if os.name != "nt":
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return False
        except OSError:
            return True
        return True
    import ctypes
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.WaitForSingleObject.argtypes = (wintypes.HANDLE, wintypes.DWORD)
    kernel32.WaitForSingleObject.restype = wintypes.DWORD
    kernel32.CloseHandle.argtypes = (wintypes.HANDLE,)
    # SYNCHRONIZE lets us wait on it; QUERY_LIMITED_INFORMATION is enough to open it.
    handle = kernel32.OpenProcess(0x00100000 | 0x1000, False, pid)
    if not handle:
        return False
    try:
        return kernel32.WaitForSingleObject(handle, 0) == 0x102  # WAIT_TIMEOUT
    finally:
        kernel32.CloseHandle(handle)


def target_key(target: str) -> str:
    """One key per model, so the same room cannot be recorded twice."""
    try:
        kind, value = parse_target(target)
    except Exception:
        return "target:" + target.strip().lower()
    return ("user:" if kind == "user" else "stream:") + value.lower()


def lock_path(key: str) -> Path:
    digest = hashlib.sha1(key.encode("utf-8")).hexdigest()[:8]
    safe = re.sub(r"[^a-zA-Z0-9._-]+", "-", key).strip("-")[:48] or "target"
    return STATE / f"model-{safe}-{digest}.lock"


def read_cookie_file() -> tuple[str, Path] | None:
    for path in COOKIE_FILES:
        if not path.is_file():
            continue
        try:
            text = path.read_text(encoding="utf-8").strip()
        except OSError:
            continue
        if text:
            return text, path
    return None


def cookie_for(raw: str) -> str | None:
    value = raw.strip()
    if value:
        return value
    found = read_cookie_file()
    return found[0] if found else None


def child_env(cookie: str | None, job: "Job | None" = None) -> dict[str, str]:
    env = os.environ.copy()
    env["PYTHONUNBUFFERED"] = "1"
    env["PYTHONIOENCODING"] = "utf-8"
    if job is not None:
        # The recorder keeps its status in <id>.state and watches <id>.stop;
        # that is how a restarted window finds and stops it again.
        env["STRIPCHAT_JOB_FILE"] = str(job.state_path)
        env["STRIPCHAT_STOP_FILE"] = str(job.stop_path)
    if cookie:
        # Never put a session cookie on a command line.
        env["STRIPCHAT_COOKIE"] = cookie
    return env


def open_path(path: Path) -> None:
    """Open a file or folder with the desktop's default handler."""
    if os.name == "nt":
        os.startfile(str(path))  # noqa: S606 - the user asked for this file
    elif sys.platform == "darwin":
        subprocess.Popen(["open", str(path)])
    else:
        subprocess.Popen(["xdg-open", str(path)])


def reveal_path(path: Path) -> None:
    """Show a file in the file manager."""
    if os.name == "nt":
        subprocess.Popen(["explorer", "/select,", str(path)])
    elif sys.platform == "darwin":
        subprocess.Popen(["open", "-R", str(path)])
    else:
        subprocess.Popen(["xdg-open", str(path.parent)])


def kill_tree(pid: int) -> None:
    """Last-resort kill of a recorder and the ffmpeg it owns."""
    if pid <= 0:
        return
    try:
        if os.name == "nt":
            subprocess.run(
                ["taskkill", "/PID", str(pid), "/T", "/F"],
                capture_output=True,
                timeout=20,
            )
        else:
            os.kill(pid, signal.SIGKILL)
    except Exception:
        pass


def scan_media(roots: list[Path]) -> list[dict]:
    items: list[dict] = []
    seen: set[str] = set()
    for root in roots:
        if not root.is_dir():
            continue
        for path in root.rglob("*"):
            if path.suffix.lower() not in MEDIA_SUFFIXES:
                continue
            try:
                stat = path.stat()
                resolved = path.resolve()
            except OSError:
                continue
            key = str(resolved).lower()
            if key in seen:
                continue
            seen.add(key)
            items.append(
                {
                    "name": path.name,
                    "path": str(resolved),
                    "size": stat.st_size,
                    "mtime": int(stat.st_mtime * 1000),
                    "folder": display_path(path.parent),
                }
            )
    items.sort(key=lambda item: item["mtime"], reverse=True)
    return items[:200]


# --------------------------------------------------------------------------- #
# jobs
# --------------------------------------------------------------------------- #


@dataclass
class Job:
    id: str
    target: str
    key: str
    quality: str
    out_dir: Path
    status: str = "starting"
    note: str = ""
    started_at: float = field(default_factory=time.time)
    ended_at: float | None = None
    code: int | None = None
    stopping: bool = False
    next_at: float | None = None
    fallback_at: float | None = None
    restarts: int = 0
    launched_at: float = 0.0
    argv: list[str] = field(default_factory=list)
    cookie: str | None = field(default=None, repr=False)
    # Whether this run was given a cookie, so a re-attached job can still tell
    # a rejected session from a lookup that never had one.
    cookie_used: bool = False
    pid: int = 0
    attached: bool = False
    log: deque[str] = field(default_factory=lambda: deque(maxlen=LOG_LINES))
    proc: subprocess.Popen | None = field(default=None, repr=False)

    @property
    def alive(self) -> bool:
        if self.ended_at is not None:
            return False
        if self.proc is not None:
            return self.proc.poll() is None
        return pid_alive(self.pid)

    @property
    def active(self) -> bool:
        """A recorder is running, or a retry is expected, even before it exits."""
        return self.ended_at is None

    # The files that let a new window pick this job up again.
    @property
    def log_path(self) -> Path:
        return STATE / f"{self.id}.log"

    @property
    def state_path(self) -> Path:
        return STATE / f"{self.id}.state"

    @property
    def stop_path(self) -> Path:
        return STATE / f"{self.id}.stop"

    def to_record(self) -> dict:
        return {
            "id": self.id,
            "target": self.target,
            "key": self.key,
            "quality": self.quality,
            "out": str(self.out_dir),
            "status": self.status,
            "note": self.note,
            "startedAt": int(self.started_at * 1000),
            "endedAt": int(self.ended_at * 1000) if self.ended_at else None,
            "code": self.code,
            "stopping": self.stopping,
            "restarts": self.restarts,
            "argv": list(self.argv),
            "pid": self.pid,
            "cookieUsed": self.cookie_used,
        }

    def to_dict(self, with_log: bool = False) -> dict:
        """A row for the jobs table; the log only when the detail pane asks."""
        data = self.to_record()
        data["out"] = display_path(self.out_dir)
        data["nextAt"] = int(self.next_at * 1000) if self.next_at else None
        data["fallbackAt"] = (
            int(self.fallback_at * 1000) if self.fallback_at else None
        )
        # A run that already recorded is done with the cookie question; the
        # warning is only useful while the job still needs the session.
        data["warning"] = ""
        if self.status not in ("finished", "stopped"):
            data["warning"] = _session_warning(
                self.log,
                self.cookie_used,
                self.status == "waiting" and self.fallback_at is not None,
            )
        if with_log:
            data["log"] = list(self.log)
        return data


class JobManager:
    def __init__(self) -> None:
        self.lock = threading.RLock()
        self.jobs: dict[str, Job] = {}
        self.roots: set[Path] = {DEFAULT_OUT}
        self._cache_at = 0.0
        self._cache: list[dict] = []
        STATE.mkdir(parents=True, exist_ok=True)
        self._load()

    # -- lifecycle ---------------------------------------------------------- #

    def start(self, payload: dict) -> Job:
        target = clean_target(payload.get("target"))

        quality = str(payload.get("quality") or "best").strip().lower()
        if not QUALITY_RE.fullmatch(quality):
            raise ValueError("quality must be best, worst or a height such as 720p")

        out_dir = resolve_out(payload.get("out"))
        try:
            out_dir.mkdir(parents=True, exist_ok=True)
        except OSError as exc:
            raise ValueError(f"cannot create output folder {out_dir}: {exc}") from None

        segment = number(payload, "segment")
        cap = number(payload, "maxMinutes")
        key = target_key(target)

        argv = [PYTHON, str(RECORDER), target, "-o", str(out_dir), "-q", quality]
        if payload.get("wait"):
            poll = max(5, round(number(payload, "poll", 60)))
            argv += ["--wait", "--poll", str(poll)]
        if segment > 0:
            argv += ["--segment-minutes", f"{segment:g}"]
        if cap > 0:
            argv += ["--max-minutes", f"{cap:g}"]
        argv.append("--mp4" if payload.get("mp4", True) else "--no-mp4")
        if payload.get("deleteTs"):
            argv.append("--delete-ts")

        cookie = cookie_for(str(payload.get("cookie") or ""))
        flags = subprocess.CREATE_NEW_PROCESS_GROUP if os.name == "nt" else 0
        # Spawn while holding the lock, so a job is never visible before it has
        # a process behind it.
        with self.lock:
            active = [job for job in self.jobs.values() if job.active]
            for job in active:
                if job.key == key:
                    raise ValueError(
                        f"{job.target} is already being recorded (job {job.id})"
                    )
            if len(active) >= MAX_JOBS:
                raise ValueError(f"{MAX_JOBS} recordings are already running - stop one first")
            job = Job(
                id=os.urandom(4).hex(),
                target=target,
                key=key,
                quality=quality,
                out_dir=out_dir,
                argv=argv,
            )
            job.cookie = cookie
            job.cookie_used = bool(cookie)
            self._claim_lock(job)
            try:
                log_file = job.log_path.open("a", encoding="utf-8", errors="replace")
            except OSError as exc:
                self._release_lock(job)
                raise ValueError(f"cannot create the job log: {exc}") from None
            try:
                job.proc = subprocess.Popen(
                    argv,
                    cwd=str(ROOT),
                    env=child_env(cookie, job),
                    stdin=subprocess.DEVNULL,
                    stdout=log_file,
                    stderr=subprocess.STDOUT,
                    creationflags=flags,
                )
                job.pid = job.proc.pid
                job.launched_at = time.time()
            except OSError as exc:
                self._release_lock(job)
                raise ValueError(f"could not start the recorder: {exc}") from None
            finally:
                log_file.close()

            self.jobs[job.id] = job
            self.roots.add(out_dir)
            self._cache_at = 0.0
            self._write_lock(job)
            self._save()

        threading.Thread(target=self._follow, args=(job,), daemon=True).start()
        return job

    def stop(self, job_id: str) -> bool:
        with self.lock:
            job = self.jobs.get(job_id)
            if job is None:
                return False
            if job.status == "restarting" and job.ended_at is None:
                job.stopping = True
                job.status = "stopped"
                job.ended_at = time.time()
                job.note = ""
                job.log.append("[gui] retry cancelled - the job was stopped")
                self._release_lock(job)
                self._save()
                return True
            if not job.alive:
                # The process may have just died, before _finish scheduled a
                # retry. Mark it stopped so that exit is not retried.
                if job.ended_at is None:
                    job.stopping = True
                    job.status = "stopping"
                    job.log.append("[gui] stop requested - settling the exit")
                    self._save()
                    return True
                return False
            if job.stopping:
                return True
            previous = job.status
            job.stopping = True
            job.status = "stopping"
            job.log.append("[gui] stop requested - finishing the current file")
        try:
            job.stop_path.write_text(str(time.time()), encoding="utf-8")
        except OSError as exc:
            # Leave the job as it was - it is still recording.
            with self.lock:
                job.log.append(f"[gui] could not ask the recorder to stop: {exc}")
                job.stopping = False
                job.status = previous
            return False

        self._save()
        threading.Thread(target=self._watchdog, args=(job,), daemon=True).start()
        return True

    def close(self) -> None:
        """Leave the recorders running: the next start re-attaches to them."""
        self._save()

    # -- persistence -------------------------------------------------------- #

    def _load(self) -> None:
        """Re-attach to recordings that were started before this window."""
        records = read_json(JOBS_FILE)
        if not isinstance(records, list):
            return
        for item in records:
            job = self._from_record(item)
            if job is None:
                continue
            self.jobs[job.id] = job
            self.roots.add(job.out_dir)
            for line in self._read_log(job):
                job.log.append(line)
            if job.ended_at is None:
                if job.alive:
                    job.attached = True
                    job.log.append(
                        f"[gui] re-attached to the recorder still running (pid {job.pid})"
                    )
                    self._adopt_state(job)
                    self._write_lock(job)
                    threading.Thread(
                        target=self._follow, args=(job,), daemon=True
                    ).start()
                    continue
                # It stopped while no window was watching.
                self._settle(job)
            _mark_legacy_advert(job)
        self._save()

    @staticmethod
    def _from_record(item: object) -> Job | None:
        if not isinstance(item, dict):
            return None
        job_id = str(item.get("id") or "")
        if not re.fullmatch(r"[0-9a-f]{8}", job_id):
            return None
        argv = item.get("argv")
        if not (isinstance(argv, list) and len(argv) >= 2
                and all(isinstance(arg, str) for arg in argv)
                and argv[0] == PYTHON and argv[1] == str(RECORDER)):
            argv = []
        try:
            restarts = min(max(0, int(item.get("restarts") or 0)), MAX_RESTARTS)
        except (TypeError, ValueError):
            restarts = 0
        try:
            return Job(
                id=job_id,
                target=str(item["target"]),
                key=str(item.get("key") or ""),
                quality=str(item.get("quality") or "best"),
                out_dir=Path(str(item["out"])),
                status=str(item.get("status") or "starting"),
                note=str(item.get("note") or ""),
                started_at=float(item.get("startedAt") or 0) / 1000,
                ended_at=float(item["endedAt"]) / 1000 if item.get("endedAt") else None,
                code=item.get("code") if isinstance(item.get("code"), int) else None,
                stopping=bool(item.get("stopping")),
                restarts=restarts,
                argv=argv,
                pid=int(item.get("pid") or 0),
                cookie_used=bool(item.get("cookieUsed")),
            )
        except (KeyError, TypeError, ValueError):
            return None

    @staticmethod
    def _read_log(job: Job) -> list[str]:
        try:
            with job.log_path.open("r", encoding="utf-8", errors="replace") as handle:
                return handle.read().splitlines()[-LOG_LINES:]
        except OSError:
            return []

    @staticmethod
    def _adopt_state(job: Job) -> None:
        info = read_json(job.state_path)
        if not isinstance(info, dict) or info.get("pid") != job.pid:
            return
        state = str(info.get("status") or "")
        if state in ("recording", "waiting"):
            job.status = state
            job.next_at, job.fallback_at = _state_times(info)

    def _settle(self, job: Job) -> None:
        """Finish a job whose recorder ended while the app was closed."""
        info = read_json(job.state_path)
        code = info.get("code") if isinstance(info, dict) else None
        self._release_lock(job)
        job.code = code if isinstance(code, int) else -1
        job.ended_at = time.time()
        outcome = _exit_outcome(job.code)
        if job.stopping:
            job.status, job.note = "stopped", ""
        elif outcome is not None:
            job.status, job.note = outcome
        else:
            job.status = "error"
            job.note = job.note or "the recorder stopped while the app was closed"
        job.log.append(f"[gui] process exited with code {job.code}")

    def _save(self) -> None:
        with self.lock:
            records = [job.to_record() for job in self.jobs.values()]
        write_json(JOBS_FILE, records)

    def _prune(self) -> None:
        with self.lock:
            finished = sorted(
                (job for job in self.jobs.values() if job.ended_at is not None),
                key=lambda job: job.started_at,
                reverse=True,
            )
            stale = finished[KEEP_JOBS:]
            for job in stale:
                self.jobs.pop(job.id, None)
        for job in stale:
            for path in (job.log_path, job.state_path, job.stop_path):
                try:
                    path.unlink()
                except OSError:
                    pass

    def _write_lock(self, job: Job) -> None:
        write_json(lock_path(job.key), {
            "job": job.id,
            "target": job.target,
            "key": job.key,
            "pid": job.pid,
            "started": job.started_at,
        })

    def _claim_lock(self, job: Job) -> None:
        info = read_json(lock_path(job.key))
        holder = info.get("pid") if isinstance(info, dict) else None
        if isinstance(holder, int) and pid_alive(holder):
            owner = info.get("target") or job.target
            raise ValueError(
                f"{owner} is already being recorded (job {info.get('job')})"
            )
        self._write_lock(job)

    def _release_lock(self, job: Job) -> None:
        path = lock_path(job.key)
        info = read_json(path)
        if not isinstance(info, dict) or info.get("job") in (None, job.id):
            try:
                path.unlink()
            except OSError:
                pass

    # -- internals ---------------------------------------------------------- #

    def _watchdog(self, job: Job) -> None:
        deadline = time.time() + 35
        while time.time() < deadline and job.alive:
            time.sleep(0.5)
        if not job.alive:
            return
        info = read_json(job.state_path)
        if isinstance(info, dict) and info.get("status") == "exited":
            return
        with self.lock:
            job.log.append("[gui] the recorder did not stop in time - killing it")
        kill_tree(job.pid)

    def _follow(self, job: Job, from_end: bool = False) -> None:
        """Tail the job's log file and notice when the recorder exits.

        The recorder writes to a file instead of a pipe, so this also works for
        a job started by an app that is no longer running.
        """
        handle = None
        try:
            handle = job.log_path.open("r", encoding="utf-8", errors="replace")
            if job.attached or from_end:
                handle.seek(0, os.SEEK_END)  # its history was already read
        except OSError:
            handle = None

        buffer = ""
        while True:
            if handle is not None:
                buffer = self._pump(job, handle, buffer)
            self._sync_state(job)
            code = self._exit_code(job)
            if code is not None:
                break
            time.sleep(0.4)

        if handle is not None:
            buffer = self._pump(job, handle, buffer)
            if buffer.strip():
                self._absorb(job, buffer)
            handle.close()
        self._finish(job, code)

    def _pump(self, job: Job, handle, buffer: str) -> str:
        try:
            chunk = handle.read()
        except (OSError, ValueError):
            return buffer
        if not chunk:
            return buffer
        buffer += chunk
        lines = buffer.split("\n")
        buffer = lines.pop()
        for line in lines:
            self._absorb(job, line)
        return buffer

    def _sync_state(self, job: Job) -> None:
        info = read_json(job.state_path)
        if not isinstance(info, dict) or info.get("pid") != job.pid:
            return
        state = str(info.get("status") or "")
        if state not in ("recording", "waiting"):
            return
        next_at, fallback_at = _state_times(info)
        with self.lock:
            if job.stopping or job.ended_at is not None:
                return
            # These can change while the status stays "waiting", so update
            # them before the unchanged-status shortcut.
            job.next_at = next_at
            job.fallback_at = fallback_at
            if job.status == state:
                return
            job.status = state
            job.note = ""
        self._save()

    def _exit_code(self, job: Job) -> int | None:
        if job.proc is not None:
            return job.proc.poll()
        if job.alive:
            return None
        info = read_json(job.state_path)
        code = info.get("code") if isinstance(info, dict) else None
        return code if isinstance(code, int) else -1

    def _absorb(self, job: Job, line: str) -> None:
        text = line.rstrip()
        if not text:
            return
        with self.lock:
            job.log.append(text)
            if "warning:" in text and not job.stopping:
                job.note = text.split("warning:", 1)[-1].strip()

    def _finish(self, job: Job, code: int) -> None:
        with self.lock:
            if self._should_restart(job, code):
                job.restarts += 1
                delay = min(
                    RESTART_DELAY * 2 ** (job.restarts - 1), RESTART_DELAY_MAX
                )
                job.code = code
                job.status = "restarting"
                job.note = (
                    f"the recorder stopped unexpectedly (code {code}) - "
                    f"retry {job.restarts}/{MAX_RESTARTS} in {delay}s"
                )
                job.log.append(f"[gui] {job.note}")
                retry = True
            else:
                retry = False
        if retry:
            self._save()
            threading.Thread(
                target=self._restart_later, args=(job, delay), daemon=True
            ).start()
            return

        # Drop the model lock before the status says the job is over, so a
        # start in that instant is not refused by a lock that is already stale.
        self._release_lock(job)
        with self.lock:
            job.code = code
            job.ended_at = time.time()
            job.next_at = None
            job.fallback_at = None
            outcome = _exit_outcome(code)
            if job.stopping:
                job.status, job.note = "stopped", ""
            elif outcome is not None:
                job.status, job.note = outcome
            else:
                job.status = "error"
                if code < 0:
                    job.note = job.note or "the recorder stopped without an exit code"
                else:
                    job.note = job.note or f"the recorder exited with code {code}"
            job.log.append(f"[gui] process exited with code {code}")
            self._cache_at = 0.0
        self._prune()
        self._save()

    def _should_restart(self, job: Job, code: int) -> bool:
        """An unexpected exit, with retries left and a command to replay."""
        if job.stopping or job.ended_at is not None or not job.argv:
            return False
        # A finished run, an offline room, an advert, or a setup error: a
        # retry would only repeat the same answer.
        if code in (0, 1, EXIT_OFFLINE, EXIT_ADVERT):
            return False
        if job.launched_at and time.time() - job.launched_at >= RESTART_STABLE:
            job.restarts = 0
        return job.restarts < MAX_RESTARTS

    def _restart_later(self, job: Job, delay: int) -> None:
        time.sleep(delay)
        self._relaunch(job)

    def _relaunch(self, job: Job) -> None:
        """Spawn the saved command again, unless the job was stopped meanwhile."""
        with self.lock:
            if job.stopping or job.ended_at is not None or job.status != "restarting":
                return
            try:
                log_file = job.log_path.open("a", encoding="utf-8", errors="replace")
            except OSError as exc:
                self._restart_failed(job, f"could not reopen the job log: {exc}")
                return
            # A re-attached job has no cookie in memory: fall back to the saved
            # file so a retry keeps the session the job was started with.
            if job.cookie_used and not job.cookie:
                found = read_cookie_file()
                job.cookie = found[0] if found else None
            flags = subprocess.CREATE_NEW_PROCESS_GROUP if os.name == "nt" else 0
            try:
                job.proc = subprocess.Popen(
                    job.argv,
                    cwd=str(ROOT),
                    env=child_env(job.cookie, job),
                    stdin=subprocess.DEVNULL,
                    stdout=log_file,
                    stderr=subprocess.STDOUT,
                    creationflags=flags,
                )
                job.pid = job.proc.pid
                job.attached = False
                job.status = "starting"
                job.next_at = None
                job.fallback_at = None
                job.code = None
                job.launched_at = time.time()
                job.log.append(
                    f"[gui] retrying the recorder (retry {job.restarts}/{MAX_RESTARTS})"
                )
                self._write_lock(job)
                self._save()
            except OSError as exc:
                self._restart_failed(job, f"could not restart the recorder: {exc}")
                return
            finally:
                log_file.close()
        threading.Thread(target=self._follow, args=(job, True), daemon=True).start()

    def _restart_failed(self, job: Job, note: str) -> None:
        """A failed relaunch ends the job; there is no process to keep retrying."""
        job.status = "error"
        job.ended_at = time.time()
        job.note = note
        job.log.append(f"[gui] {note}")
        self._release_lock(job)
        self._save()

    # -- read side ---------------------------------------------------------- #

    def snapshot(self) -> list[dict]:
        """Table rows only: no logs, so a one-second poll stays cheap."""
        with self.lock:
            jobs = sorted(
                self.jobs.values(), key=lambda job: job.started_at, reverse=True
            )[:12]
            return [job.to_dict() for job in jobs]

    def job_data(self, job_id: str | None) -> dict | None:
        """One job with its log, for the detail pane."""
        with self.lock:
            job = self.jobs.get(job_id or "")
            return job.to_dict(with_log=True) if job else None

    def recordings(self) -> list[dict]:
        with self.lock:
            if time.time() - self._cache_at < RECORDINGS_TTL:
                return self._cache
            roots = sorted(self.roots)
        items = scan_media(roots)
        with self.lock:
            self._cache = items
            self._cache_at = time.time()
        return items


def run_check(payload: dict) -> dict:
    """Ask the recorder for one status answer, in a worker thread."""
    try:
        target = clean_target(payload.get("target"))
    except ValueError as exc:
        return {"code": None, "output": str(exc), "warning": ""}

    argv = [PYTHON, str(RECORDER), "--check", target]
    cookie = cookie_for(str(payload.get("cookie") or ""))
    try:
        result = subprocess.run(
            argv,
            cwd=str(ROOT),
            env=child_env(cookie),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=90,
        )
    except subprocess.TimeoutExpired:
        return {
            "code": None,
            "output": "lookup timed out after 90s - the site did not answer",
            "warning": "",
        }
    except OSError as exc:
        return {
            "code": None,
            "output": f"could not run the recorder: {exc}",
            "warning": "",
        }

    output = "\n".join(
        part
        for part in ((result.stdout or "").strip(), (result.stderr or "").strip())
        if part
    )
    return {
        "code": result.returncode,
        "output": output or "no output",
        "warning": _session_warning([output], bool(cookie)),
    }


# --------------------------------------------------------------------------- #
# window
# --------------------------------------------------------------------------- #

# What the status bar says after Check, keyed by the recorder's exit code.
CHECK_LABELS = {0: "live", EXIT_ADVERT: "advert/preview only", EXIT_OFFLINE: "offline"}


class RecorderWindow:
    def __init__(self, root: tk.Tk) -> None:
        self.root = root
        self.manager = JobManager()
        self.check_queue: queue.Queue = queue.Queue()
        self.selected: str | None = None
        self.last_log: dict[str, str] = {}
        self.log_job = ""
        self.last_rec_sig = ""
        self.checking = False

        root.title(f"Stripchat Recorder {VERSION}")
        root.minsize(1040, 680)
        root.protocol("WM_DELETE_WINDOW", self.on_close)
        self._apply_theme()
        self._build()
        root.geometry("1200x780")
        root.bind("<Control-f>", lambda _event: self.target_entry.focus_set())
        root.bind("<Control-l>", lambda _event: self.log.see("end"))
        root.bind("<F5>", lambda _event: self._refresh_now())
        self._load_prefs()
        self.refresh()

    # -- construction ------------------------------------------------------- #

    def _apply_theme(self) -> None:
        self.root.configure(background=BG)
        style = ttk.Style(self.root)
        if "clam" in style.theme_names():
            style.theme_use("clam")
        families = set(tkfont.families(self.root))
        if "Segoe UI" in families:
            family = "Segoe UI"
        else:
            family = tkfont.nametofont("TkDefaultFont").actual("family")
        try:
            tkfont.nametofont("TkDefaultFont").configure(size=10)
        except tk.TclError:
            pass

        style.configure(".", background=BG, foreground=TEXT, font=(family, 10))
        style.configure("TFrame", background=BG)
        style.configure("Card.TFrame", background=CARD)
        style.configure("TLabel", background=BG, foreground=TEXT)
        style.configure("Card.TLabel", background=CARD, foreground=TEXT)
        style.configure("Muted.TLabel", background=CARD, foreground=MUTED)
        style.configure("Title.TLabel", background=CARD, foreground=TEXT,
                        font=(family, 16, "bold"))
        style.configure("Section.TLabel", background=CARD, foreground=MUTED,
                        font=(family, 8, "bold"))
        style.configure("TButton", background="#e6e8ec", foreground=TEXT,
                        padding=(12, 6), borderwidth=0)
        style.map("TButton",
                  background=[("active", "#d7dbe1"), ("disabled", "#f1f2f5")],
                  foreground=[("disabled", "#a3a8b3")])
        style.configure("Accent.TButton", background=ACCENT, foreground="#ffffff",
                        padding=(14, 10), font=(family, 10, "bold"),
                        borderwidth=0)
        style.map("Accent.TButton",
                  background=[("active", ACCENT_DARK), ("disabled", "#f4a7b8")],
                  foreground=[("disabled", "#ffffff")])
        style.configure("TEntry", padding=6, fieldbackground=CARD,
                        bordercolor=BORDER, lightcolor=BORDER, darkcolor=BORDER)
        style.configure("TCombobox", padding=5, fieldbackground=CARD,
                        bordercolor=BORDER, arrowcolor=MUTED)
        style.configure("TSpinbox", padding=5, fieldbackground=CARD,
                        bordercolor=BORDER, arrowcolor=MUTED)
        style.configure("TCheckbutton", background=CARD, foreground=TEXT,
                        focuscolor=CARD)
        style.map("TCheckbutton", background=[("active", CARD)])
        style.configure("TLabelframe", background=CARD, bordercolor=BORDER,
                        borderwidth=1, relief="solid")
        style.configure("TLabelframe.Label", background=CARD, foreground=MUTED,
                        font=(family, 9, "bold"))
        style.configure("TNotebook", background=CARD, borderwidth=0)
        style.configure("TNotebook.Tab", background=BG, foreground=MUTED,
                        padding=(14, 7), borderwidth=0)
        style.map("TNotebook.Tab", background=[("selected", CARD)],
                  foreground=[("selected", TEXT)])
        style.configure("Treeview", background=CARD, fieldbackground=CARD,
                        foreground=TEXT, rowheight=32, borderwidth=0)
        style.map("Treeview", background=[("selected", "#fde8ee")],
                  foreground=[("selected", TEXT)])
        style.configure("Treeview.Heading", background=CARD, foreground=MUTED,
                        font=(family, 9, "bold"), borderwidth=0, padding=(8, 8))
        style.map("Treeview.Heading", background=[("active", "#f7f8fa")])
        style.configure("Vertical.TScrollbar", background="#d7dbe1",
                        troughcolor=CARD, borderwidth=0, arrowsize=12)

    def _build(self) -> None:
        self.root.columnconfigure(0, weight=0)
        self.root.columnconfigure(1, weight=1)
        self.root.rowconfigure(1, weight=1)

        top = ttk.Frame(self.root, style="Card.TFrame", padding=(20, 14, 20, 14))
        top.grid(row=0, column=0, columnspan=2, sticky="ew")
        top.columnconfigure(1, weight=1)
        ttk.Label(top, text="Stripchat Recorder", style="Title.TLabel").grid(
            row=0, column=0, sticky="w"
        )
        ttk.Label(
            top, text="Record a live room to MP4", style="Muted.TLabel"
        ).grid(row=1, column=0, sticky="w", pady=(2, 0))
        self.header = tk.StringVar(value=f"Saving to {display_path(DEFAULT_OUT)}")
        ttk.Label(top, textvariable=self.header, style="Muted.TLabel").grid(
            row=0, column=1, rowspan=2, sticky="e"
        )

        self._build_form()
        self._build_jobs()

        self.statusbar = tk.StringVar(value="ready")
        ttk.Label(
            self.root, textvariable=self.statusbar, padding=(20, 6, 20, 10),
            foreground=MUTED, background=BG,
        ).grid(row=4, column=0, columnspan=2, sticky="ew")

    def _build_form(self) -> None:
        box = ttk.LabelFrame(self.root, text="  New recording  ", padding=(16, 14, 16, 16))
        box.grid(row=1, column=0, sticky="nsew", padx=(16, 8), pady=(12, 8))
        box.columnconfigure(0, weight=1)

        self.target = tk.StringVar()
        self.quality = tk.StringVar(value="best")
        self.out = tk.StringVar(value="recordings")
        self.wait = tk.BooleanVar(value=False)
        self.poll = tk.StringVar(value="60")
        self.segment = tk.StringVar(value="0")
        self.max_minutes = tk.StringVar(value="0")
        self.mp4 = tk.BooleanVar(value=True)
        self.delete_ts = tk.BooleanVar(value=False)

        ttk.Label(box, text="STREAM", style="Section.TLabel").grid(
            row=0, column=0, sticky="w"
        )
        self.target_entry = ttk.Entry(box, textvariable=self.target)
        self.target_entry.grid(row=1, column=0, sticky="ew", pady=(4, 2))
        ttk.Label(
            box,
            text="Model name or room URL, for example some_model.",
            style="Muted.TLabel",
            wraplength=330,
            justify="left",
        ).grid(row=2, column=0, sticky="w", pady=(0, 12))

        pair = ttk.Frame(box, style="Card.TFrame")
        pair.grid(row=3, column=0, sticky="ew")
        pair.columnconfigure(0, weight=2)
        pair.columnconfigure(1, weight=3)
        ttk.Label(pair, text="QUALITY", style="Section.TLabel").grid(
            row=0, column=0, sticky="w"
        )
        ttk.Label(pair, text="FOLDER", style="Section.TLabel").grid(
            row=0, column=1, sticky="w", padx=(10, 0)
        )
        ttk.Combobox(
            pair, textvariable=self.quality, values=QUALITIES, state="readonly"
        ).grid(row=1, column=0, sticky="ew", pady=(4, 12))
        ttk.Entry(pair, textvariable=self.out).grid(
            row=1, column=1, sticky="ew", padx=(10, 0), pady=(4, 12)
        )

        opts = ttk.Frame(box, style="Card.TFrame")
        opts.grid(row=4, column=0, sticky="ew")
        for column in range(3):
            opts.columnconfigure(column, weight=1)
        ttk.Checkbutton(opts, text="Wait for live", variable=self.wait).grid(
            row=0, column=0, columnspan=2, sticky="w"
        )
        ttk.Checkbutton(opts, text="Remux to MP4", variable=self.mp4).grid(
            row=0, column=2, sticky="w"
        )
        for column, (label, var, low, high, step) in enumerate((
            ("POLL (S)", self.poll, 5, 3600, 1),
            ("SEGMENT (MIN)", self.segment, 0, 1440, 0.5),
            ("MAX (MIN)", self.max_minutes, 0, 100000, 1),
        )):
            ttk.Label(opts, text=label, style="Section.TLabel").grid(
                row=1, column=column, sticky="w", pady=(14, 0)
            )
            ttk.Spinbox(
                opts, from_=low, to=high, increment=step,
                textvariable=var, width=6,
            ).grid(row=2, column=column, sticky="w", pady=(4, 10))
        ttk.Checkbutton(
            opts, text="Delete .ts after remux", variable=self.delete_ts
        ).grid(row=3, column=0, columnspan=3, sticky="w", pady=(0, 10))

        ttk.Label(box, text="COOKIE", style="Section.TLabel").grid(
            row=5, column=0, sticky="w"
        )
        self.cookie = tk.Text(
            box, height=2, width=34, wrap="none",
            background="#f8f9fb", foreground=TEXT, insertbackground=TEXT,
            relief="solid", borderwidth=1, highlightthickness=0,
            font=("Consolas", 9),
        )
        self.cookie.grid(row=6, column=0, sticky="ew", pady=(4, 2))
        self.cookie_hint = tk.StringVar(value="")
        ttk.Label(
            box, textvariable=self.cookie_hint, style="Muted.TLabel",
            wraplength=330, justify="left",
        ).grid(row=7, column=0, sticky="w", pady=(0, 12))

        buttons = ttk.Frame(box, style="Card.TFrame")
        buttons.grid(row=8, column=0, sticky="ew")
        buttons.columnconfigure(0, weight=1)
        self.start_btn = ttk.Button(
            buttons, text="Start recording", style="Accent.TButton",
            command=self.on_start,
        )
        self.start_btn.grid(row=0, column=0, sticky="ew")
        self.check_btn = ttk.Button(
            buttons, text="Check status", command=self.on_check
        )
        self.check_btn.grid(row=0, column=1, padx=(8, 0))
        self.target_entry.bind("<Return>", lambda _event: self.on_start())

        self.check_out = tk.Text(
            box, height=7, wrap="word", state="disabled",
            background="#f8f9fb", foreground=TEXT, relief="solid",
            borderwidth=1, highlightthickness=0, padx=8, pady=6,
            font=("Consolas", 9),
        )
        self.check_out.grid(row=9, column=0, sticky="ew", pady=(12, 0))
        self.check_out.grid_remove()
        self.check_warn = tk.StringVar(value="")
        self.check_warn_label = ttk.Label(
            box, textvariable=self.check_warn, foreground=DANGER,
            background=CARD, wraplength=330, justify="left",
        )
        self.check_warn_label.grid(row=10, column=0, sticky="w", pady=(6, 0))
        self.check_warn_label.grid_remove()

        self.target_entry.focus_set()

    def _build_jobs(self) -> None:
        box = ttk.LabelFrame(self.root, text="  Jobs  ", padding=(14, 12, 14, 12))
        box.grid(row=1, column=1, sticky="nsew", padx=(8, 16), pady=(12, 8))
        box.columnconfigure(0, weight=1)
        box.rowconfigure(2, weight=3)
        box.rowconfigure(3, weight=2)

        bar = ttk.Frame(box, style="Card.TFrame")
        bar.grid(row=0, column=0, sticky="ew", pady=(0, 8))
        bar.columnconfigure(0, weight=1)
        self.job_count = tk.StringVar(value="0 jobs")
        ttk.Label(bar, textvariable=self.job_count, style="Muted.TLabel").grid(
            row=0, column=0, sticky="w"
        )
        self.stop_btn = ttk.Button(
            bar, text="Stop", command=self.on_stop, state="disabled"
        )
        self.stop_btn.grid(row=0, column=1, padx=(0, 8))
        ttk.Button(bar, text="Open folder", command=self.on_open_out).grid(
            row=0, column=2
        )

        self.jobs_hint = ttk.Label(
            box,
            text="No jobs yet. Start a recording on the left.",
            style="Muted.TLabel",
        )
        self.jobs_hint.grid(row=1, column=0, sticky="w", pady=(0, 6))

        columns = ("target", "status", "detail", "elapsed", "next")
        self.jobs = ttk.Treeview(
            box, columns=columns, show="headings", height=6, selectmode="browse"
        )
        for column, title, width, stretch in (
            ("target", "Model", 150, False),
            ("status", "Status", 96, False),
            ("detail", "Note", 320, True),
            ("elapsed", "Elapsed", 82, False),
            ("next", "Next", 160, True),
        ):
            self.jobs.heading(column, text=title)
            self.jobs.column(column, width=width, anchor="w", stretch=stretch)
        self.jobs.grid(row=2, column=0, sticky="nsew")
        scroll = ttk.Scrollbar(box, orient="vertical", command=self.jobs.yview)
        scroll.grid(row=2, column=1, sticky="ns")
        self.jobs.configure(yscrollcommand=scroll.set)
        self.jobs.bind("<<TreeviewSelect>>", self.on_select)

        self.jobs.tag_configure("recording", foreground=ACCENT)
        for name in ("waiting", "advert", "starting", "stopping", "restarting"):
            self.jobs.tag_configure(name, foreground=WARN)
        self.jobs.tag_configure("finished", foreground=OK)
        for name in ("offline", "stopped"):
            self.jobs.tag_configure(name, foreground=MUTED)
        self.jobs.tag_configure("error", foreground=DANGER)

        detail = ttk.LabelFrame(box, text="  Selected job  ", padding=(12, 10, 12, 12))
        detail.grid(row=3, column=0, columnspan=2, sticky="nsew", pady=(10, 0))
        detail.columnconfigure(0, weight=1)
        self.detail = tk.StringVar(value="Select a job to read its log.")
        ttk.Label(
            detail, textvariable=self.detail, style="Card.TLabel",
            wraplength=560, justify="left",
        ).grid(row=0, column=0, sticky="ew", pady=(0, 6))
        self.warn_var = tk.StringVar(value="")
        self.warn_label = ttk.Label(
            detail, textvariable=self.warn_var, foreground=DANGER,
            background=CARD, wraplength=560, justify="left",
        )
        self.warn_label.grid(row=1, column=0, sticky="ew", pady=(0, 6))
        self.warn_label.grid_remove()

        self.detail_tabs = ttk.Notebook(detail)
        self.detail_tabs.grid(row=2, column=0, columnspan=2, sticky="nsew")
        detail.rowconfigure(2, weight=1)

        log_tab = ttk.Frame(self.detail_tabs, style="Card.TFrame", padding=(2, 8, 2, 2))
        log_tab.columnconfigure(0, weight=1)
        log_tab.rowconfigure(0, weight=1)
        self.detail_tabs.add(log_tab, text="Log")
        self.log = tk.Text(
            log_tab, height=6, wrap="none", state="disabled",
            background="#12151c", foreground="#dfe5f1",
            insertbackground="#dfe5f1", relief="flat", padx=8, pady=6,
            font=("Consolas", 9),
        )
        self.log.grid(row=0, column=0, sticky="nsew")
        log_scroll = ttk.Scrollbar(log_tab, orient="vertical", command=self.log.yview)
        log_scroll.grid(row=0, column=1, sticky="ns")
        self.log.configure(yscrollcommand=log_scroll.set)
        self.log.tag_configure("err", foreground="#ff9aa4")
        self.log.tag_configure("ok", foreground="#7ce3b6")

        files_tab = ttk.Frame(self.detail_tabs, style="Card.TFrame", padding=(2, 8, 2, 2))
        self.detail_tabs.add(files_tab, text="Saved files")
        self._build_files(files_tab)

    def _build_files(self, parent: ttk.Frame) -> None:
        parent.columnconfigure(0, weight=1)
        parent.rowconfigure(1, weight=1)

        self.files_hint = ttk.Label(
            parent,
            text="No saved files yet. Finished recordings show up here.",
            style="Muted.TLabel",
        )
        self.files_hint.grid(row=0, column=0, sticky="w", pady=(0, 6))

        columns = ("name", "size", "when", "folder")
        self.files = ttk.Treeview(
            parent, columns=columns, show="headings", height=5, selectmode="browse"
        )
        for column, title, width, stretch in (
            ("name", "File", 320, True),
            ("size", "Size", 90, False),
            ("when", "Saved", 150, False),
            ("folder", "Folder", 220, True),
        ):
            self.files.heading(column, text=title)
            self.files.column(column, width=width, anchor="w", stretch=stretch)
        self.files.grid(row=1, column=0, sticky="nsew")
        scroll = ttk.Scrollbar(parent, orient="vertical", command=self.files.yview)
        scroll.grid(row=1, column=1, sticky="ns")
        self.files.configure(yscrollcommand=scroll.set)
        self.files.bind("<Double-1>", lambda _event: self.on_play_file())

        bar = ttk.Frame(parent, style="Card.TFrame")
        bar.grid(row=2, column=0, columnspan=2, sticky="ew", pady=(8, 0))
        bar.columnconfigure(0, weight=1)
        self.rec_count = tk.StringVar(value="0 files")
        ttk.Label(bar, textvariable=self.rec_count, style="Muted.TLabel").grid(
            row=0, column=0, sticky="w"
        )
        ttk.Button(bar, text="Play", command=self.on_play_file).grid(
            row=0, column=1, padx=(0, 8)
        )
        ttk.Button(bar, text="Show in folder", command=self.on_reveal_file).grid(
            row=0, column=2
        )

    # -- preferences -------------------------------------------------------- #

    def _load_prefs(self) -> None:
        prefs = read_json(PREFS_FILE)
        prefs = prefs if isinstance(prefs, dict) else {}
        if prefs.get("quality") in QUALITIES:
            self.quality.set(prefs["quality"])
        if isinstance(prefs.get("out"), str) and prefs["out"]:
            self.out.set(prefs["out"])
        self.wait.set(bool(prefs.get("wait")))
        self.mp4.set(bool(prefs.get("mp4", True)))
        self.delete_ts.set(bool(prefs.get("deleteTs")))
        for key, var in (("poll", self.poll), ("segment", self.segment),
                         ("maxMinutes", self.max_minutes)):
            if prefs.get(key) is not None:
                var.set(str(prefs[key]))

    def _save_prefs(self) -> None:
        self.header.set(f"Saving to {display_path(resolve_out(self.out.get()))}")
        write_json(PREFS_FILE, {
            "quality": self.quality.get(),
            "out": self.out.get(),
            "wait": self.wait.get(),
            "poll": self.poll.get(),
            "segment": self.segment.get(),
            "maxMinutes": self.max_minutes.get(),
            "mp4": self.mp4.get(),
            "deleteTs": self.delete_ts.get(),
        })

    # -- actions ------------------------------------------------------------ #

    def payload(self) -> dict:
        return {
            "target": self.target.get().strip(),
            "quality": self.quality.get(),
            "out": self.out.get().strip(),
            "wait": self.wait.get(),
            "poll": self.poll.get(),
            "segment": self.segment.get(),
            "maxMinutes": self.max_minutes.get(),
            "mp4": self.mp4.get(),
            "deleteTs": self.delete_ts.get(),
            "cookie": self.cookie.get("1.0", "end").strip(),
        }

    def on_start(self) -> None:
        data = self.payload()
        if not data["target"]:
            messagebox.showerror(PROG, "Enter a model name or stream URL.", parent=self.root)
            self.target_entry.focus_set()
            return
        self.start_btn.state(["disabled"])
        self.statusbar.set(f"starting {data['target']} ...")
        try:
            job = self.manager.start(data)
        except ValueError as exc:
            messagebox.showerror(PROG, str(exc), parent=self.root)
            self.statusbar.set("ready")
            return
        finally:
            self.start_btn.state(["!disabled"])
        self._save_prefs()
        self.selected = job.id
        self.statusbar.set(f"started {job.target} ({job.id})")
        self._refresh_now()

    def on_stop(self) -> None:
        if not self.selected:
            return
        if not self.manager.stop(self.selected):
            messagebox.showinfo(PROG, "That job has already stopped.", parent=self.root)
        self._refresh_now()

    def on_check(self) -> None:
        if self.checking:
            return
        target = self.target.get().strip()
        if not target:
            messagebox.showerror(PROG, "Enter a model name or stream URL first.",
                                 parent=self.root)
            self.target_entry.focus_set()
            return
        self.checking = True
        self.check_btn.state(["disabled"])
        self.check_btn.configure(text="Checking...")
        self.statusbar.set(f"looking up {target} ...")
        self._show_check("Looking up ...", "")

        payload = self.payload()

        def worker() -> None:
            try:
                result = run_check(payload)
            except Exception as exc:  # never lose the window to a lookup
                result = {"code": None,
                          "output": f"check failed: {exc}", "warning": ""}
            self.check_queue.put(result)

        threading.Thread(target=worker, daemon=True).start()

    def on_select(self, _event=None) -> None:
        selection = self.jobs.selection()
        self.selected = selection[0] if selection else None
        self.refresh_detail()

    def on_open_out(self) -> None:
        path = resolve_out(self.out.get())
        try:
            path.mkdir(parents=True, exist_ok=True)
            open_path(path)
        except OSError as exc:
            messagebox.showerror(PROG, f"Cannot open {path}: {exc}", parent=self.root)

    def selected_file(self) -> str | None:
        selection = self.files.selection()
        return selection[0] if selection else None

    def on_play_file(self) -> None:
        path = self.selected_file()
        if not path:
            messagebox.showinfo(PROG, "Select a saved file first.", parent=self.root)
            return
        try:
            open_path(Path(path))
        except OSError as exc:
            messagebox.showerror(PROG, f"Cannot open the file: {exc}", parent=self.root)

    def on_reveal_file(self) -> None:
        path = self.selected_file()
        if not path:
            messagebox.showinfo(PROG, "Select a saved file first.", parent=self.root)
            return
        try:
            reveal_path(Path(path))
        except OSError as exc:
            messagebox.showerror(PROG, f"Cannot show the file: {exc}", parent=self.root)

    def on_close(self) -> None:
        running = [job for job in self.manager.jobs.values() if job.alive]
        if running:
            keep = messagebox.askyesno(
                PROG,
                f"{len(running)} recording(s) are still running.\n\n"
                "Keep them running in the background? Start this app again to "
                "re-attach to them. Choose No to leave the app open instead.",
                parent=self.root,
            )
            if not keep:
                return
        self.manager.close()
        self.root.destroy()

    # -- refresh ------------------------------------------------------------ #

    def refresh(self) -> None:
        try:
            self._refresh_now()
        finally:
            try:
                self.root.after(REFRESH_MS, self.refresh)
            except tk.TclError:
                pass  # the window is closing

    def _refresh_now(self) -> None:
        """One poll. Never raises: one bad read must not freeze the window."""
        try:
            self._drain_check()
            self._refresh_jobs()
            self._refresh_files()
            self._refresh_cookie_hint()
        except Exception as exc:
            self.statusbar.set(f"refresh error: {exc}")

    def _drain_check(self) -> None:
        try:
            result = self.check_queue.get_nowait()
        except queue.Empty:
            return
        self.checking = False
        self.check_btn.state(["!disabled"])
        self.check_btn.configure(text="Check status")
        self._show_check(result.get("output") or "no output",
                         result.get("warning") or "")
        label = CHECK_LABELS.get(result.get("code"), "error")
        self.statusbar.set(f"check: {label}")

    def _show_check(self, text: str, warning: str) -> None:
        self.check_out.grid()
        self.check_out.configure(state="normal")
        self.check_out.delete("1.0", "end")
        self.check_out.insert("1.0", text)
        self.check_out.configure(state="disabled")
        self.check_warn.set(warning)
        if warning:
            self.check_warn_label.grid()
        else:
            self.check_warn_label.grid_remove()

    def _refresh_jobs(self) -> None:
        snapshot = self.manager.snapshot()
        alive = set()
        for job in snapshot:
            alive.add(job["id"])
            values = (
                job["target"],
                STATUS_LABELS.get(job["status"], job["status"]),
                job.get("note") or f"{job['quality']} · {job['out']}",
                fmt_duration((job["endedAt"] or time.time() * 1000) / 1000
                             - job["startedAt"] / 1000),
                self._next_text(job),
            )
            tag = job["status"]
            if self.jobs.exists(job["id"]):
                self.jobs.item(job["id"], values=values, tags=(tag,))
            else:
                self.jobs.insert("", "end", iid=job["id"], values=values, tags=(tag,))
        for iid in self.jobs.get_children():
            if iid not in alive:
                self.jobs.delete(iid)
                self.last_log.pop(iid, None)
        self.job_count.set(f"{len(snapshot)} job{'s' if len(snapshot) != 1 else ''}")
        if snapshot:
            self.jobs_hint.grid_remove()
        else:
            self.jobs_hint.grid()

        # Only touch the selection when it has to change: selection_set fires
        # <<TreeviewSelect>>, which would re-read the log once a second.
        current = self.jobs.selection()
        if self.selected and self.jobs.exists(self.selected):
            if current != (self.selected,):
                self.jobs.selection_set(self.selected)
        elif not current:
            children = self.jobs.get_children()
            if children:
                self.selected = children[0]
                self.jobs.selection_set(self.selected)
        self.refresh_detail()

    def _next_text(self, job: dict) -> str:
        if job["status"] != "waiting":
            return ""
        parts = []
        next_at = job.get("nextAt")
        fallback_at = job.get("fallbackAt")
        now = time.time() * 1000
        if next_at:
            left = (next_at - now) / 1000
            parts.append(f"lookup in {fmt_short(left)}" if left > 0 else "lookup due")
        if fallback_at:
            left = (fallback_at - now) / 1000
            parts.append(
                f"CDN fallback in {fmt_short(left)}" if left > 0 else "CDN fallback due"
            )
        return " · ".join(parts)

    def refresh_detail(self) -> None:
        job = self.manager.job_data(self.selected)
        if job is None:
            self.detail.set("Select a job to read its log.")
            self.warn_var.set("")
            self.warn_label.grid_remove()
            self._write_log([], "")
            self.stop_btn.state(["disabled"])
            return

        badge = STATUS_LABELS.get(job["status"], job["status"])
        line = f"{job['target']} · {badge} · {job['quality']}"
        if job.get("note"):
            line += f"\n{job['note']}"
        self.detail.set(line)
        warning = job.get("warning") or ""
        self.warn_var.set(warning)
        if warning:
            self.warn_label.grid()
        else:
            self.warn_label.grid_remove()
        self.stop_btn.state(["!disabled"] if job["status"] in
                            ("starting", "recording", "waiting", "stopping", "restarting")
                            else ["disabled"])
        self._write_log(job.get("log") or [], job["id"])

    def _write_log(self, lines: list[str], job_id: str) -> None:
        text = "\n".join(lines)
        if job_id == self.log_job and self.last_log.get(job_id) == text:
            return
        # Follow the tail only when the reader is already there, so a log that
        # grows while you scroll back does not yank the view away.
        stick = job_id != self.log_job or self.log.yview()[1] > 0.98
        self.log_job = job_id
        self.last_log[job_id] = text
        self.log.configure(state="normal")
        self.log.delete("1.0", "end")
        for line in lines:
            tag = ""
            if re.search(r"error|warning|blocked|no data|not found|failed|could not|timed out",
                         line, re.I):
                tag = "err"
            elif re.search(r"is live|recording stopped|saved |done -", line, re.I):
                tag = "ok"
            self.log.insert("end", line + "\n", tag)
        if stick:
            self.log.see("end")
        self.log.configure(state="disabled")

    def _refresh_files(self) -> None:
        recs = self.manager.recordings()
        sig = "|".join(f"{rec['path']}:{rec['size']}" for rec in recs)
        self.rec_count.set(f"{len(recs)} file{'s' if len(recs) != 1 else ''}")
        if recs:
            self.files_hint.grid_remove()
        else:
            self.files_hint.grid()
        if sig == self.last_rec_sig:
            return
        self.last_rec_sig = sig
        selected = self.files.selection()
        self.files.delete(*self.files.get_children())
        for rec in recs:
            when = time.strftime("%Y-%m-%d %H:%M", time.localtime(rec["mtime"] / 1000))
            self.files.insert("", "end", iid=rec["path"], values=(
                rec["name"], human_size(rec["size"]), when, rec["folder"],
            ))
        if selected and self.files.exists(selected[0]):
            self.files.selection_set(selected[0])

    def _refresh_cookie_hint(self) -> None:
        found = read_cookie_file()
        if found is None:
            text = "No cookie file. Paste a Cookie header here if the room needs a session."
        else:
            _, path = found
            try:
                when = time.strftime("%Y-%m-%d %H:%M",
                                     time.localtime(path.stat().st_mtime))
            except OSError:
                when = "unknown"
            text = (f"Using {path.name} (last changed {when}) when this field is "
                    "empty. Kept in memory only.")
        if self.cookie_hint.get() != text:
            self.cookie_hint.set(text)


# --------------------------------------------------------------------------- #
# entry point
# --------------------------------------------------------------------------- #


def ui_lock_holder() -> int | None:
    """The pid of an app that is still running, if any."""
    info = read_json(UI_LOCK)
    if not isinstance(info, dict):
        return None
    pid = info.get("pid")
    if isinstance(pid, int) and pid != os.getpid() and pid_alive(pid):
        return pid
    return None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog=PROG, description="Tkinter desktop app for stripchat_recorder.py."
    )
    parser.add_argument("--version", action="version", version=f"{PROG} {VERSION}")
    parser.parse_args(argv)

    if not RECORDER.is_file():
        print(f"error: {RECORDER.name} is missing - keep this script next to it")
        return 1
    try:
        DEFAULT_OUT.mkdir(parents=True, exist_ok=True)
        STATE.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        print(f"error: cannot create the app folders: {exc}")
        return 1

    root = tk.Tk()
    other = ui_lock_holder()
    if other is not None:
        root.withdraw()
        messagebox.showerror(
            PROG, f"Another window is already running (pid {other}). Use that one."
        )
        root.destroy()
        return 1
    write_json(UI_LOCK, {"pid": os.getpid(), "started": time.time()})

    try:
        window = RecorderWindow(root)
        root.mainloop()
        window.manager.close()
    except KeyboardInterrupt:
        pass
    finally:
        info = read_json(UI_LOCK)
        if isinstance(info, dict) and info.get("pid") == os.getpid():
            try:
                UI_LOCK.unlink()
            except OSError:
                pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
