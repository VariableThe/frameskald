# FrameSkald

A small Linux screencast recorder for demos. Capture one Wayland window, not your whole desktop. Video stays local, with no audio or cursor.

Inspired by the workflow of Clot on macOS. This is an independent Rust project; it does not reuse Clot's code or assets.

## Try it

Requires Linux, Rust 1.87+, GStreamer with the tools, base and good plugins. Real window mode currently requires a local Hyprland session, `xdg-desktop-portal-hyprland`, PipeWire, the GStreamer PipeWire plugin, and Zenity. FrameSkald checks that its exact Stop window is visible and accepts input before capture and rechecks throughout. The check uses a bounded, read-only Hyprland query. If the window closes, becomes unreachable, or Hyprland loses the recording session, capture stops immediately.

```sh
cargo build --locked
target/debug/frameskald sample 3    # generated pattern; no desktop access
target/debug/frameskald window 90  # local confirmation, then choose one window
```

Window capture shows a timer and **Stop recording**. Closing that dialog also stops the recording. The CLI accepts Ctrl-C; a clip has a five-minute hard limit. Files are silent VP8/WebM in the private `frameskald` subdirectory of `${XDG_STATE_HOME:-$HOME/.local/state}`. Files get fresh names; existing files aren't overwritten. This location and its parent directories must be trusted, real directories, not symlinks. At Stop, FrameSkald immediately stops feeding the local muxer, terminates live capture and requests portal revocation. A separate muxer finalizes only footage already admitted; it never has access to the portal. A short local timeout also disconnects the transport if the backend does not. If the live source ends unexpectedly but already captured video is usable, it is saved and marked partial. If no usable video remains, nothing is published. After an uncatchable shutdown, a hidden `.clip-*.webm.part` may remain in that folder; remove it only after all recording processes finish. Uninstalling a locally built copy means removing the binary; there is no autostart or desktop configuration to revert.

## Control it from a local agent

Launch `target/debug/frameskald mcp` as a local stdio MCP server. It can record **only generated clips** by default. Launch it with `mcp --allow-window` to let this client *request* a real window. Real recording still needs an affirmative local prompt and a fresh portal window choice, every time.

The tools are `discover`, `record_start`, `record_status` and `record_stop`. Start optionally accepts `source` (`synthetic` or, when enabled, `window`) and `max_seconds` (1–300). The other tools take no arguments. One request runs at a time per server process. Status returns only state, mode and basic size/timing; it does not return file paths, frames or window titles. Closing the client stops its recording.

## What's not here

No monitor or region capture, microphone, system audio, remote controls, text overlays or editing. The portal must identify the selected source as exactly one window. A successful but ambiguous or non-window response is rejected, even if the compositor's chooser shows more options. On Hyprland, geometry and workspace capture cannot be distinguished with the common source type used by its backend.

Verification uses the CLI against generated footage and a private integration fixture with a mock portal and real PipeWire/GStreamer. Hosted CI runs the Rust and generated CLI tests; the full private portal fixture is a separate local check. An offline nested Hyprland 0.57.2 test used the real chooser and Stop dialog to record and save a generated red window, then decoded the silent WebM. This did not use the workstation's live desktop or record any real user content. See [CONTRIBUTING.md](CONTRIBUTING.md).

No license has been selected for this repository yet.
