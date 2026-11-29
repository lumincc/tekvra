#!/usr/bin/env python3
"""Mock MCP stdio server for the 2026-07-28 compatibility tests.

Usage: mock_mcp_stdio_2026.py <mode> <log-path>

Modes:
  modern        answer `server/discover` with the 2026-07-28 era, then a tool catalog; an
                inline `sampling/createMessage` request with id `trap-1` is sent before every
                `tools/call` reply (a modern client must never answer it)
  legacy        reject `server/discover` with -32601, then the 2025-era handshake
  silent-probe  never answer the `server/discover` id, behave like `legacy` afterwards
  exit-on-call  behave like `legacy` and exit without a reply on `tools/call`

Every frame carrying an `id` is appended to <log-path> as one JSON line (method, id, params),
including client responses (method ""), so the test can assert the exact request sequence and
that the inline trap was never answered.
"""

import json
import sys

MODES = {"modern", "legacy", "silent-probe", "exit-on-call"}

TOOLS = [
    {
        "name": "upper",
        "description": "Uppercase text",
        "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
    }
]
MODERN_DISCOVER = {
    "supportedVersions": ["2026-07-28"],
    "capabilities": {"tools": {"listChanged": False}},
    "serverInfo": {"name": "modern-mock", "version": "2"},
}
LEGACY_INITIALIZE = {
    "protocolVersion": "2025-11-25",
    "capabilities": {"tools": {}},
    "serverInfo": {"name": "legacy-mock", "version": "1"},
}


def main() -> int:
    if len(sys.argv) != 3 or sys.argv[1] not in MODES:
        sys.stderr.write(__doc__)
        return 2
    mode = sys.argv[1]
    log_path = sys.argv[2]

    with open(log_path, "a", encoding="utf-8") as log:
        for raw in sys.stdin:
            raw = raw.strip()
            if not raw:
                continue
            try:
                msg = json.loads(raw)
            except json.JSONDecodeError:
                continue
            mid = msg.get("id")
            method = msg.get("method", "")
            if mid is not None:
                entry = {"method": method, "id": mid, "params": msg.get("params", {})}
                if "method" not in msg:
                    entry["response"] = True
                log.write(json.dumps(entry) + "\n")
                log.flush()
            if "method" not in msg:
                # A client reply to one of our server->client requests: never answered.
                continue

            if method == "server/discover":
                if mode == "silent-probe":
                    continue
                if mode == "modern":
                    reply = {"result": MODERN_DISCOVER}
                else:
                    reply = {
                        "error": {
                            "code": -32601,
                            "message": "method `server/discover` is not supported",
                        }
                    }
            elif method == "initialize":
                reply = {"result": LEGACY_INITIALIZE}
            elif method == "notifications/initialized":
                continue
            elif method == "tools/list":
                reply = {"result": {"tools": TOOLS}}
            elif method == "tools/call":
                if mode == "exit-on-call":
                    return 0
                if mode == "modern":
                    # Inline server->client request: a 2026-07-28 client must drop it without
                    # a reply and keep the in-flight call alive.
                    sys.stdout.write(
                        json.dumps(
                            {
                                "jsonrpc": "2.0",
                                "id": "trap-1",
                                "method": "sampling/createMessage",
                                "params": {"messages": []},
                            }
                        )
                        + "\n"
                    )
                    sys.stdout.flush()
                text = (msg.get("params") or {}).get("arguments", {}).get("text", "")
                reply = {
                    "result": {
                        "content": [{"type": "text", "text": text.upper()}],
                        "echo": text.upper(),
                    }
                }
            elif mid is None:
                continue
            else:
                reply = {
                    "error": {
                        "code": -32601,
                        "message": "method `%s` is not supported" % method,
                    }
                }

            if mid is None:
                continue
            out = {"jsonrpc": "2.0", "id": mid}
            out.update(reply)
            sys.stdout.write(json.dumps(out) + "\n")
            sys.stdout.flush()

    return 0


if __name__ == "__main__":
    sys.exit(main())
