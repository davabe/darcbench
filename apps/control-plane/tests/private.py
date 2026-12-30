"""Drive the real service and agent over a private socket, without third-party clients."""
import concurrent.futures
import contextlib
import hashlib
import http.client
import json
import math
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import time

root = Path(os.environ["DARC_TEST_ROOT"])
# Only scripts/check-private.sh creates this private, Unix-only test cluster.
if (root.parent != Path("/tmp") or not root.name.startswith("darc-private.")
        or root.is_symlink() or not (root / "pg" / "postmaster.pid").is_file()
        or not (root / ".s.PGSQL.5432").is_socket()
        or os.environ["DARC_PG_SOCKET"] != str(root)
        or os.environ["DARC_PG_DATABASE"] != "darc" or os.environ["DARC_PG_USER"] != "darc"):
    raise RuntimeError("requires the disposable cluster from scripts/check-private.sh")
control = os.environ["DARC_CONTROL"]
agent = os.environ["DARC_AGENT"]
objects = root / "objects"
objects.mkdir(mode=0o700)
sock = str(root / "control.sock")


def execute(*cmd, token="", ok=True):
    p = subprocess.run(cmd, input=token.encode(), stdout=subprocess.PIPE, timeout=20)
    assert (p.returncode == 0) == ok, (cmd, p.returncode)
    return json.loads(p.stdout) if p.stdout else None


def request(token, path, method="GET", data=None, status=200, **headers):
    conn = http.client.HTTPConnection("localhost", timeout=10)
    conn.sock = socket.socket(socket.AF_UNIX)
    conn.sock.settimeout(10)
    conn.sock.connect(sock)
    if token:
        headers["Authorization"] = "Bearer " + token
    if isinstance(data, dict):
        data = json.dumps(data)
    try:
        conn.request(method, "/v1/" + path, data, headers)
        response = conn.getresponse()
        assert response.status in (status if isinstance(status, tuple) else (status,)), (path, response.status, status)
        assert response.getheader("Cache-Control") == "no-store"
        if path == "history.html" and status == 200:
            assert response.getheader("Content-Type").startswith("text/html")
            return response.read().decode()
        return json.loads(response.read())
    finally:
        conn.close()


def provision(org, team):
    return execute(control, "provision", "--org", org, "--team", team, "--owner", "lead")["token"]


def snapshot_rows(report):
    data = report.split('<script id="data" type="application/json">', 1)[1].split("</script>", 1)[0]
    return {row["id"]: row for row in json.loads(data)}


def check_snapshot(row, job):
    assert row["status"] == "processed" and row["id"] == job["run_id"]
    assert row["state"] == job["source_state"] and row["started"] == job["started_at"]
    assert row["validator"] == job["validator_version"] and job["verification_scope"] == "bundle_only"
    for displayed, stored in {
        "sampled": "sampled_metrics",
        "summaries": "summary_only_metrics",
        "checked": "contract_checked_modules",
        "unknown": "unknown_contract_modules",
        "unverified": "missing_comparability_records",
        "changed": "changed_comparability_modules",
        "cpuAllocationGaps": "cpu_allocation_gaps",
        "systemInventoryGaps": "system_inventory_gaps",
        "incomplete": "incomplete_modules",
        "unattempted": "unattempted_modules",
        "storageTargets": "unresolved_storage_targets",
        "shortStorageTails": "undersampled_storage_tails",
        "storageTails": "unresolved_storage_tails",
        "cacheLatencies": "unresolved_cache_latencies",
        "networkPaths": "unresolved_network_paths",
        "idleWebWindows": "empty_web_capacity_windows",
        "webLatencies": "unresolved_web_latencies",
    }.items():
        assert type(job[stored]) is int and job[stored] >= 0, stored
        assert row.get(displayed) == job[stored], (displayed, row.get(displayed), job[stored])
    for display, detail in ((row["a"], job["original"]), (row["b"], job["rescored"])):
        assert display["model"] == detail["scoring_model"] and display["profile"] == detail["profile"]
        assert display["uncalibrated"] == detail["uncalibrated"]
        if detail["total"] is None:
            assert display["total"] is None
        else:
            assert math.isclose(display["total"], detail["total"])
        assert len(display["categories"]) == len(detail["categories"])
        for item, full in zip(display["categories"], detail["categories"]):
            assert item["key"] == full["key"] and item["count"] == full["metric_count"]
            assert math.isclose(item["score"], full["score"])


