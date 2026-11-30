"""Drive real SSH logouts and a reboot within an isolated Ubuntu x86_64 VM."""
import atexit
import json
import os
from pathlib import Path
import shlex
import socket
import subprocess
import sys
import time

from phase2_runtime import eventually, expect

ADMIN = "svadmin"
DEMAND_YES = "svdemand"
DEMAND_NO = "svdemandno"
SERVICE_YES = "svlinger"
SERVICE_NO = "svlogin"
OWNERS = {
    DEMAND_YES: True,
    DEMAND_NO: False,
    SERVICE_YES: True,
    SERVICE_NO: False,
}
SCRIPTS = Path(__file__).resolve().parent
GUEST = "/var/tmp/svode-qa"


def record(label, value):
    print(f"{label}: {json.dumps(value, sort_keys=True)}", flush=True)


def demand(status, linger):
    check_guarantees(status, "on_demand", linger, "not_started")
    if not any(item["kind"] == "agent_turn" for item in status["work"]):
        raise AssertionError("No live agent turn in the installed runtime")


def check_guarantees(status, mode, linger, boot):
    expect(status["guarantees"], {
        "mode": mode,
        "supervisor": "systemd",
        "lastLogout": "yes" if linger else "no",
        "bootStart": boot,
        "condition": "linger_enabled" if linger else "linger_disabled",
        "action": "connect_explicitly" if linger else "enable_linger",
    }, "installed runtime guarantees")


def same_instance(before, after):
    expect(after["status"]["instanceId"], before["status"]["instanceId"], "same process instance")
    expect(after["pid"], before["pid"], "same process PID")
    expect(after["machine"], before["machine"], "same installation")


def new_instance(before, after):
    assert before["status"]["instanceId"] != after["status"]["instanceId"], after
    expect(after["machine"], before["machine"], "same installation after guest reboot")


