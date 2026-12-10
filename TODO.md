# Backlog

The project is public: <https://github.com/23lollo/stripchat-recorder>.
Release 3.0.0 is published. These items go into the next release.

## Done since 3.0.0

- Review fixes in `src/gui.rs`: idle check before the size of a `.part`, model
  draft rebuilt after Apply, one draft per page, close waits for the recovery.
- Disk space guard: **Keep free** stops the recordings and refuses new ones,
  also on a model's own disk. Off by default, so it never stops a recording
  unless the user sets it.
- Watchdog: a recorder that writes nothing for three minutes restarts, up to
  twice, then auto record turns off. The restarted run counts the time already
  recorded: the limit is measured from the start of the session, also when a
  recorder stops with an error and starts again within five minutes. A normal
  end or an offline model starts from zero.
- Retention per model: **Keep files** (newest N) and **Delete older** (X days).
  Checked after each recording and every five minutes.
- `--fix DIR` in the CLI: recovers old `.part` files in any folder with the same
  code as the window, and prints a summary. `--ffmpeg` picks the binary.
- Update check: the window compares its version with the latest GitHub release
  in the background and shows a banner with Open release and Dismiss.
- Library page: local index (`.ui/library.json`) with search, duration, size and
  preview frames. The scan and the frames run in background threads and only
  read finished files.

## Next

1. Windows installer.
2. Builds for macOS and Linux.

## Code signing

Not planned. A certificate that removes the SmartScreen warning costs money:
an OV certificate is about $130-300 a year, and Azure Artifact Signing is about
$120 a year but is not open to individuals in Italy. SignPath Foundation signs
open-source releases for free, but the publisher shown is SignPath Foundation,
not the author.
