# FrameSkald

- Keep the recorder local-only and Linux-native. Work on a branch; do not publish a release from an unreviewed build.
- Test generated fixtures by default. Do not record a real display, live app, microphone, or notification for tests.
- A real capture needs fresh local consent, a nonpersistent portal session, one proven window source and visible stop controls. Never add a monitor fallback.
- MCP inputs cannot name files, URLs, processes, PipeWire targets or shell commands.
- Run the checks in CONTRIBUTING.md. Keep recording output and private state out of Git.
