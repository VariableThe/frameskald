//! Local recorder: explicit consent, visible stop, and atomic no-clobber output.
use std::env;
use std::fs::{self, DirBuilder, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, getuid, kill_process};
use tempfile::{Builder, NamedTempFile};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::watch;

use crate::AppResult;
use crate::portal::{Target, WindowGrant, wait_for_stop};

pub const DEFAULT_SECONDS: u32 = 120;
pub const MAX_SECONDS: u32 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Synthetic,
    Window,
}

impl Mode {
    pub fn parse(value: &str) -> AppResult<Self> {
        match value {
            "synthetic" => Ok(Self::Synthetic),
            "window" => Ok(Self::Window),
            _ => Err("Source must be synthetic or window.".into()),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Synthetic => "synthetic",
            Self::Window => "window",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub enum Phase {
    #[default]
    Pending,
    Recording(Instant),
    Finalizing,
}

#[derive(Clone, Debug)]
pub struct Clip {
    pub path: PathBuf,
    pub bytes: u64,
    pub elapsed: Duration,
}

pub fn seconds(raw: u64) -> AppResult<u32> {
    if (1..=u64::from(MAX_SECONDS)).contains(&raw) {
        Ok(raw as u32)
    } else {
        Err("Duration must be between 1 and 300 seconds.".into())
    }
}

fn state_base() -> AppResult<PathBuf> {
    if let Some(path) = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(path);
    }
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|v| v.is_absolute())
        .ok_or("No usable home directory.")?;
    Ok(home.join(".local/state"))
}

fn clip_dir(base: &Path) -> AppResult<PathBuf> {
    fs::create_dir_all(base)?;
    let dir = base.join("frameskald");
    match DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != getuid().as_raw() || meta.permissions().mode() & 0o077 != 0 {
        return Err(
            "FrameSkald's recording folder is not a private directory owned by this user.".into(),
        );
    }
    Ok(dir)
}

fn new_output(dir: &Path) -> AppResult<NamedTempFile> {
    Ok(Builder::new()
        .prefix(".clip-")
        .suffix(".webm.part")
        .tempfile_in(dir)?)
}

fn publish_clip(mut file: NamedTempFile, mode: Mode, elapsed: Duration) -> AppResult<Clip> {
    let bytes = file.as_file().metadata()?.len();
    let mut header = [0; 4];
    file.as_file_mut().seek(SeekFrom::Start(0))?;
    file.as_file_mut().read_exact(&mut header)?;
    if bytes < 1024 || header != [0x1a, 0x45, 0xdf, 0xa3] {
        return Err("Capture produced no usable video; nothing was saved.".into());
    }
    file.as_file().sync_all()?;
    let name = file
        .path()
        .file_name()
        .and_then(|f| f.to_str())
        .and_then(|f| f.strip_prefix(".clip-"))
        .and_then(|f| f.strip_suffix(".webm.part"))
        .ok_or("Unexpected scratch filename.")?;
    let final_path = file
        .path()
        .with_file_name(format!("{}-{name}.webm", mode.label()));
    file.persist_noclobber(&final_path)?;
    Ok(Clip {
        path: final_path,
        bytes,
        elapsed,
    })
}

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command.kill_on_drop(true).process_group(0);
    command
}

