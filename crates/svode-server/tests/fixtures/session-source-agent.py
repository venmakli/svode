#!/usr/bin/env python3
"""A synthetic ACP provider showing host-relative and item-owned file references."""
import json
import pathlib
import sys

cwd = None
def send(value):
    print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)

def update(session, value):
    send({"method": "session/update", "params": {"sessionId": session, "update": value}})

for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    method = message.get("method")
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {}}
    elif method == "session/new":
        cwd = pathlib.Path(message["params"]["cwd"])
        result = {"sessionId": "fixture-session"}
    elif method == "session/prompt":
        session = message["params"]["sessionId"]
        outside = cwd.parent / "outside"
        text = "[Document](../outside/Report.pdf%23final.pdf) [Media](../outside/track.wav) [HTML](../outside/ready.html) [Broad](index.html) [Child](child/index.html) [Hidden](../outside/.hidden/hidden.html) [App](app/public/index.html) [Link](../outside/alias.html) [TooLarge](../outside/large.html) [ConfigBoundary](" + (cwd.parent / "config-boundary-path.txt").read_text().strip() + ") [Missing](../outside/missing.pdf) [LFS](../outside/lfs.pdf)"
        update(session, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
        update(session, {"sessionUpdate": "tool_call", "toolCallId": "source-location", "title": "Output", "kind": "edit", "status": "completed", "locations": [{"path": str(outside / "Report.pdf")}]})
        result = {"stopReason": "end_turn"}
    else:
        send({"id": message["id"], "error": {"code": -32601, "message": "Unknown method"}})
        continue
    send({"id": message["id"], "result": result})
