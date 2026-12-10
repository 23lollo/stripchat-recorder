# Backlog

The project is public: <https://github.com/23lollo/stripchat-recorder>.
Release 3.0.0 is published. These items go into the next release.

## Done since 3.0.0

- Review fixes in `src/gui.rs`: idle check before the size of a `.part`, model
  draft rebuilt after Apply, one draft per page, close waits for the recovery.
- Disk space guard: **Keep free** stops the recordings and refuses new ones,
  also on a model's own disk. Off by default, so it never stops a recording
  unless the user sets it.

## Next

1. Watchdog: restart a recorder that is alive but writes nothing for N seconds.
2. Retention per model: keep the last N files, or X days/GB.
3. `--fix` in the CLI: recover `.part` files in any folder.
4. Update check against the latest release.
5. Library: local index (SQLite) with search and thumbnails.
6. Windows installer.
7. Builds for macOS and Linux.

## Code signing

Not planned. A certificate that removes the SmartScreen warning costs money:
an OV certificate is about $130-300 a year, and Azure Artifact Signing is about
$120 a year but is not open to individuals in Italy. SignPath Foundation signs
open-source releases for free, but the publisher shown is SignPath Foundation,
not the author.
