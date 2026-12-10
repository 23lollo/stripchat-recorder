# Stripchat Recorder

A small command-line recorder for Stripchat live streams. It looks up a model
through Stripchat's public front API, picks the HLS variant you asked for, and
pipes the stream into `ffmpeg` with stream copy (no re-encoding, so it uses
almost no CPU).

Written for Windows/macOS/Linux. Python 3.9+ and **no pip packages** — it only
uses the standard library; all the real work is done by `ffmpeg`.

## Requirements

- Python 3.9 or newer
- `ffmpeg` on your PATH (with `ffprobe` next to it)
  - Windows: `winget install Gyan.FFmpeg` (or `scoop install ffmpeg`)
  - macOS: `brew install ffmpeg`
  - Debian/Ubuntu: `sudo apt install ffmpeg`

Check it works:

```bash
ffmpeg -version
python stripchat_recorder.py --version
```

## Quick start

```bash
# record a model right now, best quality, into recordings/<name>/
python stripchat_recorder.py some_model

# same, but wait for them to come online and record when they do
python stripchat_recorder.py some_model --wait

# 720p, split into a new file every 30 minutes
python stripchat_recorder.py https://stripchat.com/some_model -q 720p --segment-minutes 30

# just tell me whether they are live and what the playlist is
python stripchat_recorder.py --check some_model
```

Stop with `Ctrl+C` — ffmpeg finalises the current file, then it is remuxed to a
seekable `.mp4` (unless you passed `--no-mp4`).

## Tests

The alternate-CDN fallback regression test uses only the standard library and
a fake CDN, so it makes no network requests:

```bash
python -m unittest -v test_cdn_fallback
```

## Desktop app

Prefer buttons to flags? `stripchat_gui.py` is a Tkinter desktop app that
drives the same recorder, with no browser and no server:

```bash
python stripchat_gui.py
```

It offers the same choices as the CLI through a form: stream, quality, output
folder, `--wait`, segmentation, max minutes, MP4/TS handling and the cookie.
The jobs table lists every recording with its status label, note and elapsed
time, and a waiting job shows when its next lookup or alternate-CDN fallback is
due, so a deliberate wait does not look like a stall. Selecting a job shows its
live log; Stop finishes the current file. The Saved files tab lists your
recordings: Play opens one in your default player, Show in folder reveals it.
On Windows you can also double-click `start_gui.bat`.

Jobs survive the window. Each recording keeps its own log and status in `.ui/`
next to the scripts, so if you close the app, kill it, or the window is lost,
the recorder keeps recording. Start the app again and it re-attaches to those
jobs: same rows, live log history and Stop button. That is why closing the app
asks first and leaves recordings running; the CLI still stops its own recording
with `Ctrl+C`.

If a recorder dies unexpectedly - not a normal finish, an offline model, or a
setup error - the app relaunches it up to three times, waiting 5, 10 and 20
seconds. The row's note shows the retry once one has been used, and Stop cancels
a pending retry; a run that lasts ten minutes earns a fresh budget. The launch
command is stored in `.ui/jobs.json` without the cookie, so retries still work
after restarting the app. A retry that is already waiting when the app closes
is not resumed: start that job again.

Only one window runs at a time - a second one refuses to start. The same model
cannot be recorded twice: a username and its room URL count as the same model,
both within one window and across a restart. A direct `.m3u8` link is matched
against the same link only, because the app cannot know which model it belongs
to before the recorder resolves it.

Nothing listens on a port, so there is no login to add. Cookies typed into the
window are kept in memory only; a `cookie.txt` / `cookies.txt` next to the
script is picked up automatically when the field is empty (it is git-ignored)
and its path and last-change time are shown under the field.

## Notifications

Optional webhook messages for unattended runs. Notifications are off until
you configure a URL; put it in `.ui/notify.json` (`git`-ignored, never commit
it) or set `STRIPCHAT_WEBHOOK`:

```json
{
  "url": "https://example.com/hook",
  "events": ["recording_started", "recording_finished", "error", "low_disk", "repeated_clip"],
  "min_free_gb": 5
}
```

| Event | When |
| --- | --- |
| `recording_started` | a capture begins |
| `recording_finished` | a capture is saved, with its file, size and duration |
| `error` | a recorder process exits with an error (so an automatic retry can send more than one) |
| `low_disk` | free space is below `min_free_gb` (default 5), at most every 30 minutes |
| `repeated_clip` | the first duplicate of a repeated-clip streak is skipped |

`events` defaults to all five; an empty list disables notifications. The
optional `timeout` is the webhook request timeout in seconds (default 8).
`STRIPCHAT_NOTIFY_CONFIG` points the recorder at a different JSON file. Posts
are best effort and never interrupt recording: failures are ignored and not
retried. The body is JSON with `event`, `title`, `message`, `text` and
`content` (the last two are identical, for Discord/Slack-style hooks), `time`,
`source`, `target`, plus event-specific fields such as `file`, `size`,
`duration`, `free_gb`, `quality` or `repeats`. The recorder sends these, so
they work with the app closed too.

## Options

