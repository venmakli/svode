#!/usr/bin/env python3
"""A local ACP provider with a turn controlled by the process test."""

import json
import pathlib
import sys
import time


def send(value):
    print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)


def chunk(session, text):
    send(
        {
            "method": "session/update",
            "params": {
                "sessionId": session,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": text},
                },
            },
        }
    )


release = pathlib.Path(sys.argv[1])
turn_budget = int(sys.argv[2]) if len(sys.argv) > 2 else 20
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
        session = message["params"]["sessionId"]
        if message["params"]["prompt"][0]["text"] == "Ask for permission":
            send({
                "id": 9001,
                "method": "session/request_permission",
                "params": {
                    "sessionId": session,
                    "toolCall": {"toolCallId": "fixture-tool", "title": "Fixture permission"},
                    "options": [
                        {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
                    ],
                },
            })
            reply = json.loads(sys.stdin.readline())
            if reply.get("id") != 9001 or reply["result"]["outcome"]["optionId"] != "allow":
                sys.exit("unexpected permission reply")
            chunk(session, "Permission answered.")
            send({"id": message["id"], "result": {"stopReason": "end_turn"}})
            continue
        chunk(session, "Before disconnect. ")
        entered = release.with_suffix(".entered")
        writing = release.with_suffix(".writing")
        writing.write_text(message["params"]["prompt"][0]["text"])
        writing.replace(entered)
        deadline = time.monotonic() + turn_budget
        while not release.exists() and time.monotonic() < deadline:
            time.sleep(0.02)
        if not release.exists():
            sys.exit("test did not release the turn")
        chunk(session, "After disconnect.")
        result = {"stopReason": "end_turn"}
    else:
        send({"id": message["id"], "error": {"code": -32601, "message": "Unknown method"}})
        continue
    send({"id": message["id"], "result": result})
