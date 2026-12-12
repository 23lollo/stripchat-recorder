# Stripchat Recorder (Rust)

[github.com/23lollo/stripchat-recorder](https://github.com/23lollo/stripchat-recorder)

A live stream recorder for Stripchat, rewritten in Rust. Two programs share one
core:

- `stripchat-recorder` — command line recorder and status checker
- `stripchat-ui` — desktop window (egui), no browser and no server

The window follows a list of models and records them when they go live. No
account, login or cookie is used.
ffmpeg is used only to remux a finished recording into a faststart `.mp4`.

## Build

```bash
cargo build --release
```

Binaries land in `target/release/`:

- `stripchat-recorder.exe`
- `stripchat-ui.exe`

Requirements: Rust 1.85 or newer, ffmpeg on PATH for the MP4 remux, and an
internet connection.

## Releases

Every push to `main` runs the tests and builds the two `.exe` files on Windows;
the files stay attached to the workflow run. To publish a release, push a tag
that matches the version in `Cargo.toml`:

```bash
git tag v3.0.2
git push origin v3.0.2
```

The workflow checks that the tag and the version agree, then creates the
release with `stripchat-recorder.exe`, `stripchat-ui.exe` and the zip of both.
A rerun fills the existing release instead of making a second one.

You can also run it by hand from Actions → Build and test → Run workflow. A
manual run tests, builds and zips, but it never publishes a release, even on a
tag.

## Command line

```bash
# record a model now, best quality, into recordings/<name>/
stripchat-recorder some_model

# wait for the model and record when the stream starts
stripchat-recorder https://stripchat.com/some_model --wait

# 720p, a new file every 30 minutes
stripchat-recorder some_model -q 720p --segment-minutes 30

# status only: exit 0 live, 3 offline, 4 advert/preview
stripchat-recorder --check some_model

# recover old .part files left by a crash, in any folder
stripchat-recorder --fix recordings
```

Stop with `Ctrl+C`: the current file is closed and remuxed. A stop file can do
the same (see the desktop app).

| Option | Default | Meaning |
| --- | --- | --- |
| `target` | — | username, room URL, or a direct `.m3u8` URL |
| `-o, --out DIR` | `recordings` | output folder |
| `-q, --quality` | `best` | `best`, `worst`, or a height such as `1080p` |
| `--wait` | off | keep checking while the model is offline |
| `--poll SEC` | `60` | seconds between offline checks (minimum 5) |
| `--segment-minutes N` | off | start a new file every N minutes |
| `--max-minutes N` | off | stop the run after N minutes |
| `--mp4 / --no-mp4` | `--mp4` | remux the `.ts` when a file finishes |
| `--delete-ts` | off | delete the `.ts` after a successful remux |
| `--timeout SEC` | `15` | HTTP timeout |
| `--connections N` | `6` | parallel segment downloads, capped at 32 |
| `--ffmpeg PATH` | PATH lookup | binary used for the remux and for `--fix` |

Exit codes: `0` done, `1` error, `2` bad usage, `3` offline, `4` advert/preview.

## How it records

1. The username becomes a model id through the public
   `/api/front/users/user-ids` endpoint, and the model list gives the live
   status. No account, login or cookie is used.
2. The HLS master playlist is built from the model id, the variant matching
   `--quality` is chosen, and the media playlist is checked. Mouflon-obfuscated
   playlists are decoded with the public key list. A VOD, `ENDLIST`, or
   `MOUFLON-ADVERT` playlist is refused, so an advert is never saved.
3. Segments are downloaded by a **bounded pool**: one semaphore, `--connections`
   permits (default 6). It is a cap, not a flood. The HTTP client reuses
   connections (keep-alive / HTTP/2).
4. Each segment is appended to a temporary file as soon as its turn in the
   sequence comes. Fragmented MP4 streams start with their init segment. Only a
   few segments sit in memory; the file grows on disk. The playlist is
   refreshed every half target duration, so a long show uses flat memory. If the
   playlist stops answering, the recorder retries in the same run with pauses of
   2, 4, 8, 16, then 30 seconds, and keeps writing into the same file. A stop
   request still ends it at once. After ten minutes without an answer it closes
   the file.
5. `Ctrl+C`, the stop file, `--max-minutes`, or an `ENDLIST` ends the run. The
   recording is then remuxed with `ffmpeg -c copy` when MP4 output is enabled.

If the same room keeps serving an advert, the recorder refuses it each time.
`--wait` keeps checking, but it will not record an advert. Rooms that only
stream over WebRTC/MMP (no live HLS) cannot be recorded by this tool.

Encrypted HLS (`AES-128`) is refused; this recorder does not decrypt.

## Desktop window

```bash
target/release/stripchat-ui.exe
```

On Windows you can double-click `start_gui.bat`. The window has one screen:

- The add field sits at the top. Enter a model name or profile URL and press
  **Add**.
- The list shows status, auto record, recording time, total size and last file.
  Select a model, then Record now, Stop, toggle auto record, open its folder,
  open **Settings** or remove it. **Settings** shows quality, maximum duration,
  save folder, keep files, delete older, totals and recent live/offline changes
  for that model. **< Back** returns to the list.

**Keep files** keeps only the newest N recordings of a model; 0 keeps all.
**Delete older** removes a model's files older than X days; 0 never deletes.
The check runs after a recording ends and every five minutes. The `.mp4` and its
`.ts` count as one recording.

The gear in the header opens **Settings**. It holds the save folder with
**Browse** and **Open**, the quality, the check interval, the maximum recording
length, the split interval, Remux to MP4, Keep `.ts` and Stop when offline.
**Max recording** stops the run after that time and turns auto record off, so
it does not start again; 0 means no limit. **Split every** starts a new file
after that time; 0 keeps one file. **Keep free** is off by default; 0 keeps it off. When you
set a size, it stops a recording as soon as the disk of its folder has less
free space than that, and refuses to start a new one, also when a model saves
to another disk. Click **Apply** to save. A theme switch
in the header toggles light and dark; the choice is saved in `.ui/gui.json` and
restored on the next start. The activity panel can be hidden and stays hidden.
**Start monitoring** checks the followed models every interval in Settings;
auto record starts a recording when a model is live and stops it when the model
goes offline. Add at least one model before starting. Settings, models, live
history and jobs are saved in `.ui/`.

Each job is a separate recorder process. Its log and stop file live in `.ui/`.
Closing the window stops the active recorders and waits up to 20 seconds, so
each one finishes its file. A `.part` conversion in progress is waited for too. Stop finishes the current file too. Only one window
runs at a time (`.ui/gui.lock`).

A recorder writes `<model>_<date>_<time>.part` and renames or remuxes it when it
ends. If the app or the recorder is killed, the file stays `.part`. The window
looks for old `.part` files every minute and converts them to MP4 with ffmpeg
(or renames them to `.ts` when ffmpeg fails), so they open in a player. The CLI
does the same on demand with `stripchat-recorder --fix DIR`, also on another
folder, and prints a summary at the end. `--ffmpeg PATH` picks the binary, so
`--fix` works where ffmpeg is not on PATH.

**Library** lists the saved files with a preview frame, duration and size, and
searches by model or file name. **Model** and **Date** narrow the list, and
**Sort** orders it by date, size, length or name. A checkbox selects a file;
**Select all** picks every file that matches the filters. **Open selected**
opens them in the default player. **Recycle...** asks for a second click, then
moves the files and their `.ts` twin to the Windows Recycle Bin. A recording
that lost segments shows a `gaps: N` badge; a complete one shows `complete`.
The recorder writes a small `.health.json` sidecar only when it lost a segment.
It reads finished files only, in the background, so recordings keep running. Duration comes from the file content: the
MP4 header, or the timestamps of a `.ts`. Other files fall back to an estimate
from the time in the file name to the last change of the file. A `.ts` with its `.mp4` twin counts once. Preview frames are
cached in `.ui/thumbs`; a frame is made again only when the file changes, and
frames of files no longer listed are removed.

At startup the window asks GitHub for the latest release. When a newer one
exists, a small banner shows **Open release** and **Dismiss**; a dismissed
version stays hidden until the next one. A failed check, for example offline,
stays quiet.

Settings are also reachable while a recording runs; they apply to new
recordings.

A recorder that stays alive but writes nothing for three minutes is killed and
started again, at most twice; after that auto record turns off and the activity
panel says why. The new run counts from the start of the session, so the time
already recorded is part of **Max recording** and a restart does not extend the
limit. The same happens when a recorder stops with an error and starts again
within five minutes; after a normal end or an offline model the next recording
starts from zero.

A followed model with auto record on is started again after a short cooldown,
also after a failed start such as an advert loop. A run stopped by **Max
recording** is the exception: auto record turns off.

## Roadmap

The next steps are in [TODO.md](TODO.md). To report a bug or ask for a feature,
open an [issue](https://github.com/23lollo/stripchat-recorder/issues).

## Legal

This is a personal-use tool. Record only streams you have the right to record,
follow Stripchat's terms and the performers' rights, and follow the law where
you live. Do not redistribute recordings without permission.

## License

MIT. See [LICENSE](LICENSE).
