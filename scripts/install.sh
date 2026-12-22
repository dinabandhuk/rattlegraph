#!/usr/bin/env bash
# Builds rattlegraph and registers it as a user-scoped Claude Code MCP server,
# so it's available in any project on this machine (not just this repo).
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
ROOT="$(pwd)"

echo "Building //:rattlegraph ..."
bazel build //:rattlegraph

BIN="$ROOT/bazel-bin/rattlegraph"
if [ ! -x "$BIN" ]; then
    echo "error: build succeeded but $BIN is not executable" >&2
    exit 1
fi

echo "Registering MCP server 'rattlegraph' (user scope) -> $BIN mcp"
claude mcp remove -s user rattlegraph >/dev/null 2>&1 || true
# alwaysLoad puts the tools in context at startup; deferred tools tend to go unused.
claude mcp add-json -s user rattlegraph "{\"type\":\"stdio\",\"command\":\"$BIN\",\"args\":[\"mcp\"],\"alwaysLoad\":true}"

echo "Done. 'rattlegraph' is now available as an MCP server in any project."
echo "It indexes whichever directory Claude Code launches it from."
