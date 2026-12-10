use std::path::PathBuf;

use anyhow::{bail, Result};

pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36";

#[derive(Clone, Debug)]
pub struct Options {
    pub target: String,
    pub out: PathBuf,
    pub quality: String,
    pub wait: bool,
    pub poll: u64,
    pub segment_minutes: Option<f64>,
    pub max_minutes: Option<f64>,
    pub mp4: bool,
    pub delete_ts: bool,
    pub timeout: u64,
    pub check: bool,
    pub fix: Option<PathBuf>,
    pub ffmpeg: String,
    pub connections: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            target: String::new(),
            out: PathBuf::from("recordings"),
            quality: "best".into(),
            wait: false,
            poll: 60,
            segment_minutes: None,
            max_minutes: None,
            mp4: true,
            delete_ts: false,
            timeout: 15,
            check: false,
            fix: None,
            ffmpeg: "ffmpeg".into(),
            connections: 6,
        }
    }
}

fn value(args: &[String], index: &mut usize, flag: &str) -> Result<String> {
    *index += 1;
    match args.get(*index) {
        Some(v) => Ok(v.clone()),
        None => bail!("{flag} needs a value"),
    }
}

pub fn parse_args(args: &[String]) -> Result<Options> {
    let mut opts = Options::default();
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "-o" | "--out" => opts.out = PathBuf::from(value(args, &mut index, arg)?),
            "-q" | "--quality" => opts.quality = value(args, &mut index, arg)?,
            "--wait" => opts.wait = true,
            "--poll" => opts.poll = value(args, &mut index, arg)?.parse()?,
            "--segment-minutes" => {
                opts.segment_minutes = Some(value(args, &mut index, arg)?.parse()?)
            }
            "--max-minutes" => {
                opts.max_minutes = Some(value(args, &mut index, arg)?.parse()?)
            }
            "--mp4" => opts.mp4 = true,
            "--no-mp4" => opts.mp4 = false,
            "--delete-ts" => opts.delete_ts = true,
            "--timeout" => opts.timeout = value(args, &mut index, arg)?.parse()?,
            "--ffmpeg" => opts.ffmpeg = value(args, &mut index, arg)?,
            "--connections" => {
                opts.connections = value(args, &mut index, arg)?.parse()?;
            }
            "--check" => opts.check = true,
            "--fix" => opts.fix = Some(PathBuf::from(value(args, &mut index, arg)?)),
            other if other.starts_with('-') => bail!("unknown option: {other}"),
            other => {
                if !opts.target.is_empty() {
                    bail!("give one target only");
                }
                opts.target = other.to_string();
            }
        }
        index += 1;
    }
    if let Some(folder) = &opts.fix {
        if !opts.target.is_empty() {
            bail!("--fix takes one folder only");
        }
        if !folder.is_dir() {
            bail!("{} is not a folder", folder.display());
        }
        return Ok(opts);
    }
    if opts.target.is_empty() {
        bail!("no target given - use a model name, a room URL, or a .m3u8 URL");
    }
    if opts.poll < 5 {
        opts.poll = 5;
    }
    if opts
        .segment_minutes
        .is_some_and(|m| !m.is_finite() || m <= 0.0)
    {
        bail!("--segment-minutes must be a number greater than zero");
    }
    if opts.max_minutes.is_some_and(|m| !m.is_finite() || m <= 0.0) {
        bail!("--max-minutes must be a number greater than zero");
    }
    if opts.timeout == 0 {
        bail!("--timeout must be at least 1 second");
    }
    opts.connections = opts.connections.clamp(1, 32);
    Ok(opts)
}

pub const HELP: &str = concat!(
    "stripchat-recorder ",
    env!("CARGO_PKG_VERSION"),
    " - record streams you have the right to record.

Usage:
  stripchat-recorder <model|room URL|.m3u8 URL> [options]
  stripchat-recorder --gui
  stripchat-recorder --check <target>
  stripchat-recorder --fix DIR

Options:
  -o, --out DIR             output folder (default: recordings)
  -q, --quality Q           best, worst, or a height such as 720p
      --wait                keep checking until the model is live
      --poll SEC            seconds between offline checks (minimum 5)
      --segment-minutes N   start a new file every N minutes
      --max-minutes N       stop the whole run after N minutes
      --mp4 / --no-mp4      remux the .ts into .mp4 when a file finishes
      --delete-ts           delete the .ts after a successful remux
      --timeout SEC         HTTP timeout (default: 15)
      --connections N       parallel segment downloads per run (default: 6)
      --ffmpeg PATH         ffmpeg binary used for the remux and for --fix
      --check               report status and exit (0 live, 3 offline, 4 advert)
      --fix DIR             recover old .part files in DIR and exit
  -h, --help                show this help
  -V, --version             show the version
"
);
