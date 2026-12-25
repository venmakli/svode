#!/usr/bin/env python3
"""A gated ACP turn logs its exact input before accepting a test outcome."""
import json
import pathlib
import sys
import select
import time

root = pathlib.Path(sys.argv[1])
turn = 0
for line in sys.stdin:
    message = json.loads(line)
    if message.get("method") == "session/cancel":
        with (root / "cancels").open("a") as log:
            log.write(f"{turn}\n")
    if "id" not in message:
        continue
    method = message.get("method")
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {}}
        if len(sys.argv) > 2:
            result["agentInfo"] = {"name":sys.argv[2], "version":sys.argv[3]}
            result["_meta"] = {"steering":{"supported":True}}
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
            if not select.select([sys.stdin], [], [], 0.01)[0]:
                continue
            extra = json.loads(sys.stdin.readline())
            if extra.get("method") == "session/cancel":
                with (root / "cancels").open("a") as log:
                    log.write(f"{turn}\n")
                (root / f"cancel-{turn}").touch()
                continue
            assert extra["method"] == "_session/steering"
            assert extra["params"]["_meta"]["steering"]["idleBehavior"] == "promptRequired"
            text = extra["params"]["prompt"][0]["text"]
            with (root / "injections").open("a") as log:
                log.write(text + "\n")
            outcome = "unknown" if text == "ambiguous" else "injected"
            print(json.dumps({"jsonrpc":"2.0", "id":extra["id"], "result":{"outcome":outcome}}), flush=True)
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
