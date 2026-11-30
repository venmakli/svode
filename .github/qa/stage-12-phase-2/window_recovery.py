"""Assertions for the QA-only peer and the unchanged Linux Desktop binary."""
import hashlib
import json


def records(log):
    # A concurrently written partial final line is picked up by the next poll.
    lines = log.read_bytes().split(b"\n")[:-1]
    return [json.loads(line.removeprefix(b"SVODE-QA "))
            for line in lines if line.startswith(b"SVODE-QA ")]


def check_recovery(web, project, controls, log, evidence, instance):
    from webview import button, eventually, select_page

    remote = button("QA Remote")
    missing = "//*[text()='This project cannot open because its runtime lacks the required project or page capabilities.']"
    omit = controls / "omit"
    denied = set()
    for cap, other in [("pages", "project_details"), ("project_details", "pages")]:
        # Wait for the preceding toast to leave so this click needs its own refusal.
        eventually("Home ready for a fresh open", lambda: not web.find_visible(missing))
        omit.write_text(cap)
        start = len(records(log))
        web.click(remote)
        web.find(missing)
        web.find(remote)
        web.find(button("Create project"))
        trace = records(log)[start:]
        welcomes = [e for e in trace if e["kind"] == "welcome"]
        assert welcomes and all(e["instance"] == instance and cap not in e["capabilities"]
                                and other in e["capabilities"] for e in welcomes), trace
        denied.update(e["session"] for e in welcomes)
        web.screenshot(evidence / f"missing-{cap}.png")
        print(f"PASS Home explained the missing {cap} capability", flush=True)

    omit.unlink()
    web.click(remote)
    select_page(web, "Remote Page")
    web.expected_editor_text("Remote initial fixture")
    source = project / "Remote Page.md"
    start = len(records(log))
    (controls / "drop-next-write").touch()
    web.append(" Lost reply marker")

    def readback():
        trace = records(log)[start:]
        dropped = next((e for e in trace if e["kind"] == "dropped"), None)
        if not dropped or "Lost reply marker" not in source.read_text():
            return False
        digest = hashlib.sha256(bytes(project) + b"\0" + source.name.encode()
                                + b"\0" + source.read_bytes()).hexdigest()
        accepted = [e for e in trace if e["kind"] == "completed" and e["op"] == "write_page_body"
                    and e["session"] == dropped["session"] and e["id"] == dropped["id"]]
        assert len(accepted) == 1 and accepted[0]["version"] == digest, (accepted, digest)
        after_drop = trace[trace.index(dropped) + 1:]
        rejoined = {e["session"] for e in after_drop
                    if e["kind"] == "welcome" and e["instance"] == instance}
        return any(e["kind"] == "completed" and e["op"] == "read_page"
                   and e["version"] == digest and e["session"] in rejoined for e in after_drop)

    eventually("same instance returns the accepted version over a new connection", readback)
    assert source.read_text().count("Lost reply marker") == 1
    web.expected_editor_text("Lost reply marker")
    web.append(" Later edit marker")
    eventually("second user edit persisted", lambda: "Later edit marker" in source.read_text())
    web.click(button("All projects"))
    web.find(remote)
    trace = records(log)
    denied_requests = [e for e in trace if e["kind"] == "request" and e["session"] in denied]
    assert not denied_requests, denied_requests
    writes = [e for e in trace[start:] if e.get("op") == "write_page_body"]
    requests = [(e["session"], e["id"]) for e in writes if e["kind"] == "request"]
    completed = [(e["session"], e["id"]) for e in writes if e["kind"] == "completed"]
    assert len(requests) == 2 and requests == completed, writes
    assert all(source.read_text().count(marker) == 1
               for marker in ("Lost reply marker", "Later edit marker"))
    print("PASS rejected handshakes issued zero requests; lost reply recovered by version readback;"
          " two user edits produced exactly two calls, both completed", flush=True)
