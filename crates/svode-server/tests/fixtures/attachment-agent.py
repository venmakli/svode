#!/usr/bin/env python3
"""Synthetic ACP provider that persists only the fixture's user prompts."""
import json
import pathlib
import sys
import time

release = pathlib.Path(sys.argv[1])
journal = release.with_suffix(".prompts.jsonl")
cwd_file = release.with_suffix(".cwd")

def send(value):
    print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)

def user_chunk(session, content):
    send({"method": "session/update", "params": {
        "sessionId": session,
        "update": {"sessionUpdate": "user_message_chunk", "content": content},
    }})

for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    method = msg.get("method")
    params = msg.get("params", {})
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {
            "loadSession": True, "promptCapabilities": {"image": True},
            "sessionCapabilities": {"list": {}, "close": {}},
        }}
    elif method == "session/new":
        cwd_file.write_text(params["cwd"])
        release.with_suffix(".new-entered").touch()
        deadline = time.monotonic() + 20
        while not release.exists() and time.monotonic() < deadline:
            time.sleep(0.02)
        if not release.exists():
            sys.exit("fixture did not release creation")
        result = {"sessionId": "attachment-fixture"}
    elif method == "session/prompt":
        with journal.open("a") as file:
            file.write(json.dumps(params["prompt"]) + "\n")
            file.flush()
        result = {"stopReason": "end_turn"}
    elif method == "session/list":
        result = {"sessions": ([{
            "sessionId": "attachment-fixture", "cwd": cwd_file.read_text(),
            "title": "Attachment fixture", "updatedAt": "2026-12-04T10:00:00Z",
        }] if journal.exists() else [])}
    elif method == "session/load":
        for row in journal.read_text().splitlines():
            for part in json.loads(row):
                user_chunk(params["sessionId"], part)
        result = {}
    elif method == "session/close":
        result = {}
    else:
        send({"id": msg["id"], "error": {"code": -32601, "message": "Unknown method"}})
        continue
    send({"id": msg["id"], "result": result})
