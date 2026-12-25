//! FrameSkald entry point.
mod control;
mod mcp;
mod portal;
mod recorder;

use std::error::Error;
use std::time::Duration;

use recorder::{DEFAULT_SECONDS, Mode, Phase};
use tokio::sync::watch;

type AppResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const HELP: &str = "FrameSkald — local, silent video capture on Wayland

Usage:
  frameskald sample [SECONDS]       Save a generated test clip (default: 3 s)
  frameskald window [MAX_SECONDS]   Confirm and select one window (default: 120 s)
  frameskald mcp [--allow-window]   Serve stdio tools; synthetic-only by default
  frameskald --help

A real capture always requires an affirmative local prompt and the OS window chooser.
Stop using the visible recording dialog or Ctrl-C. Clips stay on this computer.";

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("FrameSkald: {err}");
        std::process::exit(1);
    }
    // A canceled MCP stdio read may be blocked waiting for its client to close stdin.
    // The server has already canceled and joined any recording at this point.
    std::process::exit(0);
}

fn report_clip(clip: &recorder::Clip) {
    let prefix = if let Some(reason) = clip.partial {
        eprintln!("{}", reason.notice());
        "Saved partial clip:"
    } else {
        "Saved"
    };
    println!(
        "{prefix} {} ({} bytes, {:.1} s)",
        clip.path.display(),
        clip.bytes,
        clip.elapsed.as_secs_f64()
    );
}

async fn run() -> AppResult<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.as_slice(), [])
        || matches!(args.as_slice(), [cmd] if cmd == "--help" || cmd == "-h")
    {
        println!("{HELP}");
        return Ok(());
    }
    let (ctrl_tx, mut ctrl) = watch::channel(false);
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::spawn(async move {
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
        ctrl_tx.send_replace(true);
    });
    match args[0].as_str() {
        "mcp" if args.len() == 1 || (args.len() == 2 && args[1] == "--allow-window") => {
            mcp::serve(args.len() == 2, ctrl).await
        }
        cmd @ ("sample" | "window") if args.len() <= 2 => {
            let mode = if cmd == "sample" {
                Mode::Synthetic
            } else {
                Mode::Window
            };
            let default = if mode == Mode::Synthetic {
                3
            } else {
                DEFAULT_SECONDS
            };
            let seconds = match args.get(1) {
                Some(s) => recorder::seconds(
                    s.parse::<u64>()
                        .map_err(|_| "Duration must be an integer.")?,
                )?,
                None => default,
            };
            let (tx, mut status) = watch::channel(Phase::Pending);
            let rec = recorder::record(mode, seconds, ctrl.clone(), tx);
            tokio::pin!(rec);
            loop {
                tokio::select! {
                    result = &mut rec => {
                        let clip = result?;
                        report_clip(&clip);
                        return Ok(())
                    }
                    Ok(()) = status.changed() => {
                        match *status.borrow_and_update() {
                            Phase::Pending => {},
                            Phase::Recording(_) => eprintln!("Recording {}. Press Ctrl-C to stop.", mode.label()),
                            Phase::Finalizing => eprintln!("Finalizing locally…"),
                        }
                    }
                    _ = portal::wait_for_stop(&mut ctrl) => {
                        let clip = tokio::time::timeout(Duration::from_secs(12), &mut rec).await??;
                        report_clip(&clip);
                        return Ok(())
                    }
                }
            }
        }
        _ => Err("Unknown command or option. Use frameskald --help.".into()),
    }
}