def main(folder, archive):
    assert Path("/proc/1/comm").is_file()
    key = folder / "vm-key"
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(key)], check=True)
    public = key.with_suffix(".pub").read_text().strip()
    users = []
    for user in (ADMIN, *OWNERS):
        users.append(f"  - name: {user}\n    lock_passwd: true\n    shell: /bin/bash\n"
                     f"    ssh_authorized_keys:\n      - {public}")
        if user == ADMIN:
            users.append('    sudo: "ALL=(ALL) NOPASSWD:ALL"')
    config = folder / "user-data"
    config.write_text("#cloud-config\nusers:\n" + "\n".join(users) + """
ssh_pwauth: false
package_update: true
packages:
  - dbus-user-session
  - git
write_files:
  - path: /etc/systemd/logind.conf.d/svode-qa.conf
    content: |
      [Login]
      KillUserProcesses=yes
      UserStopDelaySec=3s
runcmd:
  - [systemctl, restart, systemd-logind.service]
""")
    metadata = folder / "meta-data"
    metadata.write_text("instance-id: svode-phase2-linux-boot-qa\nlocal-hostname: svode-linux-qa\n")
    seed = folder / "seed.img"
    subprocess.run(["cloud-localds", str(seed), str(config), str(metadata)], check=True)
    disk = folder / "test.qcow2"
    base = folder / "jammy.img"
    subprocess.run(["qemu-img", "create", "-f", "qcow2", "-F", "qcow2", "-b", str(base),
                    str(disk), "12G"], check=True)
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    accel = "kvm:tcg" if os.access("/dev/kvm", os.R_OK | os.W_OK) else "tcg"
    def launch_vm(serial):
        # The initial Q35 guest reached the kernel's "Restarting system" message
        # but never booted again after the emulated reset. Let the clean reboot
        # exit QEMU and start a fresh emulator on the same persistent guest disk.
        process = subprocess.Popen([
            "qemu-system-x86_64", "-machine", f"q35,accel={accel}", "-smp", "2", "-m", "2048",
            "-no-reboot", "-display", "none", "-monitor", "none", "-serial", f"file:{serial}",
            "-drive", f"file={disk},if=virtio,format=qcow2",
            "-drive", f"file={seed},if=virtio,format=raw,readonly=on",
            "-netdev", f"user,id=net,hostfwd=tcp:127.0.0.1:{port}-:22",
            "-device", "virtio-net-pci,netdev=net",
        ])
        atexit.register(process.terminate)
        return process

    serial_before = folder / "serial-before.log"
    vm = launch_vm(serial_before)
    opts = ["-i", str(key), "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
            "-o", "StrictHostKeyChecking=accept-new", "-o", f"UserKnownHostsFile={folder / 'kh'}",
            "-o", "ConnectTimeout=3", "-o", "LogLevel=ERROR"]

    def ssh(user, *args, check=True, timeout=25):
        result = subprocess.run(["ssh", *opts, "-p", str(port), f"{user}@127.0.0.1", shlex.join(args)],
                                capture_output=True, text=True, timeout=timeout)
        if check and result.returncode:
            raise RuntimeError(f"{user} {args!r} failed ({result.returncode})\n"
                               f"{result.stdout}\n{result.stderr}")
        return result

    def admin(*args, **kwargs):
        return ssh(ADMIN, "sudo", *args, **kwargs).stdout.strip()

    def guest(user, action, *args, observer=False):
        command = ("/usr/bin/python3", f"{GUEST}/boot_probe.py", action, *args)
        if observer:
            home = f"/home/{user}"
            runtime = f"/run/user/{admin('id', '-u', user)}"
            result = admin("setpriv", "--reuid", user, "--regid", user, "--init-groups",
                           "env", f"HOME={home}", f"USER={user}", f"XDG_RUNTIME_DIR={runtime}",
                           f"DBUS_SESSION_BUS_ADDRESS=unix:path={runtime}/bus", *command)
        else:
            result = ssh(user, *command).stdout.strip()
        return json.loads(result)

    def observe(user):
        return json.loads(admin("python3", f"{GUEST}/boot_observer.py", user))

    def wait_out(user, linger):
        def ready():
            state = observe(user)
            manager = state["manager"] == "active" if linger else state["manager"] == "inactive"
            return state if not state["sessions"] and manager else None

        value = eventually(ready, f"{user} last SSH logout and manager state", timeout=22)
        expect(value["linger"], linger, f"{user} observed linger")
        return value

    def boot_id():
        response = ssh(ADMIN, "cat", "/proc/sys/kernel/random/boot_id", check=False)
        if response.returncode == 0:
            return response.stdout.strip()

    boot = eventually(boot_id, "SSH to the booted guest", timeout=240)
    print(ssh(ADMIN, "cloud-init", "status", "--wait", timeout=360).stdout.strip())
    print(admin("sh", "-ec", "cat /etc/os-release && uname -m && systemd --version | head -1"
                " && systemd-analyze cat-config systemd/logind.conf"
                " && /usr/sbin/sshd -T | grep ^usepam"), flush=True)
    expect(admin("cat", "/proc/1/comm"), "systemd", "guest PID 1")
    expect(admin("uname", "-m"), "x86_64", "guest OS architecture")
    admin("install", "-d", "-m755", "-o", ADMIN, "-g", ADMIN, GUEST)
    fixture = Path("crates/svode-remote-agent/tests/fixtures/agent.py").read_text()
    assert fixture.count("time.monotonic() + 20") == 1
    agent = folder / "agent.py"
    agent.write_text(fixture.replace("time.monotonic() + 20", "time.monotonic() + 120"))
    staged = folder / "standalone.tar.gz"
    staged.symlink_to(archive)
    subprocess.run([
        "scp", *opts, "-P", str(port), str(staged), "scripts/install.sh", str(agent),
        *(str(SCRIPTS / name) for name in ("boot_probe.py", "boot_observer.py", "phase2_runtime.py")),
        f"{ADMIN}@127.0.0.1:{GUEST}/",
    ], check=True, timeout=110)
    digest = json.loads(Path(f"{archive}.sha256.json").read_text())
    expect(digest["target"], "x86_64-unknown-linux-gnu", "archive build target")
    record("archive build digest", digest)
    for user, linger in OWNERS.items():
        if linger:
            admin("loginctl", "enable-linger", user)
        print(ssh(user, "python3", f"{GUEST}/boot_probe.py", "install", digest["sha256"]).stdout.strip())
        wait_out(user, linger)
    before = {}
    for user, linger in OWNERS.items():
        on_demand = user in (DEMAND_YES, DEMAND_NO)
        before[user] = guest(user, "demand" if on_demand else "enable")
        status = before[user]["status"]
        if on_demand:
            demand(status, linger)
        else:
            check_guarantees(status, "permanent", linger, "without_login" if linger else "after_login")
        record(f"{user} reported guarantees and accepted work", before[user])
        state = wait_out(user, linger)
        record(f"{user} actual last SSH logout", state)
        if not linger:
            expect(state["runtimePids"], [], "runtime exits after last login without linger")
        else:
            same_instance(before[user], guest(user, "inspect", observer=True))
            if on_demand:
                demand(guest(user, "status", observer=True), True)
            expect(observe(user)["sessions"], [], "observer never logged in as the runtime owner")
        print(f"PASS {user} last SSH logout", flush=True)

    reboot = ssh(ADMIN, "sudo", "systemctl", "reboot", "--no-block", check=False)
    record("requested guest reboot", {"exit": reboot.returncode, "stderr": reboot.stderr.strip()})
    assert reboot.returncode in (0, 255), reboot
    expect(vm.wait(timeout=150), 0, "guest reboot shut down the emulator cleanly")
    assert "reboot: Restarting system" in serial_before.read_text(errors="replace")
    vm = launch_vm(folder / "serial-after.log")
    new_boot = eventually(lambda: (current if (current := boot_id()) and current != boot else None),
                          "a distinct boot ID after guest reboot", timeout=330)
    record("real guest reboot", {"before": boot, "after": new_boot})
    eventually(lambda: observe(SERVICE_YES)["runtimePids"], "linger unit before owner login", timeout=35)
    pre_login = {user: observe(user) for user in OWNERS}
    for user, state in pre_login.items():
        record(f"{user} after reboot before first owner SSH", state)
        expect(state["sessions"], [], "no owner SSH session before observing autostart")
        expect(state["boot"], new_boot, "actual Linux guest boot identity")
        expect(bool(state["runtimePids"]), user == SERVICE_YES, "only linger service autostarts before login")
    after = guest(SERVICE_YES, "inspect", observer=True)
    check_guarantees(after["status"], "permanent", True, "without_login")
    new_instance(before[SERVICE_YES], after)
    for user, linger in ((DEMAND_YES, True), (DEMAND_NO, False)):
        expect(guest(user, "status", observer=True)["outcome"], "not_running", "join-only status after reboot")
        after = guest(user, "restart-demand")
        check_guarantees(after["status"], "on_demand", linger, "not_started")
        new_instance(before[user], after)
        print(f"PASS {user} on demand remained down at boot and started on request", flush=True)

    with subprocess.Popen(["ssh", *opts, "-p", str(port), f"{SERVICE_NO}@127.0.0.1", "sleep", "25"]) as session:
        try:
            eventually(lambda: observe(SERVICE_NO)["sessions"], "first actual SSH login without linger")
            eventually(lambda: observe(SERVICE_NO)["runtimePids"], "enabled service starts after first login")
            after = guest(SERVICE_NO, "inspect", observer=True)
            check_guarantees(after["status"], "permanent", False, "after_login")
            new_instance(before[SERVICE_NO], after)
            guest(SERVICE_NO, "disable", observer=True)
        finally:
            session.terminate()
    guest(SERVICE_YES, "disable", observer=True)
    print("PASS both permanent services matched their boot reports and were disabled", flush=True)


if __name__ == "__main__":
    workspace, package = map(lambda item: Path(item).resolve(), sys.argv[1:])
    main(workspace, package)
