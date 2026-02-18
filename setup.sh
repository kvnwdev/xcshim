#!/bin/bash
set -euo pipefail

BINARY_NAME="xcshim"
BUNDLE_ID="com.kvnw.xcshim"
INSTALL_DIR="$HOME/.local/bin"

echo "=== xcshim setup ==="
echo ""

# 1. Build release binary
echo "[1/6] Building release binary..."
cargo build --release
BINARY="target/release/${BINARY_NAME}"

if [ ! -f "$BINARY" ]; then
    echo "ERROR: Build failed — binary not found at $BINARY"
    exit 1
fi

echo "  Built: $BINARY"

# 2. Code sign with your developer identity
echo ""
echo "[2/6] Code signing..."

# Find available signing identities without failing when no match exists.
IDENTITIES_OUTPUT="$(security find-identity -v -p codesigning 2>/dev/null || true)"
IDENTITY="$(printf '%s\n' "$IDENTITIES_OUTPUT" | grep -m1 'Developer ID' | awk -F'"' '{print $2}' || true)"

if [ -z "$IDENTITY" ]; then
    IDENTITY="$(printf '%s\n' "$IDENTITIES_OUTPUT" | grep -m1 'Apple Development' | awk -F'"' '{print $2}' || true)"
fi

if [ -z "$IDENTITY" ]; then
    echo "  WARNING: No Developer ID or Apple Development certificate found."
    echo "  Falling back to ad-hoc signing (TCC may re-prompt on updates)."
    echo "  For persistent TCC grants, install a Developer ID certificate."
    codesign --force --sign - --identifier "$BUNDLE_ID" "$BINARY"
else
    echo "  Using identity: $IDENTITY"
    codesign --force --options runtime --sign "$IDENTITY" --identifier "$BUNDLE_ID" "$BINARY"
fi

echo "  Signed with bundle ID: $BUNDLE_ID"

# Verify
codesign -dvv "$BINARY" 2>&1 | grep -E "(Identifier|TeamIdentifier|Signature)" | sed 's/^/  /'

# 3. Install binary
echo ""
echo "[3/6] Installing binary..."
mkdir -p "$INSTALL_DIR"
cp "$BINARY" "$INSTALL_DIR/$BINARY_NAME"
chmod +x "$INSTALL_DIR/$BINARY_NAME"
echo "  Installed to: $INSTALL_DIR/$BINARY_NAME"

# 4. Create entitlements for Apple Events automation
echo ""
echo "[4/6] Creating entitlements..."

cat > /tmp/xcshim-entitlements.plist << 'ENTITLEMENTS'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.security.automation.apple-events</key>
    <true/>
</dict>
</plist>
ENTITLEMENTS

# Re-sign with entitlements
if [ -n "$IDENTITY" ] && [ "$IDENTITY" != "-" ]; then
    codesign --force --options runtime \
        --sign "$IDENTITY" \
        --identifier "$BUNDLE_ID" \
        --entitlements /tmp/xcshim-entitlements.plist \
        "$INSTALL_DIR/$BINARY_NAME"
    echo "  Signed with Apple Events entitlement"
else
    codesign --force --sign - \
        --identifier "$BUNDLE_ID" \
        --entitlements /tmp/xcshim-entitlements.plist \
        "$INSTALL_DIR/$BINARY_NAME"
    echo "  Ad-hoc signed with Apple Events entitlement"
fi

# 5. Allow untrusted MCP agents in Xcode
echo ""
echo "[5/6] Configuring Xcode to allow untrusted MCP agents..."
defaults write com.apple.dt.Xcode IDEChatInternalAllowUntrustedAgentsWithoutUserInteraction -bool YES
echo "  Set IDEChatInternalAllowUntrustedAgentsWithoutUserInteraction = YES"
echo "  (allows the shim to connect without Xcode prompting each time)"

# 6. Print configuration examples
echo ""
echo "[6/6] Setup complete!"
echo ""
echo "=== Claude Code configuration ==="
echo ""
echo "Add to .claude/settings.local.json:"
echo ""
cat << EOF
{
  "mcpServers": {
    "xcode": {
      "command": "$INSTALL_DIR/$BINARY_NAME"
    }
  }
}
EOF
echo ""
echo "=== Codex configuration ==="
echo ""
echo "Add to ~/.codex/config.toml:"
echo ""
cat << EOF
[mcp_servers.xcode]
command = "$INSTALL_DIR/$BINARY_NAME"
args = []
startup_timeout_sec = 30
EOF
echo ""
echo "=== Environment variables (all optional) ==="
echo ""
echo "  MCP_XCODE_PID         Xcode PID (auto-detected via pgrep if not set)"
echo "  MCP_XCODE_SESSION_ID  Forwarded to mcpbridge unchanged"
echo "  MCP_XCODE_AGENT_NAME  Override client branding (default: xCode Shim)"
echo ""
echo "=== First run ==="
echo "On the first invocation, macOS will prompt you to allow"
echo "'$BINARY_NAME' to control Xcode. Click 'Allow' — this"
echo "should be a ONE-TIME prompt since the binary has a stable"
echo "code signing identity."
echo ""
echo "You can verify the TCC grant in:"
echo "  System Settings > Privacy & Security > Automation"