| Option | Default | Meaning |
| --- | --- | --- |
| `target` | — | username, `stripchat.com` room URL, or a direct `.m3u8` URL |
| `-o, --out DIR` | `recordings` | where recordings are written |
| `-q, --quality` | `best` | `best`, `worst`, or a height such as `1080p`, `720p`, `480p` |
| `--wait` | off | keep polling and record whenever the model goes live |
| `--poll SEC` | `60` | seconds between offline checks (minimum 5) |
| `--segment-minutes N` | off | start a new file every N minutes |
| `--max-minutes N` | off | stop the whole run after N minutes |
| `--mp4 / --no-mp4` | `--mp4` | remux the `.ts` into a faststart `.mp4` when a file finishes |
| `--delete-ts` | off | delete the `.ts` after a successful remux |
| `--cookie VALUE` | `$STRIPCHAT_COOKIE` | `Cookie` header, or `@file` to read it from a file |
| `--ffmpeg PATH` | PATH lookup | explicit ffmpeg binary |
| `--timeout SEC` | `15` | HTTP timeout for API/CDN requests |
| `--status-every SEC` | `30` | how often to print a progress line |
| `--check` | off | report status/playlist and exit (0 = live, 3 = offline, 4 = advert/preview only) |

The desktop app exposes these same options through its form; it has no
command-line flags beyond `--version`.

Files are written as `recordings/<username>/<username>_YYYYmmdd_HHMMSS.ts`
(plus a matching `.mp4` when remuxed).

## Cloudflare, the age gate, and cookies

Stripchat's JSON API sits behind Cloudflare bot management and answers `403` or
`418` to anything that is not a real browser, including `curl` and plain Python.
That is no longer a blocker: when the API refuses, the recorder reads the public
room page instead and takes the same stream name from its embedded
`viewCamBase` data, so a public room needs no cookie at all.

A cookie is still useful for age-gated rooms, for tracing a stubborn block, or
as a faster path when the page layout changes:

1. Open the site in your browser and complete the age verification.
2. Copy the full `Cookie` request header value from devtools → Network → the
   `.../cam` request.
3. Store it in a file (one line) and use it:

```bash
python stripchat_recorder.py some_model --cookie @cookie.txt
# or set it for the session
set STRIPCHAT_COOKIE=...      # Windows cmd
export STRIPCHAT_COOKIE=...   # bash
```

A browser export often lists the same cookie for both `stripchat.com` and
`.stripchat.com`; the recorder sends each name once, using the value scoped to
the exact host (`stripchat.com`) when both are present.

Keep that cookie private: it is a live session token.

## How it works

1. `GET https://stripchat.com/api/front/v2/models/username/<name>/cam` gives
   `cam.streamName`, `cam.viewServers` and the model's live status. If that is
   blocked, `GET https://stripchat.com/<name>` gives the same stream name from
   the page's `viewCamBase` block.
2. The playlist is probed from the known CDN hosts
   (`edge-hls.doppiocdn.media`, `edge-hls.doppiocdn.com`,
   `edge-hls.strpst.com`, and the per-server `b-<n>.doppiocdn.*` hosts) until
   one returns a real `#EXTM3U`. If the first answering host serves a VOD,
   `--wait` checks one alternate host every 10 minutes instead of probing every
   CDN shape on every poll.
3. The master playlist is parsed, the variant matching `--quality` is chosen.
4. `ffmpeg -c copy` records it, with reconnect flags so a CDN hiccup resumes
   instead of ending the file.

## Troubleshooting

- **"ffmpeg was not found on PATH"** — install it or pass `--ffmpeg`.
- **HTTP 403 / 418 from the API** — Cloudflare. The recorder falls back to the
  room page by itself (you will see a warning); if that also fails, pass
  `--cookie` (above) or a `.m3u8` URL from your browser's network tab.
- **HTTP 406 / 429** — the site is throttling this machine, not missing the
  room. Without `--wait` the run stops with that message; with `--wait` it
  backs off for 5, 10, 20, then 30 minutes and keeps trying, and those waits
  do not count towards the five-lookup failure limit.
- **`reports live but no HLS playlist answered`** — private/exclusive show, or
  the CDN moved. Try `--wait`.
- **`advert/preview only` / `VOD playlist (not live)`** — the room page says
  live, or a direct `.m3u8` was given, but the playlist is a short advert,
  preview or other VOD. The recorder refuses to save it; the app labels the
  job `advert only`, not offline. With `--wait` a room keeps being checked,
  and alternate CDN hosts are retried slowly in case one still has the live
  feed. If the room is private, refresh the cookie. Local `.m3u8` files are
  still recorded, so test playlists keep working.
- **Recording stops after a few seconds** — the model went offline or switched
  to a private show; `--wait` will keep watching.
- **The same short clip is saved over and over** — some rooms report `live`
  while serving one looped clip. With `--wait`, the recorder hashes every
  capture, deletes one that is byte-identical to the previous capture, and
  backs the check interval off (doubling from `--poll`, up to 30 minutes) so it
  keeps watching without filling the disk.
- **`.ts` but no `.mp4`** — remux failed (unusual codecs); the `.ts` is intact
  and plays in VLC/mpv.

## Legal

This is a personal-use tool. Only record streams you have the right to record,
respect Stripchat's terms of service and the performers' rights, and follow the
law where you live. Do not redistribute recordings without permission.
