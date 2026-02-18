# xcshim

Use Xcode with coding agents that aren't Xcode.

```
MCP Client <-stdio-> xcshim <-stdio-> xcrun mcpbridge <-XPC-> Xcode
```

## The problem

Xcode 26 added MCP support, which means tools like Claude Code and Codex can talk to it. But every single tool call triggers an "Allow" prompt in Xcode. Build? Allow. Read a file? Allow. Run tests? Allow. You get the idea.

This completely breaks agentic workflows. You can't walk away and let an agent work if Xcode is going to block on a dialog every few seconds.

## The fix

There are two pieces:

1. **The Xcode defaults command** flips a setting that tells Xcode to stop asking for approval on every call. Some tools work with just this change and the right config. `setup.sh` runs this for you.

2. **The shim itself** is a signed proxy that sits between your MCP client and `xcrun mcpbridge`. It exists because macOS grants Automation/TCC permissions per code-signing identity. Without a stable identity, every rebuild re-triggers "allow this app to control Xcode." The shim has a fixed bundle ID so that approval sticks. It also handles protocol translation between Content-Length framing (Claude Code) and NDJSON (Codex).

macOS only, obviously, because Xcode.

## Requirements

- macOS with Xcode 26+ (needs `xcrun mcpbridge`)
- Rust 1.70+
- A running Xcode instance

## Quick start

```bash
git clone https://github.com/kvnwdev/xcshim.git
cd xcode-mcp-shim
chmod +x setup.sh
./setup.sh
```

This builds the binary, code-signs it, installs it to `~/.local/bin/`, sets the Xcode defaults, and prints the config snippets below.

## Configuration

### Claude Code

Add to `.claude/settings.local.json`:

```json
{
  "mcpServers": {
    "xcode": {
      "command": "~/.local/bin/xcshim"
    }
  }
}
```

### Codex

Add to `~/.codex/config.toml`:

```toml
[mcp_servers.xcode]
command = "~/.local/bin/xcshim"
args = []
startup_timeout_sec = 30
```

The timeout gives `mcpbridge` time to spin up on first launch.

## Xcode defaults

`setup.sh` handles this, but if you need to set it manually:

```bash
defaults write com.apple.dt.Xcode IDEChatInternalAllowUntrustedAgentsWithoutUserInteraction -bool YES
```

To undo it:

```bash
defaults delete com.apple.dt.Xcode IDEChatInternalAllowUntrustedAgentsWithoutUserInteraction
```

## Environment variables

All optional. The shim auto-detects your running Xcode process.

| Variable | Default | What it does |
|---|---|---|
| `MCP_XCODE_PID` | Auto-detected via `pgrep` | Xcode PID. Only needed if you run multiple Xcode instances. |
| `MCP_XCODE_SESSION_ID` | *(none)* | Passed through to `mcpbridge` as-is. |
| `MCP_XCODE_AGENT_NAME` | `xCode Shim` | Name that shows up in Xcode's permission prompt. |

## How it works

The shim looks at the first bytes from stdin to figure out whether the client speaks Content-Length framing or NDJSON, then translates accordingly. It rewrites the `clientInfo` in the first `initialize` message so Xcode's prompt shows the shim name. If `mcpbridge` crashes mid-session, the shim restarts it once. A second crash exits immediately.

If `MCP_XCODE_PID` isn't set, it finds Xcode with `pgrep` and uses that. If Xcode isn't running, it tells you.

## Disclaimer

Not affiliated with Apple. Xcode is a trademark of Apple Inc.

## License

[MIT](LICENSE)
