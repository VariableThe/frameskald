# Contributing

Run on Linux with Rust 1.87 or newer, GStreamer and ffprobe:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The default tests only use generated footage and temporary directories. Do not replace those fixtures with an actual desktop, app, microphone, or notification. Include the entrypoint tested and any remaining verification limits in the PR.

The optional portal fixture uses a private D-Bus, GStreamer with the PipeWire plugin, PipeWire, WirePlumber 0.5+ (policy profile only), Python with PyGObject, and ffmpeg. Run it from this checkout:

```sh
cargo build --locked
/usr/bin/python3 tests/portal_fixture.py target/debug/frameskald
```

The fixture launches its own D-Bus with no activation directories and verifies that it owns the portal name before making requests. It substitutes the consent dialog, Hyprland control socket and portal. Real PipeWire and GStreamer transfer generated frames from one of two sources. It never touches your session's Wayland compositor, portal, or devices. The fixture checks that disappearance, inability to receive input, a workspace switch, and compositor socket loss all stop capture. It also holds the local muxer paused to verify source and grant shutdown before finalization, then checks the clip is valid when the muxer resumes. Unexpected source loss is tested separately: the readable clip must be labeled partial. Hosted CI does not run this Arch-oriented fixture; it runs the unit and generated CLI tests above. Separately, the real chooser and Stop dialog were tested on an offline nested Hyprland 0.57.2 session with one generated window. That does not authorize testing on a live user session.

Do not include recordings, portal session handles, workstation details, local paths or unrelated changes in commits.
