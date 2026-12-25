# Security

For a suspected capture, consent, or file-handling issue, use GitHub's private vulnerability reporting if enabled. Do not post actual recordings, D-Bus addresses, session handles, or details about the contents of a private window.

A real capture needs a local confirmation and an XDG Desktop Portal grant for one verified window; the recorder uses the remote descriptor granted for that session. No restore token or previous approval is reused. FrameSkald never falls back to a monitor and does not open an audio source.

The optional MCP server is local stdio only. It does not serve files, execute caller-supplied commands, accept source IDs or paths, or provide a network listener. Running it without the `--allow-window` flag limits it to generated footage. Do not wrap its stdio in an unauthenticated remote service.

Run only from a trusted local environment. Dependencies launched via your process's PATH and the desktop portal belong to the local trust boundary.