async fn check_gstreamer(mode: Mode) -> AppResult<()> {
    let mut elements = vec!["videoconvert", "vp8enc", "webmmux", "filesink"];
    if mode == Mode::Window {
        elements.extend(["pipewiresrc", "videorate"]);
    } else {
        elements.push("videotestsrc");
    }
    for element in elements {
        let status = tokio::time::timeout(
            Duration::from_secs(3),
            command("gst-inspect-1.0")
                .arg(element)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await?
        .map_err(|_| "GStreamer tools are not installed.")?;
        if !status.success() {
            return Err(format!("Missing GStreamer element: {element}").into());
        }
    }
    Ok(())
}

fn encoder(mode: Mode, outfile: File, limit: u32, grant: Option<&WindowGrant>) -> AppResult<Child> {
    let mut pipe = command("gst-launch-1.0");
    pipe.args(["-q", "-e"])
        .stdout(Stdio::from(outfile))
        .stderr(Stdio::null());
    match (mode, grant) {
        (Mode::Window, Some(grant)) => {
            // Hold the portal-granted remote as the child's FD 0; never open the default remote.
            pipe.stdin(Stdio::from(grant.fd.try_clone()?))
                .args(["pipewiresrc", "fd=0"]);
            let target = match grant.target {
                Target::Serial(serial) => format!("target-object={serial}"),
                Target::Node(node) => format!("path={node}"),
            };
            pipe.arg(target)
                .args(["!", "videorate", "max-rate=30", "!"]);
        }
        (Mode::Synthetic, None) => {
            pipe.stdin(Stdio::null())
                .args(["videotestsrc", "is-live=true", "pattern=ball"])
                .arg(format!("num-buffers={}", limit * 30))
                .args(["!", "video/x-raw,width=640,height=360,framerate=30/1", "!"]);
        }
        _ => return Err("No approved window stream.".into()),
    }
    // stdout references an already-open private file, not a path from the portal or client.
    pipe.args([
        "videoconvert",
        "!",
        "video/x-raw,format=I420",
        "!",
        "vp8enc",
        "deadline=1",
        "target-bitrate=4000000",
        "threads=4",
        "!",
        "webmmux",
        "!",
        "filesink",
        "location=/proc/self/fd/1",
    ]);
    Ok(pipe.spawn().map_err(|_| "Could not run gst-launch-1.0.")?)
}

async fn stop_encoder(child: &mut Child) -> AppResult<ExitStatus> {
    if let Some(status) = child.try_wait()? {
        return Ok(status);
    }
    if let Some(pid) = child.id().and_then(|id| Pid::from_raw(id as i32)) {
        // SIGINT makes gst-launch -e send EOS and finish the WebM container.
        let _ = kill_process(pid, Signal::INT);
    }
    match tokio::time::timeout(Duration::from_secs(7), child.wait()).await {
        Ok(result) => Ok(result?),
        Err(_) => {
            child.kill().await?;
            Err("The encoder did not finalize. Nothing was saved.".into())
        }
    }
}

async fn confirm_window(limit: u32, stop: &mut watch::Receiver<bool>) -> AppResult<()> {
    let mut confirmation = command("zenity").args([
        "--question", "--title=FrameSkald", "--width=360", "--no-markup",
        "--default-cancel", "--ok-label=Choose window", "--cancel-label=Decline",
    ]).arg(format!("Allow FrameSkald to ask you to choose one window?\n\nNo audio or cursor will be captured. The recording stays here and automatically stops after {limit} seconds. A visible Stop button is shown while recording."))
        .env("GDK_BACKEND", "wayland")
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn().map_err(|_| "Zenity is required for local recording consent.")?;
    let answer = tokio::select! {
        biased;
        _ = wait_for_stop(stop) => return Err("Stopped before consent.".into()),
        result = tokio::time::timeout(Duration::from_secs(75), confirmation.wait()) => result??,
    };
    if answer.success() {
        Ok(())
    } else {
        Err("Window capture was not approved.".into())
    }
}

struct Indicator {
    process: Child,
    input: ChildStdin,
}

impl Indicator {
    async fn show(stop: &mut watch::Receiver<bool>) -> AppResult<Self> {
        if env::var_os("WAYLAND_DISPLAY").is_none() {
            return Err("Window mode requires a local Wayland session.".into());
        }
        let mut process = command("zenity")
            .args([
                "--progress",
                "--title=FrameSkald",
                "--width=360",
                "--no-markup",
                "--text=Starting window recording…",
                "--cancel-label=Stop recording",
                "--pulsate",
            ])
            .env("GDK_BACKEND", "wayland")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "Zenity is required for visible recording controls.")?;
        let input = process
            .stdin
            .take()
            .ok_or("Recording control could not start.")?;
        let mut indicator = Self { process, input };
        tokio::select! {
            _ = wait_for_stop(stop) => return Err("Stopped before recording.".into()),
            _ = indicator.process.wait() => return Err("Recording control closed. No recording started.".into()),
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
        indicator
            .input
            .write_all(b"# Recording selected window | 00:00\n")
            .await?;
        Ok(indicator)
    }

    async fn update(&mut self, elapsed: u64) -> AppResult<()> {
        let text = format!(
            "# Recording selected window | {:02}:{:02}\n",
            elapsed / 60,
            elapsed % 60
        );
        tokio::time::timeout(
            Duration::from_millis(500),
            self.input.write_all(text.as_bytes()),
        )
        .await??;
        Ok(())
    }
}

pub async fn record(
    mode: Mode,
    limit: u32,
    mut stop: watch::Receiver<bool>,
    phase: watch::Sender<Phase>,
) -> AppResult<Clip> {
    let limit = seconds(u64::from(limit))?;
    tokio::select! {
        biased;
        _ = wait_for_stop(&mut stop) => return Err("Stopped before recording.".into()),
        result = check_gstreamer(mode) => result?,
    }
    if mode == Mode::Window && env::var_os("WAYLAND_DISPLAY").is_none() {
        return Err("Window mode requires a local Wayland session.".into());
    }

    let dir = clip_dir(&state_base()?)?;
    let mut grant = if mode == Mode::Window {
        {
            confirm_window(limit, &mut stop).await?;
            Some(WindowGrant::acquire(&mut stop).await?)
        }
    } else {
        None
    };
    let result = run_capture(mode, limit, &dir, grant.as_mut(), &mut stop, phase).await;
    if let Some(grant) = grant {
        grant.release().await;
    }
    result
}

async fn run_capture(
    mode: Mode,
    limit: u32,
    dir: &Path,
    grant: Option<&mut WindowGrant>,
    stop: &mut watch::Receiver<bool>,
    phase: watch::Sender<Phase>,
) -> AppResult<Clip> {
    let mut indicator = if mode == Mode::Window {
        Some(Indicator::show(stop).await?)
    } else {
        None
    };
    if *stop.borrow() {
        return Err("Stopped before recording.".into());
    }
    let output = new_output(dir)?;
    let mut child = encoder(mode, output.reopen()?, limit, grant.as_deref())?;
    let started = Instant::now();
    phase.send_replace(Phase::Recording(started));
    let hard_limit = Duration::from_secs(u64::from(limit) + u64::from(mode == Mode::Synthetic));
    let deadline = tokio::time::sleep(hard_limit);
    tokio::pin!(deadline);
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let completed = if let (Some(indicator), Some(grant)) = (indicator.as_mut(), grant) {
        loop {
            tokio::select! {
                biased;
                _ = wait_for_stop(stop) => break None,
                _ = &mut deadline => break None,
                result = child.wait() => break Some(result?),
                _ = indicator.process.wait() => break None,
                _ = grant.closed() => break None,
                _ = timer.tick() => {
                    if indicator.update(started.elapsed().as_secs()).await.is_err() { break None; }
                }
            }
        }
    } else {
        tokio::select! {
            biased;
            _ = wait_for_stop(stop) => None,
            _ = &mut deadline => None,
            result = child.wait() => Some(result?),
        }
    };
    let elapsed = started.elapsed();
    phase.send_replace(Phase::Finalizing);
    let status = match completed {
        Some(status) => status,
        None => stop_encoder(&mut child).await?,
    };
    if !status.success() {
        return Err("GStreamer could not finish this recording. Nothing was saved.".into());
    }
    publish_clip(output, mode, elapsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::symlink;

    #[test]
    fn duration_limits() {
        for bad in [0, 301, u64::MAX] {
            assert!(seconds(bad).is_err());
        }
        assert_eq!(seconds(1).unwrap(), 1);
        assert_eq!(seconds(300).unwrap(), 300);
    }

    #[test]
    fn private_dir_rejects_symlink_and_open_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let good = clip_dir(tmp.path()).unwrap();
        assert_eq!(
            fs::metadata(&good).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::set_permissions(&good, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(clip_dir(tmp.path()).is_err());
        fs::remove_dir(&good).unwrap();
        symlink(tmp.path(), &good).unwrap();
        assert!(clip_dir(tmp.path()).is_err());
    }

    #[test]
    fn failed_publish_cannot_overwrite_an_existing_clip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut file = new_output(tmp.path()).unwrap();
        let name = file
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix(".clip-")
            .unwrap()
            .strip_suffix(".webm.part")
            .unwrap();
        let final_path = tmp.path().join(format!("window-{name}.webm"));
        fs::write(&final_path, b"other recording").unwrap();
        file.write_all(&[0x1a, 0x45, 0xdf, 0xa3]).unwrap();
        file.write_all(&[0; 2000]).unwrap();
        assert!(publish_clip(file, Mode::Window, Duration::ZERO).is_err());
        assert_eq!(fs::read(&final_path).unwrap(), b"other recording");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }
}
