#!/usr/bin/env python3
"""Probe ACP process survival and pending cancellation with the live_turn example."""

import argparse
import contextlib
import ctypes
import http.server
import json
import os
import pathlib
import queue
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

AGENTS = ("claude", "codex", "pi", "opencode")
TEST_PROMPT = "Run the harmless Svode lifecycle probe."


def write_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value), encoding="utf-8")


def select_tool(agent, request, scenario):
    tools = {tool.get("name", tool.get("function", {}).get("name"))
             for tool in request.get("tools", [])}
    if scenario == "tool-crash":
        if agent == "claude" and "Bash" in tools:
            return "Bash", {"command": "sleep 30", "description": "Temporary probe process"}
        if agent == "codex" and "exec_command" in tools:
            return "exec_command", {"cmd": "sleep 30"}
        if agent == "codex" and "shell_command" in tools:
            return "shell_command", {"command": "sleep 30"}
        if agent in ("pi", "opencode") and (name := next((name for name in ("bash", "shell") if name in tools), None)):
            payload = {"command": "sleep 30"}
            if agent == "opencode":
                payload["description"] = "Temporary probe process"
            return name, payload
        raise ValueError(f"probe shell tool unavailable: {sorted(name for name in tools if name)}")
    if agent == "claude" and "AskUserQuestion" in tools:
        return "AskUserQuestion", {"questions": [{
            "question": "Which option should the probe use?", "header": "Probe", "multiSelect": False,
            "options": [{"label": "One", "description": "First option"},
                        {"label": "Two", "description": "Second option"}],
        }]}
    if agent == "codex" and "request_user_input" in tools:
        return "request_user_input", {"questions": [{
            "id": "probe", "header": "Probe", "question": "Which option should the probe use?",
            "options": [{"label": "One", "description": "First option"},
                        {"label": "Two", "description": "Second option"}],
        }]}
    if agent == "codex" and "exec_command" in tools:
        return "exec_command", {"cmd": "echo svode-probe"}
    if agent == "opencode" and "question" in tools:
        return "question", {"questions": [{
            "header": "Probe", "question": "Which option should the probe use?",
            "options": [{"label": "One", "description": "First option"},
                        {"label": "Two", "description": "Second option"}],
        }]}
    if agent == "opencode" and "bash" in tools:
        return "bash", {"command": "echo svode-probe", "description": "Print a probe marker"}
    if agent == "opencode" and "shell" in tools:
        return "shell", {"command": "echo svode-probe", "description": "Print a probe marker"}
    if agent == "pi" and "read" in tools:
        return "read", {"path": "probe.txt"}
    raise ValueError(f"probe tool unavailable: {sorted(name for name in tools if name)}")


class Provider(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, body, status=200):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.reply({"object": "list", "data": []})

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        route = self.path.split("?")[0]
        if route.endswith("count_tokens"):
            self.reply({"input_tokens": 30})
            return
        if not route.endswith(("/messages", "/responses", "/chat/completions")):
            self.reply({"ok": True})
            return
        state = self.server
        has_tools = bool(request.get("tools"))
        if state.scenario == "crash" and has_tools:
            state.requests.put(route)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(b": pending mock inference\n\n")
            self.wfile.flush()
            self.server.wait.wait(30)
            return
        state.requests_seen.append((route, has_tools))
        try:
            tool = None
            if state.scenario in ("cancel", "tool-crash") and not state.tool_sent and has_tools:
                tool = select_tool(state.agent, request, state.scenario)
                state.tool_sent = True
        except ValueError as error:
            state.errors.put(str(error))
            self.reply({"error": {"message": str(error)}}, 400)
            return
        model = request.get("model", "probe")
        if route.endswith("/messages"):
            events = anthropic_events(model, tool)
        elif route.endswith("/responses"):
            events = responses_events(model, tool)
        else:
            events = completions_events(model, tool)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for name, event in events:
            if name:
                self.wfile.write(f"event: {name}\n".encode())
            data = event if isinstance(event, str) else json.dumps(event)
            self.wfile.write(f"data: {data}\n\n".encode())
        self.wfile.flush()


