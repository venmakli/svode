#!/usr/bin/env python3
"""Drive the installed Linux runtime from a disposable unprivileged account."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import signal
import shutil
import socket
import struct
import subprocess
import sys
import time
import uuid


def run(*args, allowed=(0,), timeout=45):
    result = subprocess.run(args, text=True, capture_output=True, timeout=timeout)
    if result.returncode not in allowed:
        raise RuntimeError(
            f"{Path(args[0]).name} {args[1:3]!r}: exit {result.returncode}\n"
            f"{result.stdout}\n{result.stderr}"
        )
    return result


def expect(value, expected, what):
    if value != expected:
        raise AssertionError(f"{what}: got {value!r}, expected {expected!r}")


def eventually(probe, what, timeout=12):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        time.sleep(0.15)
    raise AssertionError(f"Timed out waiting for {what}")


class Channel:
    """Minimal client for small JSON replies over generation 1 framing."""

    def __init__(self, path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(8)
        try:
            self.sock.connect(str(path))
            self.pid, self.uid, _ = struct.unpack(
                "3i", self.sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
            )
            self.send(
                type="hello",
                generations={"min": 1, "max": 1},
                clientClass="cli",
                build="phase-2-lifecycle-qa",
            )
            self.welcome = self.receive()
            expect(self.welcome["type"], "welcome", "handshake")
            expect(self.uid, os.geteuid(), "runtime owner")
            self.call_id = 0
        except BaseException:
            self.sock.close()
            raise

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.sock.close()

    def exact(self, count):
        buffer = bytearray()
        while len(buffer) < count:
            chunk = self.sock.recv(count - len(buffer))
            if not chunk:
                raise EOFError("Runtime closed the byte channel")
            buffer.extend(chunk)
        return bytes(buffer)

    def receive(self):
        size = struct.unpack(">I", self.exact(4))[0]
        if not 1 < size <= 16_385:
            raise AssertionError(f"Unexpected fixture frame size {size}")
        frame = self.exact(size)
        expect(frame[:1], b"J", "fixture frame kind")
        return json.loads(frame[1:])

    def send(self, **message):
        frame = b"J" + json.dumps(message).encode("utf-8")
        self.sock.sendall(struct.pack(">I", len(frame)) + frame)

    def call(self, address, operation, params, *, keyed=False):
        self.call_id += 1
        request = dict(
            type="request", id=self.call_id, address=address,
            operation=operation, params=params,
        )
        if keyed:
            request["key"] = {
                "instanceId": self.welcome["instanceId"],
                "key": str(uuid.uuid4()),
            }
        self.send(**request)
        while True:
            reply = self.receive()
            if reply["type"] == "reply" and reply["id"] == self.call_id:
                expect(reply["outcome"]["status"], "ok", operation + " " + str(reply["outcome"]))
                return reply["outcome"]["value"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--after-container-restart", action="store_true")
    parser.add_argument("mode", choices=("systemd", "container"))
    parser.add_argument("installer", type=Path)
    parser.add_argument("archive", type=Path)
    parser.add_argument("sha256")
    parser.add_argument("agent", type=Path)
    args = parser.parse_args()
    if os.geteuid() == 0 or os.uname().machine != "x86_64":
        parser.error("Expected an unprivileged account on Linux x86_64")
    os.umask(0o077)
    home = Path.home()
    config = home / ".config/svode-phase2-qa"
    expect(os.environ.get("SVODE_PRODUCT_IDENTIFIER"), config.name, "isolated identifier")
    expect(os.environ.get("XDG_CONFIG_HOME"), str(home / ".config"), "isolated configuration")
    if args.after_container_restart and args.mode != "container":
        parser.error("Restart phase is only run inside Docker")
    if not args.after_container_restart and ((home / ".svode").exists() or config.exists()):
        parser.error("The fixture account must start without a Svode installation or configuration")

    supervisor, condition, last_logout, permanent_boot = (
        ("systemd", "linger_enabled", "yes", "without_login")
        if args.mode == "systemd"
        else ("detached", "no_user_manager", "unknown", "not_started")
    )
    if args.mode == "systemd":
        expect(Path("/proc/1/comm").read_text().strip(), "systemd", "PID 1")
        run("systemctl", "--user", "show-environment")
        expect(run("loginctl", "show-user", str(os.geteuid()), "-p", "Linger", "--value").stdout.strip(),
               "yes", "fixture linger")
    else:
        expect(Path("/proc/1/comm").read_text().strip() == "systemd", False, "non-systemd PID 1")
        expect(Path("/run/systemd/system").exists(), False, "no systemd system manager")
        if shutil.which("systemctl"):
            result = subprocess.run(["systemctl", "--user", "show-environment"], capture_output=True)
            expect(result.returncode > 0, True, "no systemd manager in the fixture")
    print(f"Environment {args.mode}: Linux {os.uname().release} x86_64 as uid {os.geteuid()}", flush=True)

    if not args.after_container_restart:
        installed = run("sh", str(args.installer), "--delivered", str(args.archive), args.sha256)
        print(installed.stdout.strip(), flush=True)
    binary = home / ".svode/current/bin/svode-remote-agent"
    print(run(str(binary), "--version").stdout.strip(), flush=True)

    def control(*words, code=0):
        reply = run(str(binary), *words, allowed=(code,))
        return json.loads(reply.stdout)

    def guarantees(value, mode, boot):
        received = value["guarantees"]
        for field, expected in dict(
            supervisor=supervisor, condition=condition, lastLogout=last_logout, mode=mode, bootStart=boot,
        ).items():
            expect(received[field], expected, f"{mode} guarantees.{field}")

    socket_path = config / ".rt/s"
    project = home / "p"
    release = home / "phase2-release"
    entered = release.with_suffix(".entered")
    providers = (
        "codex", "claude-code", "cursor", "opencode", "hermes",
        "pi", "qwen-code", "kimi-code", "grok-build",
    )
    agent_id = "custom-phase2-fixture"
    if not args.after_container_restart:
        expect(control("status")["outcome"], "not_running", "fresh status")
        expect(config.exists(), False, "status must not create runtime configuration")
        config.mkdir(mode=0o700, parents=True)
        metadata = config.stat()
        expect(metadata.st_uid, os.geteuid(), "configuration directory owner")
        expect(metadata.st_mode & 0o777, 0o700, "private configuration directory mode")
        print(f"Configuration directory owner={metadata.st_uid} mode={metadata.st_mode & 0o777:o}", flush=True)
        (config / "agents.json").write_text(json.dumps({
            "agents": {provider: {"enabled": False} for provider in providers},
            "customAgents": [{
                "id": agent_id, "name": "Phase 2 QA", "command": "/usr/bin/python3",
                "args": [str(args.agent), str(release)], "env": {},
            }],
        }))
        (project / ".svode").mkdir(parents=True)
        (project / ".svode/config.json").write_text('{"name":"Phase 2 QA"}\n')
        (project / "README.md").write_text("---\ntitle: Phase 2 QA\n---\n\nInstalled runtime fixture.\n")
        run("git", "-C", str(project), "init", "-q")

    def project_id():
        registry = json.loads((config / "spaces.json").read_text())
        entries = [entry["id"] for entry in registry["spaces"] if entry["path"] == str(project)]
        expect(len(entries), 1, "one canonical registry entry")
        return entries[0]

    def space(channel):
        return {"scope": "space", "spaceId": None, "project": {
            "machineId": channel.welcome["machine"]["id"], "projectId": project_id()
        }}

    def turn(channel, body):
        release.unlink(missing_ok=True)
        entered.unlink(missing_ok=True)
        response = channel.call(
            space(channel), "agent_runtime_start_session",
            {"agent": agent_id, "settings": [], "prompt": [{"type": "text", "text": body}]},
            keyed=True,
        )
        expect(response["outcome"], "started", "synthetic ACP turn")
        eventually(entered.is_file, "ACP prompt delivery")
        expect(entered.read_text(), body, "ACP prompt text")

    def work_in(value):
        return any(item["kind"] == "agent_turn" and item["agent"] == agent_id for item in value["work"])

    def idle_exit():
        # A status call is a client, so it would extend the idle period. Observe the socket passively.
        eventually(lambda: not socket_path.exists(), "on-demand idle exit")
        expect(control("status")["outcome"], "not_running", "idle process is gone")

    def start():
        try:
            return control("start", "--project", str(project))
        except Exception:
            for path in (config, config / ".rt", socket_path):
                if path.exists():
                    info = path.stat()
                    print(f"At failed start: {path} uid={info.st_uid} mode={info.st_mode & 0o777:o}",
                          file=sys.stderr, flush=True)
            detached_log = config / ".rt/demand.stderr"
            if detached_log.is_file():
                print("Detached runtime stderr:", detached_log.read_text(errors="replace"),
                      file=sys.stderr, flush=True)
            raise

    def assert_project(channel):
        page = channel.call(space(channel), "read_page", {"path": "README.md"})
        if "Installed runtime fixture." not in page["body"]:
            raise AssertionError("The restarted runtime did not return the same project Page")

    restart_record = home / "phase2-restart.json"
    if args.after_container_restart:
        before = json.loads(restart_record.read_text())
        registered = control("service", "status")
        expect(registered["enabled"], True, "persisted service registration after restart")
        expect(registered["runtime"], None, "service is stopped before the explicit start")
        expect(registered["projects"], [project_id()], "approval survived container restart")
        guarantees(registered, "permanent", "not_started")
        expect(control("status")["outcome"], "not_running", "status is join-only after container restart")
        recovered = start()
        expect(recovered["outcome"], "started", "explicit start after container restart")
        if recovered["status"]["instanceId"] == before["instance"]:
            raise AssertionError("Restart preserved a crashed process instance ID")
        with Channel(socket_path) as client:
            expect(client.welcome["machine"]["id"], before["machine"], "same installation after Docker restart")
            assert_project(client)
        expect(control("service", "disable")["outcome"], "disabled", "remove reboot fixture service")
        idle_exit()
        print("PASS container restart: persisted service and approval, no autostart, same project after explicit start", flush=True)
        return

    keep_service = False
    try:
        with ThreadPoolExecutor(max_workers=2) as pool:
            started = list(pool.map(lambda _: start(), range(2)))
        expect({value["outcome"] for value in started}, {"started", "joined"}, "concurrent start")
        old_instance = started[0]["status"]["instanceId"]
        expect(started[1]["status"]["instanceId"], old_instance, "shared on-demand runtime")
        guarantees(started[0]["status"], "on_demand", "not_started")

        with Channel(socket_path) as client:
            saved_machine = client.welcome["machine"]["id"]
            if args.mode == "container":
                expect(os.getsid(client.pid), client.pid, "setsid for detached runtime")
            assert_project(client)
            turn(client, "Keep the installed runtime alive")

        # Longer than the current three-second idle grace before using another client.
        time.sleep(4.5)
        active = control("status")
        expect(active["instanceId"], old_instance, "same owner after the last client disconnects")
        expect(work_in(active), True, "accepted ACP turn survives a disconnected client")
        guarded = control("stop", code=2)
        expect(guarded["outcome"], "needs_confirmation", "unconfirmed stop")
        expect(work_in(guarded["status"]), True, "stop identifies the live turn")
        release.touch()
        idle_exit()
        print(f"PASS {args.mode} 2.8: concurrent start and join, work survives disconnect, "
              "uncertain stop refused, explicit release drains to idle", flush=True)

        restarted = start()
        expect(restarted["outcome"], "started", "next explicit start")
        if restarted["status"]["instanceId"] == old_instance:
            raise AssertionError("The new start kept the former instance ID")
        with Channel(socket_path) as client:
            expect(client.welcome["machine"]["id"], saved_machine, "stable machine ID")
        expect(control("stop")["outcome"], "stopping", "explicit idle stop")
        idle_exit()

        enabled = control("service", "enable", "--project", str(project))
        expect(enabled["enabled"], True, "registered service")
        expect(enabled["projects"], [project_id()], "approved project")
        guarantees(enabled, "permanent", permanent_boot)
        instance = enabled["runtime"]["instanceId"]
        unit = f"svode-runtime-{saved_machine}.service"
        unit_file = home / ".config/systemd/user" / unit
        with Channel(socket_path) as client:
            assert_project(client)
            if args.mode == "systemd":
                expect(run("systemctl", "--user", "is-enabled", unit).stdout.strip(),
                       "enabled", "systemd enablement")
                expect(run("systemctl", "--user", "show", unit, "-p", "MainPID", "--value").stdout.strip(),
                       str(client.pid), "actual supervised process")
                expect(unit_file.is_file(), True, "systemd service definition")
            pid = client.pid
            expect(Path(f"/proc/{pid}/exe").resolve(strict=True), binary.resolve(), "fixture executable")
        time.sleep(4.5)
        expect(control("status")["instanceId"], instance, "permanent service remains after idle")
        os.kill(pid, signal.SIGKILL)

        if args.mode == "systemd":
            def changed():
                status = control("status")
                return status.get("instanceId") not in (None, instance)
            eventually(changed, "systemd restart after SIGKILL")
        else:
            eventually(lambda: control("status").get("outcome") == "not_running", "detached process exit")
            time.sleep(2.5)
            expect(control("status")["outcome"], "not_running", "detached service did not respawn")
            recovered = start()
            expect(recovered["outcome"], "started", "explicit restart without supervisor")
            if recovered["status"]["instanceId"] == instance:
                raise AssertionError("Explicit recovery kept the crashed instance ID")
            guarantees(recovered["status"], "permanent", permanent_boot)

        with Channel(socket_path) as client:
            expect(client.welcome["machine"]["id"], saved_machine, "stable machine through recovery")
            assert_project(client)
            turn(client, "Protect live work when disabling the service")

        guarded = control("service", "disable", code=2)
        expect(guarded["outcome"], "needs_confirmation", "unconfirmed disable")
        expect(work_in(guarded["status"]), True, "disable identifies the live turn")
        expect(control("service", "disable", "--confirm", guarded["status"]["confirmation"])["outcome"],
               "disabled", "confirmed disable")
        idle_exit()
        disabled = control("service", "status")
        expect(disabled["enabled"], False, "service disabled")
        expect(disabled["cleanupPending"], False, "no registration cleanup is pending")
        if args.mode == "systemd":
            expect(unit_file.exists(), False, "systemd definition removed")
            if subprocess.run(["systemctl", "--user", "is-enabled", "--quiet", unit]).returncode == 0:
                raise AssertionError("The systemd unit remains enabled")
        print(f"PASS {args.mode} 2.10: service approval and persistence, crash recovery, "
              "guarded disable, runtime and registration cleared", flush=True)
        if args.mode == "container":
            registered = control("service", "enable", "--project", str(project))
            expect(registered["enabled"], True, "enable service for Docker restart")
            restart_record.write_text(json.dumps({
                "instance": registered["runtime"]["instanceId"], "machine": saved_machine,
            }))
            keep_service = True
    finally:
        if not keep_service:
            release.touch()
            for command in (("service", "disable"), ("stop",)):
                try:
                    control(*command)
                except (RuntimeError, ValueError):
                    # The disposable account/container owns hard cleanup after a failed assertion.
                    pass


if __name__ == "__main__":
    main()