def start(database="darc", store=objects):
    server = subprocess.Popen([control, "--database", database, "serve", "--socket", sock,
                               "--objects", store, "--team-quota-mib", "1"])
    for _ in range(200):
        if Path(sock).exists():
            return server
        assert server.poll() is None
        time.sleep(0.025)
    server.kill()
    raise TimeoutError("service did not start")


def stop(server):
    server.send_signal(signal.SIGINT)
    assert server.wait(timeout=10) == 0


PSQL = ["psql", "-XAt", "-h", root, "-p", "5432", "-U", "darc", "-d", "darc", "-v", "ON_ERROR_STOP=1"]


def sql(query):
    return subprocess.check_output([*PSQL, "-c", query], text=True).strip()


def restore_pair():
    """Called with all workers and the API stopped. Keep the source intact."""
    admin = ["-h", root, "-p", "5432", "-U", "bootstrap", "-w"]
    cluster = subprocess.check_output(
        ["psql", *admin, "-XAt", "-d", "darc", "-c",
         "SELECT current_setting('data_directory'), current_setting('listen_addresses')"],
        text=True, timeout=10)
    if cluster.strip() != f"{root}/pg|":
        raise RuntimeError("refusing to back up an unrelated cluster")
    wait(lambda: sql("SELECT count(*) FROM pg_stat_activity WHERE datname='darc' AND pid<>pg_backend_pid()") == "0")
    backup = root / "backup"
    backup.mkdir(mode=0o700)
    dump = backup / "history.dump"
    # Forced row-level security requires a separate administrator to dump all teams.
    subprocess.run(["pg_dump", *admin, "-Fc", "-f", dump, "darc"], check=True, timeout=20)
    shutil.copytree(objects, backup / "objects", symlinks=True)
    subprocess.run(["createdb", *admin, "-O", "darc", "restored"], check=True, timeout=20)
    subprocess.run(["pg_restore", *admin, "--exit-on-error", "--single-transaction",
                    "-d", "restored", dump], check=True, timeout=20)
    restored = root / "restored-objects"
    shutil.copytree(backup / "objects", restored, symlinks=True)
    assert {p.name for p in objects.iterdir()} == {p.name for p in restored.iterdir()}
    for path in restored.iterdir():
        source = objects / path.name
        assert not path.is_symlink() and not path.samefile(source)
        assert path.read_bytes() == source.read_bytes()
    return restored