def anthropic_events(model, tool):
    message = {"id": "msg_probe", "type": "message", "role": "assistant", "model": model,
               "content": [], "stop_reason": None, "stop_sequence": None,
               "usage": {"input_tokens": 30, "output_tokens": 1}}
    block = {"type": "tool_use", "id": "toolu_probe", "name": tool[0], "input": {}} if tool else {"type": "text", "text": ""}
    delta = {"type": "input_json_delta", "partial_json": json.dumps(tool[1])} if tool else {"type": "text_delta", "text": "After cancellation."}
    events = [
        ("message_start", {"message": message}),
        ("content_block_start", {"index": 0, "content_block": block}),
        ("content_block_delta", {"index": 0, "delta": delta}),
        ("content_block_stop", {"index": 0}),
        ("message_delta", {"delta": {"stop_reason": "tool_use" if tool else "end_turn", "stop_sequence": None}, "usage": {"output_tokens": 15}}),
        ("message_stop", {}),
    ]
    return [(name, {"type": name, **event}) for name, event in events]


def responses_events(model, tool):
    if tool:
        item = {"type": "function_call", "id": "fc_probe", "call_id": "call_probe",
                "name": tool[0], "arguments": json.dumps(tool[1]), "status": "completed"}
    else:
        item = {"type": "message", "id": "msg_probe", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": "After cancellation.", "annotations": []}]}
    response = {"id": "resp_probe", "object": "response", "created_at": 0, "status": "in_progress",
                "model": model, "output": [], "error": None, "incomplete_details": None}
    events = [
        ("response.created", {"response": response}),
        ("response.output_item.added", {"output_index": 0, "item": {**item, "status": "in_progress"}}),
        ("response.output_item.done", {"output_index": 0, "item": item}),
        ("response.completed", {"response": {**response, "status": "completed", "output": [item],
          "usage": {"input_tokens": 30, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 15,
                    "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 45}}}),
    ]
    return [(name, {"type": name, "sequence_number": index, **event})
            for index, (name, event) in enumerate(events)]


def completions_events(model, tool):
    base = {"id": "chatcmpl-probe", "object": "chat.completion.chunk", "created": 0, "model": model}
    delta = {"role": "assistant"}
    if tool:
        delta["tool_calls"] = [{"index": 0, "id": "call_probe", "type": "function",
                                 "function": {"name": tool[0], "arguments": json.dumps(tool[1])}}]
    else:
        delta["content"] = "After cancellation."
    return [
        (None, {**base, "choices": [{"index": 0, "delta": delta, "finish_reason": None}]}),
        (None, {**base, "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls" if tool else "stop"}]}),
        (None, "[DONE]"),
    ]


def agent_configuration(args, agent, root, endpoint, scenario):
    home = root / "home"
    home.mkdir()
    work = root / "project"
    work.mkdir()
    (work / "probe.txt").write_text("lifecycle probe\n", encoding="utf-8")
    git = shutil.which("git")
    if not git:
        raise RuntimeError("git is required to initialize the temporary project")
    paths = [str(pathlib.Path(args.node).parent), str(pathlib.Path(git).parent), os.defpath]
    if os.name == "posix":
        paths.append("/opt/homebrew/bin")
    env = {"HOME": str(home), "USERPROFILE": str(home), "PATH": os.pathsep.join(paths), "LANG": "C.UTF-8",
           "XDG_CONFIG_HOME": str(home / "config"), "XDG_DATA_HOME": str(home / "data"),
           "XDG_CACHE_HOME": str(home / "cache"), "XDG_STATE_HOME": str(home / "state"),
           "TMPDIR": str(root), "SHELL": "/bin/bash", "NO_PROXY": "127.0.0.1,localhost",
           "DISABLE_TELEMETRY": "1", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
           "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS": "1", "DISABLE_AUTOUPDATER": "1"}
    if os.name == "nt":
        env.pop("SHELL")
        for key in ("SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "SYSTEMDRIVE"):
            if key in os.environ:
                env[key] = os.environ[key]
        env.update(APPDATA=str(home / "AppData/Roaming"), LOCALAPPDATA=str(home / "AppData/Local"),
                   TEMP=str(root), TMP=str(root))
        git_bash = pathlib.Path(git).parent.parent / "bin/bash.exe"
        if git_bash.is_file():
            env["CLAUDE_CODE_GIT_BASH_PATH"] = str(git_bash)
    subprocess.run([git, "init", "-q", work], check=True, env=env)
    settings = []
    if agent == "claude":
        env.update(CLAUDE_CODE_EXECUTABLE=args.claude, ANTHROPIC_BASE_URL=endpoint,
                   ANTHROPIC_API_KEY="local-probe", CLAUDE_CONFIG_DIR=str(home / ".claude"))
        write_json(home / ".claude/settings.json", {"permissions": {"ask": ["Bash"]}})
        launch = [args.node, args.claude_acp]
    elif agent == "codex":
        env.update(CODEX_PATH=args.codex, CODEX_HOME=str(home / ".codex"), OPENAI_API_KEY="local-probe")
        config = home / ".codex/config.toml"
        config.parent.mkdir()
        config.write_text(f'''model = "gpt-5.4"
model_provider = "probe"
approval_policy = "on-request"
sandbox_mode = "read-only"
[model_providers.probe]
name = "Lifecycle probe"
base_url = "{endpoint}/v1"
env_key = "OPENAI_API_KEY"
wire_api = "responses"
[analytics]
enabled = false
''', encoding="utf-8")
        launch = [args.node, args.codex_acp]
        if scenario == "cancel":
            settings.extend(["--setting", "collaboration_mode=plan"])
    elif agent == "pi":
        pi_dir = home / ".pi/agent"
        env.update(PI_CODING_AGENT_DIR=str(pi_dir), PI_ACP_PI_COMMAND=args.pi)
        write_json(pi_dir / "settings.json", {"defaultProvider": "probe", "defaultModel": "probe", "quietStartup": True})
        write_json(pi_dir / "models.json", {"providers": {"probe": {
            "baseUrl": f"{endpoint}/v1", "api": "openai-completions", "apiKey": "local-probe",
            "models": [{"id": "probe"}],
        }}})
        if scenario == "cancel":
            extension = pi_dir / "extensions/confirm.ts"
            extension.parent.mkdir()
            extension.write_text('''export default function (pi) {
  pi.on("tool_call", async (_event, ctx) => {
    const confirmed = await ctx.ui.confirm("Probe permission", "Allow the probe tool?");
    if (!confirmed) return { block: true, reason: "Probe cancelled" };
  });
}
''', encoding="utf-8")
        launch = [args.node, args.pi_acp]
    else:
        env.update(OPENCODE_DISABLE_MODELS_FETCH="1", OPENCODE_DISABLE_AUTOUPDATE="1",
                   OPENCODE_DISABLE_LSP_DOWNLOAD="1", OPENCODE_CONFIG=str(work / "opencode.json"))
        limit = {"context": 32768, "output": 8192}
        local_provider = {"baseURL": f"{endpoint}/v1", "apiKey": "local-probe"}
        if args.opencode_v1:
            config = {"model": "probe/probe", "autoupdate": False,
                      "permission": {"bash": "ask"} if scenario == "cancel" else {},
                      "provider": {"probe": {
                "npm": "@ai-sdk/openai-compatible", "options": local_provider,
                "models": {"probe": {"name": "probe", "tool_call": True, "limit": limit}},
            }}}
        else:
            config = {"model": "probe/probe", "providers": {"probe": {
                "package": "@opencode/ai/providers/openai-compatible", "settings": local_provider,
                "models": {"probe": {"modelID": "probe", "capabilities": {"tools": True}, "limit": limit}},
            }}}
        write_json(work / "opencode.json", config)
        launch = [args.opencode, "acp"]
    return work, env, launch, settings


def windows_process_table():
    from ctypes import wintypes

    class ProcessEntry(ctypes.Structure):
        _fields_ = [("size", wintypes.DWORD), ("usage", wintypes.DWORD),
                    ("pid", wintypes.DWORD), ("heap", ctypes.c_size_t),
                    ("module", wintypes.DWORD), ("threads", wintypes.DWORD),
                    ("parent", wintypes.DWORD), ("priority", wintypes.LONG),
                    ("flags", wintypes.DWORD), ("exe", wintypes.WCHAR * 260)]

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    snapshot = kernel.CreateToolhelp32Snapshot
    snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
    snapshot.restype = wintypes.HANDLE
    first, next_entry = kernel.Process32FirstW, kernel.Process32NextW
    for read in (first, next_entry):
        read.argtypes = [wintypes.HANDLE, ctypes.POINTER(ProcessEntry)]
        read.restype = wintypes.BOOL
    kernel.CloseHandle.argtypes = [wintypes.HANDLE]
    handle = snapshot(0x00000002, 0)  # TH32CS_SNAPPROCESS
    if handle == ctypes.c_void_p(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    result = {}
    entry = ProcessEntry(size=ctypes.sizeof(ProcessEntry))
    try:
        if not first(handle, ctypes.byref(entry)):
            raise ctypes.WinError(ctypes.get_last_error())
        while True:
            result[entry.pid] = (entry.parent, None, "present", entry.exe)
            if not next_entry(handle, ctypes.byref(entry)):
                break
    finally:
        kernel.CloseHandle(handle)
    return result


def process_table():
    if os.name == "nt":
        return windows_process_table()
    output = subprocess.check_output(["ps", "-axo", "pid=,ppid=,pgid=,stat=,comm="], text=True)
    processes = {}
    for row in output.splitlines():
        pid, parent, group, state, command = row.split(maxsplit=4)
        processes[int(pid)] = (int(parent), int(group), state, pathlib.Path(command).name)
    return processes


def descendants(table, parent):
    found = {parent}
    while True:
        children = {pid for pid, row in table.items() if row[0] in found}
        if children <= found:
            return {pid: table[pid] for pid in found - {parent}}
        found.update(children)


def surviving(before, table):
    return {pid: row for pid, row in table.items()
            if (pid in before or row[1] in before) and not row[2].startswith("Z")}


def observe_crash(process, provider, timeout, scenario):
    if scenario == "tool-crash":
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            before = descendants(process_table(), process.pid)
            if any(row[3] == "sleep" for row in before.values()):
                break
            if process.poll() is not None:
                raise queue.Empty
            time.sleep(0.10)
        else:
            raise queue.Empty
        ready = "tool subprocess running"
    else:
        provider.requests.get(timeout=timeout)
        before = descendants(process_table(), process.pid)
        ready = "provider stream open"
    if not before:
        raise RuntimeError("no agent processes before runtime termination")
    stamp = time.monotonic()
    print(f"runtime pid={process.pid}; {ready}; descendants={before}", flush=True)
    process.kill()
    status = process.wait(5)
    expected = 1 if os.name == "nt" else -signal.SIGKILL
    if status != expected:
        raise RuntimeError(f"runtime exit was {status}, expected {expected}")
    deadlines = (0.25, 2, 8)
    for offset in deadlines:
        time.sleep(max(0, stamp + offset - time.monotonic()))
        print(f"after {offset:g}s live={surviving(before, process_table())}", flush=True)
    return before


def run_probe(args, agent, scenario):
    print(f"\n=== {agent} {scenario} ===", flush=True)
    with tempfile.TemporaryDirectory(prefix="svode-acp-") as temp, http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider) as provider:
        provider.agent, provider.scenario = agent, scenario
        provider.wait, provider.requests, provider.errors = threading.Event(), queue.Queue(), queue.Queue()
        provider.tool_sent = False
        provider.requests_seen = []
        threading.Thread(target=provider.serve_forever, daemon=True).start()
        root = pathlib.Path(temp).resolve()
        endpoint = f"http://127.0.0.1:{provider.server_port}"
        work, env, launch, settings = agent_configuration(args, agent, root, endpoint, scenario)
        command = [args.runtime, "--agent", agent, "--cwd", str(work), "--prompt", TEST_PROMPT]
        if scenario == "cancel":
            command.extend(["--on-pending", "cancel", "--reopen", "--record", str(root / "turn.json")])
        elif scenario == "tool-crash":
            command.extend(["--on-pending", "allow_once"])
        command.extend(settings)
        if sys.platform == "darwin":
            profile = ('(version 1) (allow default) (deny network*) '
                       '(allow network-bind (local ip "localhost:*")) '
                       '(allow network-inbound (local ip "localhost:*")) '
                       '(allow network-outbound (remote ip "localhost:*"))')
            command[:0] = ["/usr/bin/sandbox-exec", "-p", profile]
        before = {}
        with (root / "runtime.log").open("w+") as log:
            process = subprocess.Popen([*command, "--", *launch], env=env, cwd=work,
                                       stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
            captured = False
            try:
                if scenario != "cancel":
                    before = observe_crash(process, provider, args.timeout, scenario)
                    captured = True
                else:
                    captured = process.wait(args.timeout) == 0
            except (subprocess.TimeoutExpired, queue.Empty):
                print("probe deadline reached", flush=True)
            finally:
                if process.poll() is None:
                    before = descendants(process_table(), process.pid)
                    process.kill()
                    process.wait(5)
                for pid in surviving(before, process_table()):
                    with contextlib.suppress(ProcessLookupError):
                        os.kill(pid, signal.SIGTERM if os.name == "nt" else signal.SIGKILL)
                provider.wait.set()
                provider.shutdown()
                log.seek(0)
                runtime_output = log.read()
                for line in runtime_output.splitlines():
                    if not line.startswith(("connected in", "setting ")) or args.verbose:
                        print(line)
                if scenario == "cancel" and not (root / "turn.json").exists():
                    captured = False
                if (root / "turn.json").exists():
                    recording = json.loads((root / "turn.json").read_text())
                    pending = [(delta["value"]["kind"], delta["value"]["state"])
                               for delta in recording["deltas"] if delta.get("change") == "pending"]
                    print(f"recorded request states: {pending}")
                    captured = captured and bool(pending) and pending[0][1] == "pending" and pending[-1][1] == "cancelled"
                    captured = captured and "outcome Some(Cancelled)" in runtime_output and "opened in" in runtime_output
                while not provider.errors.empty():
                    print(f"provider fixture: {provider.errors.get()}")
                print(f"mock replies (route, tools offered): {provider.requests_seen}", flush=True)
    return captured


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for path in ("runtime", "node", "claude", "codex", "pi", "opencode", "claude-acp", "codex-acp", "pi-acp"):
        parser.add_argument(f"--{path}", required=True)
    parser.add_argument("--agent", choices=AGENTS, action="append")
    parser.add_argument("--scenario", choices=("crash", "cancel", "tool-crash"), action="append")
    parser.add_argument("--timeout", type=int, default=30)
    parser.add_argument("--verbose", action="store_true")
    parser.add_argument("--opencode-v1", action="store_true")
    args = parser.parse_args()
    if os.name == "nt" and "tool-crash" in (args.scenario or []):
        parser.error("The tool-crash fixture uses the Unix sleep command")
    failures = []
    for agent in args.agent or AGENTS:
        for scenario in args.scenario or ("crash", "cancel"):
            if not run_probe(args, agent, scenario):
                failures.append(f"{agent} {scenario}")
    if failures:
        parser.exit(1, "Missing evidence: " + ", ".join(failures) + "\n")


if __name__ == "__main__":
    main()
