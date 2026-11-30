#!/usr/bin/env python3
"""Bounded Phase 2 check in a real Linux Tauri window against two test repositories."""
import base64
from contextlib import suppress
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen


ELEMENT = "element-6066-11e4-a52e-4f735466cecf"
EDITOR = "//*[@data-slate-editor and @contenteditable='true']"
BASE = "http://127.0.0.1:4444"
IDENTIFIER = "app.svode.desktop.qa12"


def eventually(label, check, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        found = check()
        if found:
            return found
        time.sleep(0.2)
    raise AssertionError(f"Timed out waiting for {label}")


class W3C:
    def __init__(self, application):
        self.session = self.request(
            "/session", "POST",
            {"capabilities": {"alwaysMatch": {
                "tauri:options": {"application": str(application)},
            }, "firstMatch": [{}]}},
            timeout=60,
        )["sessionId"]

    @staticmethod
    def request(path, method="GET", data=None, timeout=20):
        payload = None if data is None else json.dumps(data).encode()
        request = Request(BASE + path, payload,
                          {"Content-Type": "application/json"}, method=method)
        try:
            with urlopen(request, timeout=timeout) as result:
                return json.load(result)["value"]
        except HTTPError as error:
            message = error.read().decode(errors="replace")
            raise AssertionError(f"WebDriver {method} {path}: {message}") from error

    def call(self, path="", method="GET", data=None):
        return self.request(f"/session/{self.session}{path}", method, data)

    def find_visible(self, locator):
        matches = self.call("/elements", "POST", {"using": "xpath", "value": locator})
        for item in matches:
            element = item[ELEMENT]
            try:
                if self.call(f"/element/{element}/displayed"):
                    return element
            except AssertionError as error:
                if "stale element reference" not in str(error):
                    raise
        return None

    def find(self, locator):
        return eventually(locator, lambda: self.find_visible(locator))

    def click(self, locator):
        element = self.find(locator)
        self.call(f"/element/{element}/click", "POST", {})

    def hover(self, locator):
        element = self.find(locator)
        self.call("/actions", "POST", {"actions": [{
            "type": "pointer", "id": "mouse", "parameters": {"pointerType": "mouse"},
            "actions": [{"type": "pointerMove", "origin": {ELEMENT: element},
                         "x": 0, "y": 0, "duration": 100}],
        }]})

    def editor_text(self):
        editor = self.find_visible(EDITOR)
        if editor:
            return self.call(f"/element/{editor}/text")
        return ""

    def append(self, text):
        editor = self.find(EDITOR)
        self.call(f"/element/{editor}/click", "POST", {})
        # The fixture is one line. Use explicit key-up events so WebKit cannot
        # carry a modifier into Svode's global shortcuts.
        keys = ["\ue010", *text]
        events = [
            {"type": action, "value": key}
            for key in keys
            for action in ("keyDown", "keyUp")
        ]
        self.call("/actions", "POST", {"actions": [
            {"type": "key", "id": "qa-editor-keyboard", "actions": events},
        ]})
        self.call("/actions", "DELETE")
        self.expected_editor_text(text.strip())

    def screenshot(self, destination):
        destination.write_bytes(base64.b64decode(self.call("/screenshot")))

    def expected_editor_text(self, phrase):
        eventually(f"editor text {phrase!r}", lambda: phrase in self.editor_text())

    def close(self):
        self.call("", "DELETE")


def git(repo, *args):
    return subprocess.check_output(["git", "-C", str(repo), *args], text=True).strip()


def fixture(root, name, page, content):
    root.mkdir()
    config = root / ".svode"
    config.mkdir()
    (config / "config.json").write_text(json.dumps({"name": name}))
    (root / "README.md").write_text(f"# {name}\n")
    (root / f"{page}.md").write_text(f"---\ntitle: {page}\n---\n\n{content}\n")
    git(root, "init", "-q")
    git(root, "add", ".")
    git(root, "-c", "user.name=QA", "-c", "user.email=qa@example.invalid", "commit", "-qm", "Fixture")


def change_file(path, source):
    temp = path.with_suffix(".qa-tmp")
    temp.write_text(source)
    temp.replace(path)


def button(label):
    return f"//button[@data-sidebar='menu-button' and span[normalize-space(.) = '{label}']]"


def select_page(driver, title):
    locator = f"//*[@data-svode-resource-drag-source and .//span[normalize-space(.) = '{title}']]"
    if not driver.find_visible(locator):
        # The tree action becomes visible when the Artifacts header is hovered.
        driver.hover("//*[@data-slot='sidebar-group-label' and normalize-space(.)='Artifacts']")
        control = "//*[@aria-label='Expand all' or @aria-label='Collapse all']"
        eventually("shown tree control", lambda: driver.find_visible(control))
        expand = driver.find_visible("//*[@aria-label='Expand all']")
        if expand:
            driver.call(f"/element/{expand}/click", "POST", {})
    driver.click(locator)


def runtime_status(binary, need_instance=True):
    result = subprocess.run([str(binary), "status"], capture_output=True, text=True, timeout=4)
    if result.returncode:
        return None
    value = json.loads(result.stdout)
    return value.get("instanceId") if need_instance else value


def start_runtime(binary, path, log):
    pid = subprocess.Popen([str(binary), "--project", str(path)], stdout=log, stderr=log)
    try:
        def connected():
            if pid.poll() is not None:
                raise AssertionError(f"Fixture runtime exited with {pid.returncode}")
            return runtime_status(binary)
        return pid, eventually("standalone instance", connected)
    except BaseException:
        stop_process(pid)
        raise


def stop_process(process):
    if process is None or process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)


