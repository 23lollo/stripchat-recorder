use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// A `.part` file younger than this may still belong to a live recorder.
const PART_AGE: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fixed {
    Recovered,
    Removed,
    Skipped,
    Failed,
}

pub struct FixLine {
    pub outcome: Fixed,
    pub message: String,
}

#[derive(Default)]
pub struct FixSummary {
    pub found: usize,
    pub recovered: usize,
    pub removed: usize,
    pub skipped: usize,
    pub failed: usize,
}

/// Find the old `.part` files in a folder and finish each one with `ffmpeg`.
pub fn fix_folder(folder: &Path, ffmpeg: &str) -> (FixSummary, Vec<FixLine>) {
    let mut paths = Vec::new();
    collect_parts(folder, 0, &[], &mut paths);
    let mut summary = FixSummary {
        found: paths.len(),
        ..FixSummary::default()
    };
    let mut lines = Vec::new();
    for path in paths {
        let line = finish_part(&path, ffmpeg);
        match line.outcome {
            Fixed::Recovered => summary.recovered += 1,
            Fixed::Removed => summary.removed += 1,
            Fixed::Skipped => summary.skipped += 1,
            Fixed::Failed => summary.failed += 1,
        }
        lines.push(line);
    }
    (summary, lines)
}

pub fn collect_parts(dir: &Path, depth: usize, protected: &[PathBuf], out: &mut Vec<PathBuf>) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if protected.iter().any(|folder| path.starts_with(folder)) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            collect_parts(&path, depth + 1, protected, out);
            continue;
        }
        let is_part = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("part"));
        if !is_part {
            continue;
        }
        let old = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|age| age > PART_AGE);
        if old {
            out.push(path);
        }
    }
}

/// Turn a leftover `.part` into a file that opens in a player.
pub fn finish_part(path: &Path, ffmpeg: &str) -> FixLine {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let skipped = |text: String| FixLine {
        outcome: Fixed::Skipped,
        message: text,
    };
    if !file_is_idle(path) {
        return skipped(format!("{name}: still being written, left alone"));
    }
    let size = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    if size == 0 {
        return match fs::remove_file(path) {
            Ok(()) => FixLine {
                outcome: Fixed::Removed,
                message: format!("{name}: empty file removed"),
            },
            Err(_) => skipped(format!("{name}: empty file, still in use")),
        };
    }
    let container = if part_is_ts(path) { "ts" } else { "mp4" };
    let target = path.with_extension(container);
    let mp4_target = path.with_extension("mp4");
    if remux_file(path, &mp4_target, ffmpeg) {
        return match fs::remove_file(path) {
            Ok(()) => FixLine {
                outcome: Fixed::Recovered,
                message: format!("{name}: recovered as {}", file_label(&mp4_target)),
            },
            Err(_) => {
                let _ = fs::remove_file(&mp4_target);
                skipped(format!("{name}: still in use, left alone"))
            }
        };
    }
    let _ = fs::remove_file(&mp4_target);
    match fs::rename(path, &target) {
        Ok(()) => FixLine {
            outcome: Fixed::Recovered,
            message: format!("{name}: recovered as {}", file_label(&target)),
        },
        Err(err) => FixLine {
            outcome: Fixed::Failed,
            message: format!("{name}: could not recover the file ({err})"),
        },
    }
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn file_is_idle(path: &Path) -> bool {
    let first = fs::metadata(path).map(|meta| meta.len()).ok();
    std::thread::sleep(Duration::from_millis(1500));
    let second = fs::metadata(path).map(|meta| meta.len()).ok();
    first.is_some() && first == second
}

fn part_is_ts(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut first = [0u8; 1];
    file.read_exact(&mut first).is_ok() && first[0] == 0x47
}

fn remux_file(source: &Path, target: &Path, ffmpeg: &str) -> bool {
    let mut command = Command::new(ffmpeg);
    command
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
        .arg(target);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::part_is_ts;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn spots_ts_files_by_the_first_byte() {
        let dir: PathBuf =
            std::env::temp_dir().join(format!("stripchat-parts-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp folder");
        let ts = dir.join("a.part");
        fs::write(&ts, b"G0123").expect("write ts");
        assert!(part_is_ts(&ts));
        let mp4 = dir.join("b.part");
        fs::write(&mp4, b"\0\0\0 ftyp").expect("write mp4");
        assert!(!part_is_ts(&mp4));
        let _ = fs::remove_dir_all(&dir);
    }
}
