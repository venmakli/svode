#!/usr/bin/env python3
"""A gated ACP turn logs its exact input before accepting a test outcome."""
import json
import pathlib
import sys
import time

root = pathlib.Path(sys.argv[1])
turn = 0
for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    method = message.get("method")
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {}}
    elif method == "session/new":
        result = {"sessionId": "fixture-session"}
    elif method == "session/prompt":
        turn += 1
        temporary = root / "writing"
        temporary.write_text(message["params"]["prompt"][0]["text"])
        temporary.replace(root / f"turn-{turn}")
        release = root / f"release-{turn}"
        deadline = time.monotonic() + 30
        while not release.exists() and time.monotonic() < deadline:
            time.sleep(0.01)
        outcome = release.read_text()
        if outcome == "permission":
            print(json.dumps({
                "jsonrpc": "2.0", "id": 9001, "method": "session/request_permission",
                "params": {
                    "sessionId": message["params"]["sessionId"],
                    "toolCall": {"toolCallId": "ask", "title": "Fixture permission"},
                    "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
                },
            }), flush=True)
            answer = json.loads(sys.stdin.readline())
            assert answer["result"]["outcome"]["optionId"] == "allow"
            outcome = "end_turn"
        result = {"stopReason": outcome}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32601, "message": "Unknown method"}}), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