def driver_available():
    try:
        W3C.request("/status", timeout=2)
        return True
    except (URLError, OSError):
        return False


def prove_identity(application, remote):
    for executable in (application, remote):
        digest = hashlib.sha256()
        with executable.open("rb") as source:
            for chunk in iter(lambda: source.read(1024 * 1024), b""):
                digest.update(chunk)
        print(f"SHA256 {digest.hexdigest()} {executable}", flush=True)


def main():
    fault_peer = sys.argv[4:] == ["--fault-peer"]
    if len(sys.argv) != 4 and not fault_peer:
        raise SystemExit("usage: webview.py DESKTOP_BINARY STANDALONE_BINARY EVIDENCE_DIR [--fault-peer]")
    desktop = Path(sys.argv[1]).resolve(strict=True)
    remote = Path(sys.argv[2]).resolve(strict=True)
    evidence = Path(sys.argv[3]).resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    if sys.platform != "linux" or "DISPLAY" not in os.environ or os.getuid() == 0:
        raise SystemExit("Run as a normal Linux user under Xvfb or an X11 session.")

    with tempfile.TemporaryDirectory(prefix="svode-qa12-", dir="/tmp") as directory:
        root = Path(directory)
        home = root / "home"
        home.mkdir()
        config = home / ".config" / IDENTIFIER
        config.mkdir(parents=True)
        os.environ.update({
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "XDG_CACHE_HOME": str(home / ".cache"),
            "SVODE_PRODUCT_IDENTIFIER": IDENTIFIER,
            "LANG": "C.UTF-8",
            "LC_ALL": "C.UTF-8",
            "GDK_BACKEND": "x11",
            "TAURI_WEBVIEW_AUTOMATION": "true",
        })
        (home / ".gitconfig").write_text("[user]\n\tname = QA\n\temail = qa@example.invalid\n")
        external = root / "external"
        embedded = root / "embedded"
        fixture(external, "QA Remote", "Remote Page", "Remote initial fixture")
        fixture(embedded, "QA Embedded", "Embedded Page", "Embedded initial fixture")
        (config / "spaces.json").write_text(json.dumps({
            "spaces": [
                {"id": "qa-remote", "path": str(external), "lastOpened": None},
                {"id": "qa-embedded", "path": str(embedded), "lastOpened": None},
            ],
            "lastActive": None,
            "lastView": {"kind": "home"},
        }))
        prove_identity(desktop, remote)
        process = None
        driver = None
        web = None
        if fault_peer:
            controls = root / "fault-controls"
            controls.mkdir()
            os.environ["SVODE_QA_PEER_DIR"] = str(controls)
        with (evidence / "standalone.log").open("w") as runtime_log, (evidence / "webdriver.log").open("w") as driver_log:
            try:
                process, original = start_runtime(remote, external, runtime_log)
                print(f"Separate owner instance {original}", flush=True)
                driver = subprocess.Popen(
                    ["tauri-driver"], stdout=driver_log, stderr=driver_log,
                    start_new_session=True,
                )
                eventually("tauri-driver /status", driver_available, timeout=30)
                web = W3C(desktop)
                if fault_peer:
                    from window_recovery import check_recovery
                    check_recovery(web, external, controls, evidence / "standalone.log", evidence, original)
                    return
                web.click(button("QA Remote"))
                select_page(web, "Remote Page")
                web.expected_editor_text("Remote initial fixture")
                print("PASS external open/read/edit access via native WebView", flush=True)
                web.screenshot(evidence / "external.png")

                source = external / "Remote Page.md"
                marker = " QA save marker"
                web.append(marker)
                eventually("external version on disk", lambda: marker in source.read_text())
                saved = source.read_text()
                assert saved.count(marker.strip()) == 1 and "Remote initial fixture" in saved
                print("PASS external save confirmed by source bytes", flush=True)

                change_file(source, saved + "\nExternal watcher marker\n")
                web.expected_editor_text("External watcher marker")
                print("PASS external atomic rewrite appeared in the open editor", flush=True)

                # Abruptly end only the fixture process, never an installed runtime.
                process.kill()
                process.wait(timeout=10)
                changed = source.read_text() + "\nAfter standalone restart\n"
                change_file(source, changed)
                process, replacement = start_runtime(remote, external, runtime_log)
                assert replacement != original, "Restart reused the old runtime instance"
                web.expected_editor_text("After standalone restart")
                print(f"PASS automatic reload from new standalone instance {replacement}", flush=True)

                web.click(button("All projects"))
                web.click(button("QA Embedded"))
                select_page(web, "Embedded Page")
                web.expected_editor_text("Embedded initial fixture")
                web.append(" QA local marker")
                embedded_page = embedded / "Embedded Page.md"
                eventually("embedded version on disk", lambda: "QA local marker" in embedded_page.read_text())
                assert source.read_text() == changed
                web.screenshot(evidence / "embedded.png")
                print("PASS embedded control and no change in external repository", flush=True)

                # Keep the original failing sequence above. Exercise the dirty
                # document separately, after the restart and placement checks.
                embedded_saved = embedded_page.read_text()
                replacement = embedded_saved + "\nEmbedded external version\n"
                change_file(embedded_page, replacement)
                web.expected_editor_text("Embedded external version")
                web.append(" Draft to keep")
                if embedded_page.read_text() != replacement:
                    raise AssertionError("Draft was already saved before the conflict fixture")
                external_edit = replacement + "\nChanged while typing\n"
                change_file(embedded_page, external_edit)
                conflict = "//*[@data-page-save-block='conflict']"
                web.find(conflict)
                assert "Draft to keep" in web.editor_text()
                assert embedded_page.read_text() == external_edit
                web.click(conflict)
                web.click("//*[@data-page-source-conflict-write]")
                eventually("chosen draft on disk", lambda: "Draft to keep" in embedded_page.read_text())
                assert "Changed while typing" not in embedded_page.read_text()
                print("PASS embedded external reload and explicit save of the retained draft", flush=True)
            except BaseException:
                if web:
                    try:
                        web.screenshot(evidence / "failure.png")
                    except Exception as error:
                        print(f"Screenshot unavailable: {error}", file=sys.stderr)
                raise
            finally:
                if web:
                    with suppress(Exception):
                        web.close()
                try:
                    stop_process(driver)
                finally:
                    stop_process(process)


if __name__ == "__main__":
    main()
