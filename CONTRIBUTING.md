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

The fixture launches its own D-Bus with no activation directories and verifies that it owns the portal name before making requests. It substitutes the consent dialog, Hyprland control socket and portal. Real PipeWire and GStreamer transfer generated frames from one of two sources. It never touches your session's Wayland compositor, portal, or devices. The fixture checks that disappearance, inability to receive input, a workspace switch, and compositor socket loss all stop capture. It also holds the encoder paused to verify grant shutdown before finalization. Hosted CI does not run this Arch-oriented fixture; it runs the unit and generated CLI tests above. This does **not** replace a user-approved test with the real chooser and one non-sensitive test window.

Do not include recordings, portal session handles, workstation details, local paths or unrelated changes in commits.