@contextlib.contextmanager
def hold(query):
    """Keep a transaction open while the body runs, then roll it back."""
    with subprocess.Popen([*PSQL, "-q"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as session:
        session.stdin.write(query + "\n")
        session.stdin.flush()
        assert session.stdout.readline().strip() == "held"
        yield
        session.stdin.close()


def wait(ready, interval=0.1):
    deadline = time.monotonic() + 20
    while not ready():
        assert time.monotonic() < deadline, "timed out"
        time.sleep(interval)


def upload(name, token):
    return execute(agent, "--home", root / "agent", "connect", "upload", "--socket", sock, root / name,
                   token=token)["run_id"]


def chunk(token, payload, count, offset=0, status=200):
    path = "uploads/" + hashlib.sha256(payload).hexdigest()
    return request(token, path, "PUT", payload[offset:offset+count], status,
                   **{"Upload-Length": str(len(payload)), "Upload-Offset": str(offset)})


execute(control, "init")
owner = provision("lab", "A")
sibling = provision("lab", "B")
other = provision("other", "A")
server = start()
try:
    request(None, "runs", status=401)
    request(None, "runs?token=dummy", status=401)
    op = request(owner, "members", "POST", {"role": "operator", "name": "tech"})
    reader = request(owner, "members", "POST", {"role": "reader", "name": "viewer"})
    retired = reader["token"]
    reader = request(retired, "rotate", "POST")
    request(retired, "runs", status=401)
    request(reader["token"], "invites", "POST", {}, 403)
    request(op["token"], "members", "POST", {}, 403)
    request(other, "principals/" + str(reader["id"]), "DELETE", status=404)
    request(owner, "members", "POST", {"role": "owner", "name": "second"}, 400)
    identity = execute(agent, "--home", root / "agent", "connect", "identity")
    invite = {"name": "test agent", "public_key": identity["public_key"]}
    expired = request(owner, "invites", "POST", invite)
    sql(f"UPDATE darc.principals SET expires=now()-interval '1 hour' WHERE id={expired['id']}")
    request(expired["token"], "enrol", "POST", {}, 401)
    ticket = request(op["token"], "invites", "POST", invite)
    enrol = ["connect", "enrol", "--socket", sock]
    execute(agent, "--home", root/"wrong", "connect", "identity")
    execute(agent, "--home", root/"wrong", *enrol, token=ticket["token"], ok=False)
    issued = execute(agent, "--home", root / "agent", *enrol, token=ticket["token"])
    request(ticket["token"], "enrol", "POST", {}, 401)
    key = issued["token"]
    request(key, "runs", status=403)
    request(owner, "uploads/" + "0"*64, status=403)
    print("OK team roles, expiry, key ownership and one-time enrolment")
    assert request(key, "uploads/" + "0"*64)["offset"] == 0
    chunk(key, b"x" * 262145, 262145, status=413)
    data = (root/"large").read_bytes()
    limit = 1 << 20
    request(key, "storage", status=403)
    empty = {"limit_bytes": limit, "reserved_bytes": 0, "committed_bytes": 0,
             "available_bytes": limit}
    # The client must reject before opening a socket. A legacy client
    # sending the same signed test bytes must still fail final admission.
    old = root / "private-diagnostic"
    with socket.socket(socket.AF_UNIX) as probe:
        probe.bind(str(root / "no-contact.sock"))
        probe.listen(1)
        denied = subprocess.run(
            [agent, "--home", root / "agent", "connect", "upload",
             "--socket", probe.getsockname(), old],
            input=key.encode(), capture_output=True, timeout=10,
        )
        assert denied.returncode and b"private container output" in denied.stderr
        assert b"private-marker" not in denied.stdout + denied.stderr
        probe.setblocking(False)
        try:
            connection, _ = probe.accept()
        except BlockingIOError:
            pass
        else:
            connection.close()
            raise AssertionError("client attempted a private transfer")
    diagnostic = old.read_bytes()
    assert len(diagnostic) <= 256 * 1024
    chunk(key, diagnostic, len(diagnostic), status=422)
    assert request(reader["token"], "storage") == empty
    print("OK private diagnostic withheld before connect and refused at admission")
    # A field lost in typed deserialization must never reach an upload or a
    # rescore. Keep the following original in the batch to check its ordinal.
    extra = json.loads((root / "small").read_bytes())
    extra["meta"]["annotation"] = "unsigned"
    changed = root / "extra-field"
    changed.write_text(json.dumps(extra))
    execute(agent, "--home", root / "agent", "connect", "upload", "--socket", sock,
            changed, token=key, ok=False)
    batch = subprocess.run([os.environ["DARC_RESCORE"], changed, root / "small"],
                           capture_output=True, timeout=20)
    rejected, known = map(json.loads, batch.stdout.splitlines())
    assert batch.returncode == 3 and rejected["error"]["code"] == "malformed"
    assert known["input"] == 2 and known["status"] == "rescored"
    assert request(reader["token"], "storage") == empty
    second = execute(agent, "--home", root/"wrong", "connect", "identity")
    grant = request(owner, "invites", "POST", {"name": "second", "public_key": second["public_key"]})
    agent2 = execute(agent, "--home", root/"wrong", *enrol, token=grant["token"])
    keys = (key, agent2["token"])
    assert len(data) > limit // 2
    path = "uploads/" + hashlib.sha256(data).hexdigest()
    request(key, path, "PUT", data[:1], 400,
            **{"Upload-Offset": "0", "upload-offset": "1", "Upload-Length": str(len(data))})
    assert request(owner, "storage") == empty
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        replies = list(pool.map(lambda k: chunk(k, data, 1, status=(200, 507)), keys))
    winner = replies.index({"offset": 1, "complete": False})
    assert replies[1-winner] == {"error": "team_quota_exceeded"}
    assert request(sibling, "storage") == request(other, "storage") == empty
    assert not request(keys[1-winner], path, "DELETE")["cancelled"]
    assert request(owner, "storage")["reserved_bytes"] == len(data)
    assert request(keys[winner], path, "DELETE")["cancelled"]
    assert not request(keys[winner], path, "DELETE")["cancelled"]
    assert request(owner, "storage") == empty
    chunk(key, data, 1)
    assert execute(agent, "--home", root / "agent", "connect", "cancel", "--socket", sock,
                   root/"large", token=key)["cancelled"]
    chunk(keys[1], b"a" * limit, 1)
    chunk(key, b"x", 1, status=507)
    assert request(owner, "storage")["available_bytes"] == 0
    team = request(owner, "me")["team"]
    sql(f"SET darc.team='{team}'; UPDATE darc.uploads SET touched=now()-interval '25 hours'")
    assert request(owner, "storage") == empty
    # The sweep skips a row somebody holds instead of failing the worker.
    with hold(f"SET darc.team='{team}'; BEGIN; SELECT 'held' FROM darc.uploads FOR UPDATE;"):
        execute(control, "work", "--objects", objects)
    execute(control, "work", "--objects", objects)
    assert sql(f"SET darc.team='{team}'; SELECT count(*) FROM darc.uploads").endswith("0")
    assert chunk(key, data, 1234)["offset"] == 1234
    assert chunk(key, data, 1, 1234)["offset"] == 1235
    assert request(owner, "storage")["reserved_bytes"] == len(data)
    assert request(keys[1], "uploads/" + hashlib.sha256(b"a" * limit).hexdigest())["offset"] == 0
    print("OK atomic team quota, exact capacity, cancellation, isolation, expiry and resume")
    chunk(key, data, 1234, status=409)
    stop(server)
    server = start()
    assert request(owner, "storage")["reserved_bytes"] == len(data)
    large = upload("large", key)
    request(key, path, "PUT", data[:1], 400)
    chunk(key, data, 1, status=409)
    assert chunk(key, data, 1, len(data)-1)["run_id"] == large
    assert not request(key, path, "DELETE")["cancelled"]
    chunk(keys[1], data, 1, status=507)
    assert upload("large", key) == large
    # Hanging up halfway through a commit must not leave an object without a
    # row. Hold the team so that the request is certainly under way.
    payload = (root/"small").read_bytes()
    with (hold(f"BEGIN; SELECT 'held' FROM darc.teams WHERE id={team} FOR UPDATE;"),
          socket.socket(socket.AF_UNIX) as conn):
        conn.connect(sock)
        conn.sendall((f"PUT /v1/uploads/{hashlib.sha256(payload).hexdigest()} HTTP/1.1\r\n"
                      f"Host: localhost\r\nAuthorization: Bearer {key}\r\nUpload-Offset: 0\r\n"
                      f"Upload-Length: {len(payload)}\r\nContent-Length: {len(payload)}\r\n\r\n").encode() + payload)
        wait(lambda: sql("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type='Lock'") == "1")
        conn.close()
        time.sleep(0.1)
    small = json.loads(payload)["run"]["run_id"]
    wait(lambda: sql(f"SET darc.team='{team}'; SELECT count(*) FROM darc.runs WHERE run_id='{small}'").endswith("1"))
    assert upload("small", key) == small
    # The replacement for this key never reaches anybody. The key must survive.
    with (hold(f"BEGIN; SELECT 'held' FROM darc.principals WHERE secret_hash='{hashlib.sha256(key.encode()).hexdigest()}' FOR UPDATE;"),
          socket.socket(socket.AF_UNIX) as conn):
        conn.connect(sock)
        conn.sendall((f"POST /v1/rotate HTTP/1.1\r\nHost: localhost\r\n"
                      f"Authorization: Bearer {key}\r\nContent-Length: 0\r\n\r\n").encode())
        wait(lambda: sql("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type='Lock'") == "1")
        conn.close()
        time.sleep(0.1)
    wait(lambda: sql("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type='Lock'") == "0")
    time.sleep(0.2)
    request(key, "uploads/" + "0" * 64)
    invalid = upload("invalid", key)
    conflict = (root/"conflict").read_bytes()
    chunk(key, conflict, len(conflict), status=409)
    unredacted = (root/"small").read_bytes().replace(b"[redacted]", b"private-name")
    chunk(key, unredacted, len(unredacted), status=422)
    used = sum(p.stat().st_size for p in objects.iterdir())
    assert request(owner, "storage") == dict(empty, committed_bytes=used, available_bytes=limit-used)
    assert len(list(objects.iterdir())) == 3
    assert request(sibling, "runs") == request(other, "runs") == []
    request(sibling, "runs/" + large, status=404)
    assert sql("SELECT count(*) FROM darc.runs") == "0"
    initial = request(owner, "runs")
    assert len(initial) == 3 and all(r["status"] == "queued" for r in initial)
    seq = {r["run_id"]: str(r["seq"]) for r in initial}
    request(owner, "runs/" + large, "DELETE", status=409, **{"Confirm-Seq": seq[large]})
    queued = snapshot_rows(request(owner, "history.html"))
    assert set(queued) == {large, small, invalid} and all(r["status"] == "queued" for r in queued.values())
    print("OK resume after restart, duplicate, conflict, redaction and row isolation")
    schedule = "runs/" + small + "/rescore"
    model = {"model": "dbs/0.1.0-dev"}
    request(reader["token"], schedule, "POST", model, 403)
    request(other, schedule, "POST", model, 404)
    assert request(owner, schedule, "POST", model)["created"]
    assert not request(owner, schedule, "POST", model)["created"]
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        list(pool.map(lambda _: execute(control, "work", "--objects", objects), range(2)))
    report = request(reader["token"], "history.html")
    snapshot = snapshot_rows(report)
    assert set(snapshot) == {large, small, invalid}
    assert snapshot[invalid]["status"] == "rejected" and snapshot[invalid]["error"] == "score_mismatch"
    assert small in report and large in report and "score_mismatch" in report
    assert "test_payload" not in report and key not in report
    assert small not in request(other, "history.html")
    request(key, "history.html", status=403)
    rows = request(reader["token"], "runs")
    assert len(rows) == 3
    assert len(request(owner, "runs", **{"Before-Seq": str(rows[0]["seq"])})) == 2
    small_jobs = request(owner, "runs/" + small)
    assert len(small_jobs) == 2
    current = next(r["model"] for r in rows if r["run_id"] == small)
    check_snapshot(snapshot[small], next(j["result"] for j in small_jobs if j["model"] == current))
    check_snapshot(snapshot[large], request(owner, "runs/" + large)[0]["result"])
    bad = request(owner, "runs/" + invalid)[0]
    assert bad["error"]["code"] == "score_mismatch" and not bad["result"]
    pair = request(reader["token"], f"compare/{large}/{small}")
    assert pair["same_profile"] and not pair["rankable"] and pair["same_agent"]
    assert all(item["scores"]["uncalibrated"] for item in pair["runs"])
    request(owner, f"compare/{large}/{invalid}", status=409)
    print("OK two workers, immutable versions, rejected score, private comparison")
    saved = next(path for path in objects.iterdir() if path.read_bytes() == data)
    unavailable = root / "disconnected"
    saved.rename(unavailable)
    recovery = "runs/" + large + "/rescore"
    request(owner, recovery, "POST", model)
    execute(control, "work", "--objects", objects)
    problem = request(owner, "runs/" + large)[0]
    assert problem["error"]["code"] == "object_unavailable"
    unavailable.rename(saved)
    # A restarted database interrupts a long-lived worker, it does not end it.
    others = "FROM pg_stat_activity WHERE usename='darc' AND pid<>pg_backend_pid()"
    with subprocess.Popen([control, "work", "--objects", objects, "--watch"], stderr=subprocess.DEVNULL) as worker:
        wait(lambda: sql(f"SELECT count(*) {others}") == "1")
        assert sql(f"SELECT pg_terminate_backend(pid) {others}") == "t"
        assert request(owner, recovery, "POST", model)["created"]
        wait(lambda: request(owner, "runs/" + large)[0]["result"], 0.5)
        assert worker.poll() is None
        worker.terminate()
    assert request(owner, "runs/" + large)[0]["result"]["run_id"] == large
    print("OK private HTML, missing object quarantine, restore and retry")
    cancelled = request(op["token"], "invites", "POST", invite)
    pending = request(owner, "invites", "POST", invite)
    recover = [control, "recover-owner", "--org", "lab", "--team", "A", "--owner"]
    execute(*recover, "tech", ok=False)
    execute(*recover, "missing", ok=False)
    preview = execute(*recover, "lead")
    me = request(owner, "me")
    assert "token" not in preview and preview["id"] == me["id"]
    output = root / "new-owner.json"
    apply = [*recover, "lead", "--confirm", preview["confirm"], "--output"]
    execute(*apply, root/"large", ok=False)
    assert (root/"large").read_bytes() == data
    execute(*apply, root/"missing"/"file", ok=False)
    assert request(owner, "me") == me
    assert not any(e["event"] == "owner.recovered" for e in request(owner, "audit"))
    sql(f"UPDATE darc.principals SET requests=120,window_start=now() WHERE id={me['id']}")
    request(owner, "me", status=429)
    # Only one administrator can apply a given preview, even on separate processes.
    outputs = [output, root / "racing-owner.json"]
    def attempt(path):
        return subprocess.run([*apply, path], capture_output=True, timeout=10)
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        results = list(pool.map(attempt, outputs))
    assert sum(r.returncode == 0 for r in results) == 1
    index = next(i for i, r in enumerate(results) if r.returncode == 0)
    assert not outputs[1-index].exists()
    output = outputs[index]
    assert output.stat().st_mode & 0o777 == 0o600
    assert json.loads(results[index].stdout)["revoked_invites"] == 1
    previous = owner
    owner = json.loads(output.read_text())["token"]
    assert all(owner.encode() not in r.stdout+r.stderr for r in results)
    request(previous, "me", status=401)
    request(pending["token"], "enrol", "POST", {}, 401)
    assert request(owner, "me") == me
    assert request(sibling, "storage") == request(other, "storage") == empty
    assert request(owner, "runs") == rows
    assert request(key, path)["complete"]
    active = request(owner, "principals")
    assert not next(item for item in active if item["id"] == cancelled["id"])["revoked"]
    assert next(item for item in active if item["id"] == pending["id"])["revoked"]
    assert execute(*recover, "lead")["confirm"] != preview["confirm"]
    print("OK owner recovery, rollback, concurrent confirmation, invitations and history")
    # Rebuild the v1 job key in this disposable cluster. Two accepted jobs
    # now have an older validator. One is still pending. A rejection only
    # has the previous model and no known validator. Keep RLS enforced.
    stop(server)
    legacy = "dbv/0.3.0"
    validator = rows[0]["validator"]
    assert validator != legacy
    sql(f"""SET darc.team='{team}';
        ALTER TABLE darc.jobs DROP CONSTRAINT jobs_pkey, DROP COLUMN validator,
            ADD PRIMARY KEY(team,digest,model);
        ALTER TABLE darc.runs DROP COLUMN deleting_store;
        UPDATE darc.jobs SET result=jsonb_set(result, '{{validator_version}}', to_jsonb('{legacy}'::text))
            WHERE result IS NOT NULL AND model='{current}';
        UPDATE darc.jobs SET result=NULL WHERE model='{model["model"]}' AND
            digest=(SELECT digest FROM darc.runs WHERE run_id='{large}');
        UPDATE darc.jobs SET model='dbs/0.2.0-dev' WHERE failure IS NOT NULL;
        UPDATE darc.version SET v=1;""")
    execute(control, "work", "--objects", objects, ok=False)
    execute(control, "migrate")
    execute(control, "migrate")
    assert sql("SELECT v FROM darc.version") == "2"
    assert sql("SELECT count(*) FROM darc.jobs") == "0"
    server = start()
    missing = request(owner, "runs")
    assert {r["run_id"] for r in missing} == {small, large, invalid}
    assert all(r["status"] == "needs_validation" and r["total"] is None for r in missing)
    assert all(r["status"] == "needs_validation" for r in snapshot_rows(request(owner, "history.html")).values())
    request(owner, f"compare/{small}/{large}", status=409)
    prior_failure, = request(owner, "runs/" + invalid)
    assert prior_failure["model"] == "dbs/0.2.0-dev"
    assert prior_failure["validator"] == "legacy-unknown"
    assert request(owner, "runs/" + large)[0]["validator"] == validator
    prior = next(j for j in request(owner, "runs/" + small) if j["model"] == current)
    assert prior["validator"] == prior["result"]["validator_version"] == legacy
    request(reader["token"], "revalidate", "POST", status=403)
    assert request(other, "revalidate", "POST")["created"] == 0
    assert request(owner, schedule, "POST", {"model": current})["created"]
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        counts = list(pool.map(lambda k: request(k, "revalidate", "POST")["created"],
                               [op["token"], owner]))
    assert sorted(counts) == [0, 2]
    assert request(owner, "revalidate", "POST")["created"] == 0
    assert all(r["status"] == "queued" for r in request(owner, "runs"))
    execute(control, "work", "--objects", objects)
    after = request(owner, "runs/" + small)
    assert prior in after and len(after) == 3
    assert prior_failure in request(owner, "runs/" + invalid)
    assert {j["validator"] for j in after if j["model"] == current} == {validator, legacy}
    assert request(owner, "runs") == rows
    assert len(request(owner, f"compare/{small}/{large}")["runs"]) == 2
    assert request(owner, "revalidate", "POST")["created"] == 0
    print("OK v1 migration, forced team isolation, immutable validators and idempotent revalidation")

    # Exercise a paired backup on a separate database and directory. Only
    # the restored service receives the extra scoring request.
    audit_before = request(owner, "audit")
    stop(server)
    restored = restore_pair()
    server = start("restored", restored)
    assert request(owner, "runs") == rows
    assert request(owner, "runs/" + small) == after
    assert request(owner, "audit") == audit_before
    assert request(owner, "storage")["committed_bytes"] == used
    assert request(other, "runs") == request(sibling, "runs") == []
    request(previous, "me", status=401)
    probe = {"model": "dbs/0.2.0-dev"}
    assert request(owner, schedule, "POST", probe)["created"]
    execute(control, "--database", "restored", "work", "--objects", restored)
    rescored = next(j for j in request(owner, "runs/" + small) if j["model"] == probe["model"])
    assert rescored["result"]["run_id"] == small
    stop(server)
    server = start()
    assert request(owner, "runs/" + small) == after
    assert request(owner, "audit") == audit_before
    print("OK paired database and object backup, isolated restore and independent rescoring")

    # Delete one rejected run. Re-uploading identical bytes gets a fresh seq.
    removal = "runs/" + invalid
    confirm = {"Confirm-Seq": seq[invalid]}
    for denied in (op["token"], reader["token"], key):
        request(denied, removal, "DELETE", status=403, **confirm)
    request(other, removal, "DELETE", status=404, **confirm)
    request(owner, removal, "DELETE", status=400)
    request(owner, removal, "DELETE", status=409, **{"Confirm-Seq": seq[large]})
    invalid_data = (root / "invalid").read_bytes()
    bad_path = next(p for p in objects.iterdir() if p.read_bytes() == invalid_data)
    bad_path.rename(unavailable)
    request(owner, removal, "DELETE", status=409, **confirm)
    assert request(owner, removal)[0]["error"]
    bad_path.symlink_to(unavailable)
    request(owner, removal, "DELETE", status=409, **confirm)
    bad_path.unlink()
    unavailable.rename(bad_path)
    assert request(owner, "storage")["committed_bytes"] == used
    assert request(owner, removal, "DELETE", **confirm)["released_bytes"] == len(invalid_data)
    assert not bad_path.exists()
    assert request(owner, "storage")["committed_bytes"] == used-len(invalid_data)
    request(owner, removal, status=404)
    request(owner, removal, "DELETE", status=404, **confirm)
    assert upload("invalid", key) == invalid
    execute(control, "work", "--objects", objects)
    request(owner, removal, "DELETE", status=409, **confirm)
    assert bad_path.read_bytes() == invalid_data

    # Roll back the final database transaction after the unlink. The intent
    # and charge survive restart. No worker or fresh upload may revive it.
    sql("""CREATE FUNCTION darc.fail_deletion() RETURNS trigger LANGUAGE plpgsql AS
        $$ BEGIN RAISE EXCEPTION 'test interruption'; END $$;
        CREATE TRIGGER fail_deletion BEFORE DELETE ON darc.jobs
        FOR EACH ROW EXECUTE FUNCTION darc.fail_deletion();""")
    request(owner, "runs/" + large, "DELETE", status=500, **{"Confirm-Seq": seq[large]})
    assert not saved.exists()
    sql("DROP TRIGGER fail_deletion ON darc.jobs; DROP FUNCTION darc.fail_deletion();")
    stop(server)
    server = start()
    assert request(owner, "storage")["committed_bytes"] == used
    assert next(r for r in request(owner, "runs") if r["run_id"] == large)["status"] == "deleting"
    assert snapshot_rows(request(owner, "history.html"))[large]["status"] == "deleting"
    request(owner, recovery, "POST", model, 404)
    request(key, path, status=409)
    assert request(owner, "revalidate", "POST")["created"] == 0
    assert request(owner, "runs/" + large, "DELETE", **{"Confirm-Seq": seq[large]})["released_bytes"] == len(data)
    assert request(owner, "storage")["committed_bytes"] == used-len(data)
    assert {r["run_id"] for r in request(owner, "runs")} == {small, invalid}
    print("OK owner-only final deletion, stale confirmations, interrupted unlink and quota release")

    request(owner, "principals/" + str(op["id"]), "DELETE")
    request(cancelled["token"], "enrol", "POST", {}, 401)
    request(op["token"], "runs", status=401)
    request(owner, "principals/" + str(issued["id"]), "DELETE")
    request(key, "uploads/" + "0"*64, status=401)
    sql(f"UPDATE darc.principals SET requests=120, window_start=now() WHERE id={reader['id']}")
    request(reader["token"], "runs", status=429)
    events = request(owner, "audit")
    recovered = [e for e in events if e["event"] == "owner.recovered"]
    assert len(recovered) == 1 and recovered[0]["actor"] is None
    assert recovered[0]["subject"] == str(me["id"])
    assert sum(e["event"] == "upload.cancelled" for e in events) == 2
    assert sum(e["event"] == "job.processed" for e in events) == 7
    assert sum(e["event"] == "job.rejected" for e in events) == 3
    for name in ("run.delete_requested", "run.deleted"):
        assert {e["subject"] for e in events if e["event"] == name and e["actor"] == me["id"]} == {
            f"{large}/{seq[large]}", f"{invalid}/{seq[invalid]}"}
    for route in ("audit", "principals"):
        page = request(owner, route)
        assert request(owner, route, **{"Before-Id": str(page[0]["id"])}) == page[1:]
        request(owner, route, status=400, **{"Before-Id": "zero"})
    visible = json.dumps(events + request(owner, "principals"))
    assert all(s not in visible for s in (key, ticket["token"], owner, previous, preview["confirm"]))
    assert key not in sql("SELECT secret_hash FROM darc.principals")
    print("OK audit, revocation and per-key limits")
finally:
    if server.poll() is None:
        stop(server)
