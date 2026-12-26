#!/usr/bin/env python3
"""Synthetic ACP process for prepared local route ownership tests."""
import json
import pathlib
import sys
import time
import uuid

root = pathlib.Path(sys.argv[1])
root.mkdir(exist_ok=True)
release = root / "release"
mode = "normal"
cwd = None
pending = None


def send(value):
    print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)


def update(session, kind, text):
    send({"method": "session/update", "params": {"sessionId": session, "update": {
        "sessionUpdate": kind, "content": {"type": "text", "text": text}}}})


def chunk(session, text):
    update(session, "agent_message_chunk", text)


def config_options():
    return {"configOptions": [{"id": "mode", "name": "Mode", "category": "mode",
        "type": "select", "currentValue": mode, "options": [
            {"value": "normal", "name": "Normal"}, {"value": "review", "name": "Review"}]}]}


def log(name):
    with (root / "events").open("a") as file:
        file.write(name + "\n")


for line in sys.stdin:
    message = json.loads(line)
    method = message.get("method")
    params = message.get("params", {})
    if not method:
        if pending and message.get("id") == 9001:
            assert message["result"]["outcome"]["optionId"] == "allow"
            request, session = pending
            pending = None
            chunk(session, "Permission answered.")
            send({"id": request, "result": {"stopReason": "end_turn"}})
        continue
    if method == "session/cancel":
        if pending:
            request, session = pending
            pending = None
            log("cancel")
            send({"id": request, "result": {"stopReason": "cancelled"}})
        continue
    if "id" not in message:
        continue
    if method == "initialize":
        log("initialize")
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True,
            "sessionCapabilities": {"list": {}}}}
    elif method == "session/new":
        cwd = params["cwd"]
        result = {"sessionId": str(uuid.uuid4()), **config_options()}
    elif method == "session/list":
        rows = [json.loads(record.read_text()) for record in root.glob("*.json")]
        if params.get("cwd"):
            rows = [row for row in rows if row["cwd"] == params["cwd"]]
        result = {"sessions": rows}
    elif method == "session/load":
        session = params["sessionId"]
        row = json.loads((root / (session + ".json")).read_text())
        assert row["cwd"] == params["cwd"]
        cwd = params["cwd"]
        update(session, "user_message_chunk", "First turn")
        chunk(session, "Synthetic saved history.")
        log("load")
        result = config_options()
    elif method == "session/set_config_option":
        mode = params["value"]
        result = config_options()
    elif method == "session/prompt":
        session = params["sessionId"]
        prompt = params["prompt"][0]["text"]
        log("prompt:" + prompt)
        record = root / (session + ".json")
        if not record.exists():
            temporary = record.with_suffix(".tmp")
            temporary.write_text(json.dumps({"sessionId": session, "cwd": cwd,
                "title": "Fixture session", "updatedAt": "2026-12-05T00:00:00Z"}))
            temporary.replace(record)
        if prompt == "Ask for permission":
            pending = message["id"], session
            send({"id": 9001, "method": "session/request_permission", "params": {
                "sessionId": session, "toolCall": {"toolCallId": "fixture-tool", "title": "Fixture permission"},
                "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "reject", "name": "Reject", "kind": "reject_once"}]}})
            continue
        if prompt == "Cancel this turn":
            pending = message["id"], session
            chunk(session, "Waiting for cancellation.")
            continue
        chunk(session, "Before disconnect.")
        send({"method": "session/update", "params": {"sessionId": session, "update": {
            "sessionUpdate": "tool_call", "toolCallId": "fixture-location", "title": "Read fixture",
            "kind": "read", "status": "completed", "locations": [{"path": str(pathlib.Path(cwd) / "AGENTS.md")},
                {"path": str(root.parent / "personal" / "Report.pdf")},
                {"path": str(root.parent / "personal" / "first.png")},
                {"path": str(root.parent / "personal" / "second.png")},
                {"path": str(root.parent / "personal" / "view.html")},
                {"path": str(root.parent / "personal" / "unsupported.dat")},
                {"path": str(root.parent / "personal" / "folder")}],
            "content": [{"type": "content", "content": {"type": "text", "text": "Synthetic detail"}},
                {"type": "content", "content": {"type": "image", "mimeType": "image/png", "data": "eA=="}}]}}})
        deadline = time.monotonic() + 20
        while not release.exists() and time.monotonic() < deadline:
            time.sleep(0.02)
        assert release.exists(), "test did not release turn"
        chunk(session, "After disconnect.")
        result = {"stopReason": "end_turn"}
    else:
        send({"id": message["id"], "error": {"code": -32601, "message": "Unknown method"}})
        continue
    send({"id": message["id"], "result": result})
