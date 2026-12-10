# Backlog

The project is public: <https://github.com/23lollo/stripchat-recorder>.
Release 3.0.0 is published, with the two `.exe` files in a zip.

## Next

1. Windows installer: one setup file that installs the UI and the CLI.
2. Update check: compare the local version with the latest release and show a
   notice in the window.
3. Notes for every later release, in the same place.

## Code cleanup

Found in the review of `src/gui.rs`; the app works, these are small fixes:

- Check that a `.part` file is no longer written before looking at its size, so
  an empty file is not removed while a recorder still holds it.
- Rebuild the model draft after Apply, so the folder field and the saved value
  never disagree.
- Keep one draft per page: `Option<SettingsDraft>` and
  `Option<(String, WatchDraft)>` replace the four current fields.
- Let the close wait for the `.part` recovery, or mark the file so the next
  start finishes it.
