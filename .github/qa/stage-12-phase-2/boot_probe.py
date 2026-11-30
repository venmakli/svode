"""Run inside the disposable Ubuntu guest under the selected Svode owner."""
import json
import os
from pathlib import Path
import sys

from phase2_runtime import Channel, eventually, expect, run

HOME = Path.home()
CONFIG = HOME / ".config/svode-phase2-boot"
PROJECT = HOME / "project"
REMOTE = HOME / ".svode/current/bin/svode-remote-agent"
SOCKET = CONFIG / ".rt/s"
TEXT = "Project content across systemd logout and reboot."
AGENT = "custom-phase2-boot-fixture"
RELEASE = HOME / "release"
PROVIDERS = (
    "codex", "claude-code", "cursor", "opencode", "hermes",
    "pi", "qwen-code", "kimi-code", "grok-build",
)


def control(*args):
    return json.loads(run(str(REMOTE), *args).stdout)


def install(digest):
    print(run("sh", "/var/tmp/svode-qa/install.sh", "--delivered",
              "/var/tmp/svode-qa/standalone.tar.gz", digest).stdout.strip())
    print(run(str(REMOTE), "--version").stdout.strip())
    CONFIG.mkdir(parents=True, mode=0o700)
    PROJECT.mkdir()
    (PROJECT / ".svode").mkdir()
    (PROJECT / ".svode/config.json").write_text('{"name":"Phase 2 Linux boot QA"}\n')
    (PROJECT / "README.md").write_text("---\ntitle: Boot QA\n---\n\n" + TEXT + "\n")
    run("git", "-C", str(PROJECT), "init", "-q")
    (CONFIG / "agents.json").write_text(json.dumps({
        "agents": {provider: {"enabled": False} for provider in PROVIDERS},
        "customAgents": [{
            "id": AGENT, "name": "Phase 2 boot QA", "command": "/usr/bin/python3",
            "args": ["/var/tmp/svode-qa/agent.py", str(RELEASE)], "env": {},
        }],
    }))


def assert_ssh_session():
    expect(run("loginctl", "show-session", os.environ["XDG_SESSION_ID"],
               "-p", "Service", "--value").stdout.strip(), "sshd", "PAM/logind session service")
    run("systemctl", "--user", "show-environment")


def project_address(client):
    entries = json.loads((CONFIG / "spaces.json").read_text())["spaces"]
    project, = [entry["id"] for entry in entries if entry["path"] == str(PROJECT)]
    return {
        "scope": "space", "spaceId": None,
        "project": {"machineId": client.welcome["machine"]["id"], "projectId": project},
    }


def inspect():
    status = control("status")
    with Channel(SOCKET) as client:
        page = client.call(project_address(client), "read_page", {"path": "README.md"})
        assert TEXT in page["body"], page
        expect(client.welcome["instanceId"], status["instanceId"], "same instance as status")
        return {"status": status, "pid": client.pid, "machine": client.welcome["machine"]["id"]}


def start_demand(turn):
    outcome = control("start", "--project", str(PROJECT))
    expect(outcome["outcome"], "started", "explicit on-demand start")
    if turn:
        prompt = "Accepted work before the last SSH logout"
        entered = RELEASE.with_suffix(".entered")
        with Channel(SOCKET) as client:
            response = client.call(project_address(client), "agent_runtime_start_session", {
                "agent": AGENT, "settings": [], "prompt": [{"type": "text", "text": prompt}],
            }, keyed=True)
            expect(response["outcome"], "started", "accepted ACP turn")
            eventually(entered.is_file, "prompt delivery")
            expect(entered.read_text(), prompt, "prompt")
    return inspect()


def main():
    assert os.getuid() != 0
    assert os.uname().machine == "x86_64"
    os.umask(0o077)
    os.environ["SVODE_PRODUCT_IDENTIFIER"] = CONFIG.name
    os.environ["XDG_CONFIG_HOME"] = str(HOME / ".config")
    os.environ["XDG_DATA_HOME"] = str(HOME / ".local/share")
    action, *args = sys.argv[1:]
    if action == "install":
        assert_ssh_session()
        install(*args)
        return
    if action == "demand":
        assert_ssh_session()
        value = start_demand(turn=True)
    elif action == "restart-demand":
        assert_ssh_session()
        value = start_demand(turn=False)
    elif action == "enable":
        assert_ssh_session()
        service = control("service", "enable", "--project", str(PROJECT))
        expect(service["enabled"], True, "service is enabled")
        value = inspect()
        expect(service["runtime"]["instanceId"], value["status"]["instanceId"], "service owner")
    elif action == "disable":
        value = control("service", "disable")
        expect(value["outcome"], "disabled", "service disabled")
        expect(control("service", "status")["enabled"], False, "service registration removed")
    elif action == "inspect":
        value = inspect()
    elif action == "status":
        value = control("status")
    else:
        raise RuntimeError(f"Unknown fixture operation {action}")
    print(json.dumps(value))


if __name__ == "__main__":
    main()
