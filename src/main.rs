use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;

use stripchat_recorder::{api, gui, hls, log, options, parts, record, VERSION};

use options::Options;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|arg| arg == "--gui") {
        return ExitCode::from(gui::run() as u8);
    }
    if args.iter().any(|arg| arg == "-V" || arg == "--version") {
        println!("stripchat-recorder {VERSION}");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print!("{}", options::HELP);
        return ExitCode::SUCCESS;
    }

    let opts = match options::parse_args(&args) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    if let Some(folder) = opts.fix.clone() {
        return fix_parts(folder, opts.ffmpeg.clone());
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("error: cannot start the async runtime: {err}");
            return ExitCode::from(1);
        }
    };
    match runtime.block_on(cli_run(opts)) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

async fn cli_run(opts: Options) -> Result<u8> {
    log::line(&format!(
        "stripchat-recorder {VERSION} - record only streams you have the right to record."
    ));
    loop {
        if stop_file_exists() {
            log::line("stop file found - exiting");
            return Ok(0);
        }
        let room = match api::resolve(&opts.target, &opts).await {
            Ok(room) => room,
            Err(err) if opts.wait && retryable(&err) => {
                log::warn(&format!("{err} - checking again in {}s", opts.poll));
                if !pause(opts.poll).await {
                    return Ok(0);
                }
                continue;
            }
            Err(err) => return Err(err),
        };
        print_state(&room, &opts);

        if room.is_live && room.playlist.is_some() {
            if opts.check {
                return Ok(0);
            }
            record::record(&room, &opts).await?;
            return Ok(0);
        }
        if opts.check {
            return Ok(if room.advert() { 4 } else { 3 });
        }
        if !opts.wait {
            log::warn(if room.advert() {
                "the CDN is serving an advert/preview, not the live stream; \
                 rerun with --wait to keep checking"
            } else {
                "offline right now - rerun with --wait to record when it starts"
            });
            return Ok(if room.advert() { 4 } else { 3 });
        }
        log::line(&format!(
            "{} - checking again in {}s",
            if room.advert() {
                "advert/preview only"
            } else {
                "offline"
            },
            opts.poll
        ));
        if !pause(opts.poll).await {
            return Ok(0);
        }
    }
}

fn fix_parts(folder: PathBuf, ffmpeg: String) -> ExitCode {
    println!("Looking for old .part files in {}", folder.display());
    let (summary, lines) = parts::fix_folder(&folder, &ffmpeg);
    for line in &lines {
        println!("{}", line.message);
    }
    if summary.found == 0 {
        println!("No old .part files found.");
        return ExitCode::SUCCESS;
    }
    println!();
    println!(
        "Done: {} found, {} recovered, {} empty removed, {} skipped, {} failed.",
        summary.found, summary.recovered, summary.removed, summary.skipped, summary.failed
    );
    if summary.failed > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn stop_file_exists() -> bool {
    std::env::var("STRIPCHAT_STOP_FILE")
        .ok()
        .is_some_and(|path| std::path::Path::new(&path).exists())
}

/// Sleep in one second steps so a GUI stop file works while the recorder waits.
async fn pause(seconds: u64) -> bool {
    for _ in 0..seconds {
        if stop_file_exists() {
            log::line("stop file found - exiting");
            return false;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    true
}

fn retryable(err: &anyhow::Error) -> bool {
    let text = err.to_string().to_lowercase();
    [
        "rate limited",
        "throttled",
        "timed out",
        "network error",
        "playlist",
        "challenged",
    ]
    .iter()
    .any(|part| text.contains(part))
}

fn print_state(room: &api::Room, opts: &Options) {
    match room.model_id {
        Some(id) => println!("Model:   {}  (#{id})", room.username),
        None => println!("Model:   {}", room.username),
    }
    println!("Status:  {}", room.label());
    if let Some(stream) = &room.stream_name {
        println!("Stream:  {stream}");
    }
    if let Some(server) = &room.server {
        println!("Server:  {server}");
    }
    if !room.variants.is_empty() {
        let chosen = hls::pick_variant(&room.variants, &opts.quality)
            .ok()
            .flatten();
        println!("Quality: {}", hls::summary(&room.variants, chosen));
    }
}

#[cfg(test)]
mod tests {
    use super::retryable;
    use anyhow::anyhow;

    #[test]
    fn retries_only_transient_errors() {
        assert!(retryable(&anyhow!("rate limited by Stripchat (HTTP 429)")));
        assert!(retryable(&anyhow!("network error talking to the page")));
        assert!(retryable(&anyhow!("no HLS playlist answered")));
        assert!(!retryable(&anyhow!("no model named 'x' (HTTP 404)")));
    }
}
