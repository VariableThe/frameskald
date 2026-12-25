# Security

For a suspected capture, consent, or file-handling issue, use GitHub's private vulnerability reporting if enabled. Do not post actual recordings, D-Bus addresses, session handles, or details about the contents of a private window.

A real capture needs a local confirmation and an XDG Desktop Portal grant for one verified window; the recorder uses the remote descriptor granted for that session. No restore token or previous approval is reused. FrameSkald never falls back to a monitor and does not open an audio source.

The Stop window must be visible and input-capable in Hyprland before capture begins. A bounded read-only IPC check binds its exact process and window to the current compositor socket and revokes capture if it becomes unreachable. FrameSkald does not log unrelated window metadata or change any compositor settings. On stop, FrameSkald drops its local packet gate, terminates live ingress, asks the portal to close immediately, and disconnects its transport after a short deadline. Only admitted complete packets reach a separate local muxer with no access to PipeWire. Packet framing uses process pipes, not network sockets. Publication happens after shutdown. Output uses an open, validated private directory, without following symlinks or overwriting another recording.

The optional MCP server is local stdio only. It does not serve files, execute caller-supplied commands, accept source IDs or paths, or provide a network listener. Running it without the `--allow-window` flag limits it to generated footage. Do not wrap its stdio in an unauthenticated remote service.

Run only from a trusted local environment. Dependencies launched via your process's PATH and the desktop portal belong to the local trust boundary.
