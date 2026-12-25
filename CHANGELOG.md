# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this project adheres
to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- ACP agent over stdio that spawns and drives `pi --mode rpc`.
- `initialize` (advertises `load_session`), `session/new`, `session/prompt`,
  `session/cancel` (`StopReason::Cancelled`).
- Streaming of assistant text and reasoning as `agent_message_chunk` /
  `agent_thought_chunk`, with delta-burst coalescing.
- Tool calls mapped to `tool_call` / `tool_call_update`; `write`/`edit` surface
  as structured diffs; image content blocks are forwarded to pi.
- `session/request_permission` via a bundled pi permission-gate extension
  (`PI_ACPINATOR_APPROVAL` = `off` | `mutating` | `all`).
- `session/set_mode` (thinking level) and `session/set_config_option` (model,
  validated).
- `session/load` — resume a persisted session and replay its history; reuses a
  live session instead of spawning a second pi.
- ACP `mcpServers` passthrough to pi's MCP adapter via a per-session temp
  `--mcp-config` file, behind the default `mcp-passthrough` Cargo feature.
- Bounded pi stdin/event channels for backpressure; fails a turn if pi exits early.

### Changed

- Upgraded to `agent-client-protocol` 2.0 (ACP wire v1 unchanged); the catch-all dispatch
  handler is gone in favour of the SDK's built-in fallback. MSRV is now 1.88.
- Session modes advertise only the thinking levels the session's model supports
  (via pi's `get_available_thinking_levels`), including the new `max` level.
- `initialize` advertises image prompt support, so clients actually send the image blocks the
  adapter already forwarded to pi.
- Permission requests carry the command/path the tool is about to run, not just the tool name.
- Raised the pi event line cap to 32 MiB: `agent_end` carries every message of a run.

### Fixed

- Replay user history whose `content` is a plain string (pi's `UserMessage` allows both).

### Security

- The bundled permission-gate extension is written as a `0600` create-new temp file, like the
  MCP config; both share one self-cleaning temp-file type.
- Trimmed the gate's read-only allowlist to pi's actual read-only tools, so anything else
  prompts in `mutating` mode.
- CI runs `cargo audit --deny warnings` on every push and weekly; Dependabot tracks cargo and
  action updates; release publishes with npm provenance, least-privilege job permissions, and
  the crates.io token in the environment instead of the command line.

[Unreleased]: https://github.com/ahmadaccino/pi-acpinator
