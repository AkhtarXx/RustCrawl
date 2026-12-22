"""Check the Rust NuQ diagnostic executable against a disposable FoundationDB."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import subprocess
import tempfile
import time
import uuid
from pathlib import Path

FDB = "foundationdb/foundationdb@sha256:ac1d17084ca3f245d963168b9fc9abe8b38c747dad6fbcb2ee7390b06353a35a"
ORIGINAL = "ghcr.io/firecrawl/firecrawl@sha256:2c4391853529d581af5f961d492353c755ba5b1d78b3aa994480cbb42c595f4f"
OWNER_NS = uuid.UUID("0f38e00e-d7ee-4b77-8a7a-a787a3537ca2")

def docker(*args, check=True, input_text=None):
    result = subprocess.run(["docker", *args], capture_output=True, text=True, input=input_text, timeout=30)
    if check and result.returncode:
        raise RuntimeError(result.stderr.strip() or result.stdout.strip())
    return result

def cli_binary(value):
    return "".join(r"\x" + f"{byte:02x}" for byte in value)

def tuple_text(*values):
    return b"".join(b"\x02" + v.encode().replace(b"\0", b"\0\xff") + b"\0" for v in values)

def normalize_owner(owner):
    return str(uuid.uuid5(OWNER_NS, owner))

def fnv1a(text):
    value = 0x811C9DC5
    for ch in text:
        value ^= ord(ch)
        value = (value * 0x01000193) & 0xFFFFFFFF
    return value

def time_bucket(job_id, buckets):
    return fnv1a(job_id) % buckets

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client", default="rustcrawl-nuq-diagnostics:local")
    parser.add_argument("--with-original", action="store_true",
                        help="use the pinned upstream image for cross-language queue checks")
    args = parser.parse_args()
    database = docker(
        "run", "--rm", "-d", "--platform", "linux/amd64", "--network", "none",
        "--entrypoint", "/bin/sh", FDB, "-ec",
        "printf 'disposable:test@127.0.0.1:4500\\n' >/var/fdb/fdb.cluster; "
        "exec fdbserver --cluster-file /var/fdb/fdb.cluster --listen-address "
        "127.0.0.1:4500 --public-address 127.0.0.1:4500 "
        "--datadir /var/fdb/data --logdir /var/fdb/logs",
    ).stdout.strip()
    try:
        for _ in range(6):
            config = docker("exec", database, "fdbcli", "--timeout", "8", "--exec",
                            "configure new single memory", check=False)
            if config.returncode == 0:
                break
            time.sleep(1)
        else:
            raise RuntimeError("failed to configure disposable FoundationDB")
        for _ in range(6):
            cfg = docker("exec", database, "fdbcli", "--timeout", "8", "--exec", "status json", check=False)
            if cfg.returncode == 0:
                status = json.loads(cfg.stdout)
                if status.get("client", {}).get("database_status", {}).get("available"):
                    break
            time.sleep(1)
        else:
            raise RuntimeError("isolated FoundationDB did not become ready")
        with tempfile.TemporaryDirectory() as tmp:
            cluster = Path(tmp) / "fdb.cluster"
            docker("cp", f"{database}:/var/fdb/fdb.cluster", str(cluster))
            def client(*cmd, check=True, input_text=None):
                return docker(
                    "run", "--rm", "-i", "--network", "container:" + database,
                    "--mount", f"type=bind,source={cluster},target=/run/fdb.cluster,readonly",
                    "-e", "FDB_CLUSTER_FILE=/run/fdb.cluster",
                    "-e", "NUQ_FDB_DIAGNOSTIC_TIMEOUT_MS=8000", args.client, *cmd,
                    check=check, input_text=input_text,
                )
            def run_json(cmd, payload=None, check=True):
                result = client(*cmd, check=check,
                                input_text=None if payload is None else json.dumps(payload))
                return json.loads(result.stdout)
            def qcfg(name, ready=1, buckets=1, pending=1, has_groups=False,
                     finished=None, external=False, lease_ms=None):
                cfg = {
                    "queue": name, "readyShards": ready, "buckets": buckets,
                    "teamPendingShards": pending, "hasGroups": has_groups,
                    "finishedQueue": finished, "storesResultsExternally": external,
                }
                if lease_ms is not None:
                    cfg["leaseMs"] = lease_ms
                return cfg
            def job(job_id, owner, priority=0, data=None, group=None, **options):
                opts = {"ownerId": owner, "priority": priority}
                if group is not None:
                    opts["groupId"] = group
                opts.update(options)
                return {"id": job_id, "data": data if data is not None else {}, "options": opts}
            def add_jobs(cfg, jobs, team_limit, cap=100, key=None):
                return run_json(["add-jobs"], {
                    "queue": cfg,
                    "gate": {"teamLimit": team_limit, "queueCap": cap, "key": key},
                    "jobs": jobs,
                })
            def claim_job(cfg, lock, shard=None):
                payload = {"queue": cfg, "lock": lock}
                if shard is not None:
                    payload["shard"] = shard
                return run_json(["claim-job"], payload)
            def finish_job(cfg, job_id, lock, status, value):
                return run_json(["finish-job", job_id, status], {
                    "queue": cfg, "token": lock, "value": value,
                })["finished"]
            def get_job(queue, job_id):
                return json.loads(client("get-job", queue, job_id).stdout)
            def remove_job(cfg, job_id):
                return run_json(["remove-job", job_id], {"queue": cfg})["removed"]
            def sweep_queue(cfg, now=None):
                cmd = ["sweep-queue"] + ([str(now)] if now is not None else [])
                return run_json(cmd, {"queue": cfg})
            def slot_acquire(cfg, team, holder, ttl, limit=None):
                return run_json(["slot-acquire"], {
                    "queue": cfg, "team": team, "holder": holder,
                    "ttlMs": ttl, "limit": limit,
                })["acquired"]
            def slot_release(cfg, team, holder):
                return run_json(["slot-release"], {
                    "queue": cfg, "team": team, "holder": holder,
                })["released"]
            def sweep_slots(cfg):
                return run_json(["sweep-slots"], {"queue": cfg})["released"]
            def team_active(queue, owner):
                return run_json(["team-active", queue, owner])["active"]
            def team_pending(queue, owner):
                return run_json(["team-pending", queue, owner])["pending"]
            def group_stats(queue, group):
                return json.loads(client("group-stats", queue, group).stdout)
            def inspect_group(queue, group):
                return json.loads(client("inspect-group", queue, group).stdout)

            assert json.loads(client("health").stdout)["readVersion"] > 0
            assert run_json(["health-check", "2000"])["ok"] is True
            queue = "diagnostic-" + uuid.uuid4().hex
            metadata_key = cli_binary(tuple_text("nuq", queue, "j", "fixture", "m"))
            status_key = cli_binary(tuple_text("nuq", queue, "j", "fixture", "s"))
            metadata = cli_binary(b'{"c":123,"p":2,"o":"test-owner","f":0,"dc":1}')
            status = cli_binary(b'{"s":"completed","st":0,"fa":456}')
            assert json.loads(client("inspect-job", queue, "fixture").stdout) is None
            docker("exec", database, "fdbcli", "--timeout", "3", "--exec",
                   f"writemode on; set {metadata_key} {metadata}")
            incomplete = client("inspect-job", queue, "fixture", check=False)
            assert incomplete.returncode != 0 and "IncompleteJob" in incomplete.stderr
            docker("exec", database, "fdbcli", "--timeout", "3", "--exec",
                   f"writemode on; set {status_key} {status}")
            record = json.loads(client("inspect-job", queue, "fixture").stdout)
            assert record == {"status": "completed", "createdAtMs": 123, "priority": 2,
                              "finishedAtMs": 456, "payloadChunks": 1}, record
            offline = Path(tmp) / "offline.cluster"
            offline.write_text("isolated:test@127.0.0.1:1\n", encoding="ascii")
            started = time.monotonic()
            unreachable = docker(
                "run", "--rm", "--network", "none",
                "--mount", f"type=bind,source={offline},target=/run/offline.cluster,readonly",
                "-e", "FDB_CLUSTER_FILE=/run/offline.cluster", args.client, "health",
                check=False,
            )
            assert unreachable.returncode != 0 and time.monotonic() - started < 10
            started = time.monotonic()
            offline_check = docker(
                "run", "--rm", "--network", "none",
                "--mount", f"type=bind,source={offline},target=/run/offline.cluster,readonly",
                "-e", "FDB_CLUSTER_FILE=/run/offline.cluster", args.client, "health-check", "1000",
                check=False,
            )
            assert offline_check.returncode == 0
            assert json.loads(offline_check.stdout)["ok"] is False
            assert time.monotonic() - started < 10
            # Interrupt connectivity by pausing the database container, then
            # restore and verify readiness recovers.
            docker("pause", database)
            try:
                started = time.monotonic()
                paused = client("health-check", "1000", check=False)
                assert paused.returncode == 0 and json.loads(paused.stdout)["ok"] is False, paused
                assert time.monotonic() - started < 10
            finally:
                docker("unpause", database)
            for _ in range(20):
                recovered = client("health-check", "2000", check=False)
                if recovered.returncode == 0 and recovered.stdout.strip() and json.loads(recovered.stdout)["ok"]:
                    break
                time.sleep(1)
            else:
                raise AssertionError("readiness did not recover after unpausing FoundationDB")
            print("FoundationDB readiness: offline failure, paused interruption and recovery: 4/4 live checks")

            # The test uses one bucket. FoundationDB tuple integers encode
            # zero as 0x14 and positive values as length-tagged big endian.
            def lease_key(expiry):
                size = (expiry.bit_length() + 7) // 8
                return cli_binary(tuple_text("nuq", queue, "lease") + bytes([20, 20 + size])
                                  + expiry.to_bytes(size, "big") + tuple_text("fixture"))

            def mutate(*operations):
                docker("exec", database, "fdbcli", "--timeout", "5", "--exec",
                       "writemode on; " + "; ".join(operations))

            def set_record(key, record):
                return f"set {key} {cli_binary(json.dumps(record).encode())}"

            def renew(token):
                return json.loads(client("renew-lease", queue, "fixture", "1", "120000",
                                         input_text=token + "\n").stdout)["renewed"]

            def requeue(expiry):
                return json.loads(client("requeue-expired-standalone", queue, "fixture",
                                         "1", str(expiry), "1").stdout)["requeued"]

            now = int(time.time() * 1000)
            old = now + 90_000
            status = {"s": "active", "l": "owner", "e": old, "st": 0, "extra": "preserve"}
            mutate(set_record(status_key, status), set_record(lease_key(old), {"l": "other"}))
            assert renew("owner") is False
            mutate(set_record(lease_key(old), {"l": "owner"}))
            assert renew("other") is False
            assert renew("owner") is True
            cli = docker("exec", database, "fdbcli", "--timeout", "5", "--exec",
                         f"get {lease_key(old)}; get {status_key}").stdout
            assert "not found" in cli.lower() and "preserve" in cli
            expired = now - 60_000
            mutate(set_record(status_key, {**status, "e": expired}),
                   set_record(lease_key(expired), {"l": "owner"}))
            assert renew("owner") is False
            assert requeue(now + 300_000) is False
            mutate(set_record(status_key, {**status, "e": expired, "st": 9}))
            assert requeue(expired) is False
            job_meta = {"c": 123, "p": 2, "o": "test-owner", "f": 0, "dc": 1}
            mutate(set_record(status_key, {**status, "e": expired}),
                   set_record(metadata_key, {**job_meta, "g": "group"}))
            assert requeue(expired) is False
            mutate(set_record(metadata_key, job_meta))
            with ThreadPoolExecutor(max_workers=2) as pool:
                assert sorted(pool.map(requeue, [expired, expired])) == [False, True]
            assert json.loads(client("inspect-job", queue, "fixture").stdout)["status"] == "queued"
            count_key = cli_binary(tuple_text("nuq", queue, "rn") + b"\x14")
            ready_prefix = tuple_text("nuq", queue, "r") + b"\x14" + tuple_text("q") + b"\x15\x02"
            cli = docker("exec", database, "fdbcli", "--timeout", "5", "--exec",
                         f"get {count_key}; get {lease_key(expired)}; "
                         f"getrange {cli_binary(ready_prefix)} {cli_binary(ready_prefix + bytes([255]))}"
                         ).stdout
            assert cli.count('"i":"fixture"') == 1 and "not found" in cli.lower(), cli
            assert r"\x01\x00\x00\x00\x00\x00\x00\x00" in cli, cli
            def claim(token, check=True):
                return client("claim-standalone", queue, "0", "1", "1", "90000",
                              check=check, input_text=token + "\n")

            incomplete = claim("incomplete", check=False)
            assert incomplete.returncode != 0 and "incomplete" in incomplete.stderr.lower()
            data_key = cli_binary(tuple_text("nuq", queue, "j", "fixture", "d") + b"\x14")
            mutate(set_record(data_key, {"url": "https://fixture.invalid/"}))
            tokens = ("worker-a", "worker-b")
            with ThreadPoolExecutor(max_workers=2) as pool:
                claims = [json.loads(result.stdout) for result in pool.map(claim, tokens)]
            winners = [(token, result) for token, result in zip(tokens, claims) if result]
            assert len(winners) == 1 and winners[0][1]["id"] == "fixture", claims
            winner, result = winners[0]
            lease = docker("exec", database, "fdbcli", "--timeout", "5", "--exec",
                           f"get {lease_key(result['leaseExpiresAtMs'])}; get {count_key}").stdout
            assert f'"l":"{winner}"' in lease and r"`\x00\x00\x00\x00\x00\x00\x00\x00'" in lease, lease
            assert renew(winner) is True
            def finish(token, status, value, check=True):
                return client("finish-standalone", queue, "fixture", "1", status,
                              input_text=json.dumps({"token": token, "value": value}), check=check)

            def finished(token, status, value):
                return json.loads(finish(token, status, value).stdout)["finished"]

            assert not finished("invalid", "completed", {"result": 6})
            mutate(set_record(metadata_key, {**job_meta, "f": 1}))
            assert finish(winner, "completed", {"result": 7}, check=False).returncode != 0
            mutate(set_record(metadata_key, job_meta))
            assert finished(winner, "completed", {"result": 8})
            assert finished(winner, "completed", {"result": 9})
            assert not finished(winner, "failed", "late")
            return_key = cli_binary(tuple_text("nuq", queue, "j", "fixture", "r") + b"\x14")
            cli = docker("exec", database, "fdbcli", "--timeout", "5", "--exec",
                         f"get {return_key}; get {status_key}").stdout
            assert '{"result":8}' in cli and '"s":"completed"' in cli, cli
            current = int(time.time() * 1000) + 90_000
            mutate(set_record(metadata_key, {**job_meta, "f": 8}),
                   set_record(status_key, {**status, "e": current}),
                   set_record(lease_key(current), {"l": "owner"}), f"clear {return_key}")
            assert finished("owner", "failed", "fixture failure")
            failed_key = cli_binary(tuple_text("nuq", queue, "j", "fixture", "f"))
            cli = docker("exec", database, "fdbcli", "--timeout", "5", "--exec",
                         f"get {lease_key(current)}; get {data_key}; get {failed_key}").stdout
            assert cli.count("not found") == 2 and "fixture failure" in cli, cli
            def enqueue(priority):
                request = {"owner": "test-owner", "priority": priority, "zeroDataRetention": True,
                           "payload": {"fixture": "x" * 100_000}}
                result = client("enqueue-standalone", queue, "rust-producer", "1",
                                input_text=json.dumps(request))
                return json.loads(result.stdout)["inserted"]

            # Concurrent submissions for one id use the metadata/status
            # conflicts to avoid duplicate ready records.
            with ThreadPoolExecutor(max_workers=2) as pool:
                assert sorted(pool.map(enqueue, [0, 0])) == [False, True]
            pending = json.loads(client("inspect-job", queue, "rust-producer").stdout)
            assert pending["status"] == "queued" and pending["payloadChunks"] == 2, pending
            consumed = json.loads(claim("producer-consumer").stdout)
            assert consumed["id"] == "rust-producer", consumed
            finalized = client("finish-standalone", queue, "rust-producer", "1", "completed",
                               input_text=json.dumps({"token": "producer-consumer",
                                                      "value": {"privateResult": 9}}))
            assert json.loads(finalized.stdout)["finished"]
            def producer_key(field, chunk):
                return cli_binary(tuple_text("nuq", queue, "j", "rust-producer", field) + chunk)

            keys = [producer_key("d", b"\x14"), producer_key("d", b"\x15\x01"),
                    producer_key("r", b"\x14")]
            cli = docker("exec", database, "fdbcli", "--timeout", "5", "--exec",
                         "; ".join(f"get {key}" for key in keys)).stdout
            assert cli.count("not found") == len(keys), cli
            print("FoundationDB diagnostics and standalone lifecycle: 32/32 live checks")

            def create_group(namespace, group, ttl, owner_name="test-owner", **extra):
                payload = {"owner": owner_name, "ttlMs": ttl, "maxConcurrency": 3}
                payload.update(extra)
                result = client("create-group", namespace, group, input_text=json.dumps(payload))
                return json.loads(result.stdout)

            def read_group(namespace, group):
                return json.loads(client("inspect-group", namespace, group).stdout)

            def cancel_group(namespace, group):
                return json.loads(client("cancel-group", namespace, group).stdout)["cancelled"]

            assert read_group(queue, "missing") is None
            assert not cancel_group(queue, "missing")
            with ThreadPoolExecutor(max_workers=2) as pool:
                groups = list(pool.map(lambda ttl: create_group(queue, "group", ttl), [2000, 4000]))
            assert groups[0] == groups[1] and groups[0]["s"] == "active", groups
            assert read_group(queue, "group") == groups[0]
            with ThreadPoolExecutor(max_workers=2) as pool:
                results = list(pool.map(lambda _: cancel_group(queue, "group"), range(2)))
            assert sorted(results) == [False, True], results
            assert read_group(queue, "group") == {**groups[0], "s": "cancelled"}
            print("FoundationDB group creation, reads and cancellation markers: 6/6 live checks")

            # === Ops: admission, lowering limits, key gate, conflicts ==========
            ops_q = "ops-" + uuid.uuid4().hex
            ops_cfg = qcfg(ops_q, ready=1, buckets=1, pending=1)
            owner = "team-owner"
            added = add_jobs(ops_cfg, [
                job("j1", owner, 1, {"marker": "one"}),
                job("j2", owner, 2, {"marker": "two"}),
            ], 1, 10)
            assert [entry["status"] for entry in added] == ["queued", "backlog"], added
            assert added[1]["backlogLimit"] == 1
            assert team_active(ops_q, owner) == 1
            assert team_pending(ops_q, owner) == 1
            j2_view = get_job(ops_q, "j2")
            assert j2_view["status"] == "backlog" and j2_view["data"] == {"marker": "two"}
            assert j2_view["ownerId"] == normalize_owner(owner)
            with ThreadPoolExecutor(max_workers=2) as pool:
                claims = list(pool.map(lambda lock: claim_job(ops_cfg, lock), ["wA", "wB"]))
            winners = [(lock, entry) for lock, entry in zip(["wA", "wB"], claims) if entry]
            assert len(winners) == 1 and winners[0][1]["id"] == "j1", claims
            winner_lock = winners[0][0]
            lowered = add_jobs(ops_cfg, [job("j3", owner, 0, {"marker": "three"})], 0, 10)
            assert lowered[0]["status"] == "backlog" and lowered[0]["backlogLimit"] == 0
            assert finish_job(ops_cfg, "j1", winner_lock, "completed", {"value": "j1-result"})
            assert team_active(ops_q, owner) == 0
            assert team_pending(ops_q, owner) == 2
            j1_view = get_job(ops_q, "j1")
            assert j1_view["status"] == "completed" and j1_view["returnvalue"] == {"value": "j1-result"}
            raised = add_jobs(ops_cfg, [job("j4", owner, 0, {"marker": "four"})], 1, 10)
            assert raised[0]["status"] == "queued"
            assert team_active(ops_q, owner) == 1
            # Finishing j4 hands the slot to j3 (lower priority number first),
            # not j2 (priority 2).
            claimed_j4 = claim_job(ops_cfg, "wj4", 0)
            assert claimed_j4 and claimed_j4["id"] == "j4"
            assert finish_job(ops_cfg, "j4", "wj4", "completed", None)
            assert get_job(ops_q, "j3")["status"] == "queued"
            assert get_job(ops_q, "j2")["status"] == "backlog"
            assert team_active(ops_q, owner) == 1 and team_pending(ops_q, owner) == 1
            assert claim_job(ops_cfg, "wj3", 0)["id"] == "j3"
            assert finish_job(ops_cfg, "j3", "wj3", "completed", None)
            assert get_job(ops_q, "j2")["status"] == "queued"
            assert claim_job(ops_cfg, "wj2", 0)["id"] == "j2"
            assert finish_job(ops_cfg, "j2", "wj2", "failed", "j2 failed")
            assert team_active(ops_q, owner) == 0 and team_pending(ops_q, owner) == 0
            assert get_job(ops_q, "j2")["failedReason"] == "j2 failed"

            # Concurrent finalization conflicts retry and stay idempotent.
            added = add_jobs(ops_cfg, [job("c1", owner, 0, {"marker": "conflict"})], 1, 100)
            assert added[0]["status"] == "queued"
            assert claim_job(ops_cfg, "wc1", 0)["id"] == "c1"
            with ThreadPoolExecutor(max_workers=2) as pool:
                results = list(pool.map(
                    lambda value: finish_job(ops_cfg, "c1", "wc1", "completed", {"v": value}),
                    [1, 2],
                ))
            assert results == [True, True], results
            final = get_job(ops_q, "c1")
            assert final["status"] == "completed" and final["returnvalue"] in ({"v": 1}, {"v": 2}), final
            assert team_active(ops_q, owner) == 0

            # Key gate: second job waits in the key queue and inherits the slot.
            added = add_jobs(ops_cfg, [
                job("k1", owner, 0, {"marker": "k1"}),
                job("k2", owner, 0, {"marker": "k2"}),
            ], 5, 100, key={"id": "key-A", "limit": 1})
            assert [entry["status"] for entry in added] == ["queued", "backlog"], added
            assert added[1]["backlogLimit"] == 1
            assert team_active(ops_q, owner) == 1 and team_pending(ops_q, owner) == 1
            assert claim_job(ops_cfg, "wk1", 0)["id"] == "k1"
            assert finish_job(ops_cfg, "k1", "wk1", "completed", None)
            assert get_job(ops_q, "k2")["status"] == "queued"
            assert team_active(ops_q, owner) == 1 and team_pending(ops_q, owner) == 0
            assert claim_job(ops_cfg, "wk2", 0)["id"] == "k2"
            assert finish_job(ops_cfg, "k2", "wk2", "completed", None)
            assert team_active(ops_q, owner) == 0
            print("FoundationDB ops admission, lowering limits, key gate and conflict retry: 12/12 live checks")

            # External result storage skips inline results and sheds input data.
            ext_q = "ext-" + uuid.uuid4().hex
            ext_cfg = qcfg(ext_q, ready=1, buckets=1, pending=1, external=True)
            added = add_jobs(ext_cfg, [job("e1", owner, 0, {"url": "https://ext.invalid"})], 1, 10)
            assert added[0]["status"] == "queued"
            assert claim_job(ext_cfg, "we1", 0)["id"] == "e1"
            assert finish_job(ext_cfg, "e1", "we1", "completed", {"private": 1})
            ext_view = get_job(ext_q, "e1")
            assert ext_view["status"] == "completed", ext_view
            assert ext_view["returnvalue"] is None and ext_view["data"] is None, ext_view
            assert team_active(ext_q, owner) == 0
            print("FoundationDB external result handling: 3/3 live checks")

            # === Groups, grouped jobs, terminal accounting and completion =====
            grp_q = "grp-" + uuid.uuid4().hex
            fin_q = grp_q + "-finished"
            grp_cfg = qcfg(grp_q, ready=2, buckets=1, pending=2, has_groups=True, finished=fin_q)
            fin_cfg = qcfg(fin_q, ready=2, buckets=1, pending=1)
            assert create_group(grp_q, "g1", 60000, owner, maxConcurrency=1)["s"] == "active"
            assert create_group(grp_q, "g2", 60000, owner, maxConcurrency=5)["s"] == "active"
            listed = json.loads(client("list-groups", grp_q, owner).stdout)
            assert {entry["id"] for entry in listed} == {"g1", "g2"}, listed
            assert all(entry["ownerId"] == normalize_owner(owner) for entry in listed)
            data = {"mode": "single_urls", "url": "https://group.invalid"}
            added = add_jobs(grp_cfg, [
                job("a1", owner, 0, data, "g1"),
                job("a2", owner, 0, data, "g1"),
                job("a3", owner, 0, data, "g1"),
                job("b1", owner, 0, data, "g2"),
            ], 10, 100)
            assert {entry["id"]: entry["status"] for entry in added} == {
                "a1": "queued", "a2": "backlog", "a3": "backlog", "b1": "queued",
            }, added
            assert group_stats(grp_q, "g1") == {
                "queued": 1, "active": 0, "completed": 0, "failed": 0, "backlog": 2,
            }, group_stats(grp_q, "g1")
            claimed = claim_job(grp_cfg, "wa1", time_bucket("a1", 2))
            assert claimed and claimed["id"] == "a1", claimed
            assert claimed["data"] == data
            assert group_stats(grp_q, "g1")["active"] == 1
            any_job = json.loads(client("group-any-job", grp_q, "g1", owner).stdout)
            assert any_job and any_job["groupId"] == "g1", any_job
            assert json.loads(client("group-any-job", grp_q, "g1", "other-owner").stdout) is None
            assert claim_job(grp_cfg, "wb1", time_bucket("b1", 2))["id"] == "b1"
            assert finish_job(grp_cfg, "b1", "wb1", "completed", {"b": 1})
            assert group_stats(grp_q, "g2")["completed"] == 1
            assert inspect_group(grp_q, "g2")["s"] == "completed"
            assert finish_job(grp_cfg, "a1", "wa1", "completed", {"result": "a1"})
            assert get_job(grp_q, "a2")["status"] == "queued"
            assert get_job(grp_q, "a3")["status"] == "backlog"
            assert group_stats(grp_q, "g1") == {
                "queued": 1, "active": 0, "completed": 1, "failed": 0, "backlog": 1,
            }, group_stats(grp_q, "g1")
            assert claim_job(grp_cfg, "wa2", time_bucket("a2", 2))["id"] == "a2"
            assert finish_job(grp_cfg, "a2", "wa2", "failed", "a2 failed")
            assert get_job(grp_q, "a3")["status"] == "queued"
            assert group_stats(grp_q, "g1") == {
                "queued": 1, "active": 0, "completed": 1, "failed": 1, "backlog": 0,
            }, group_stats(grp_q, "g1")
            assert claim_job(grp_cfg, "wa3", time_bucket("a3", 2))["id"] == "a3"
            assert finish_job(grp_cfg, "a3", "wa3", "completed", {"result": "a3"})
            g1 = inspect_group(grp_q, "g1")
            assert g1["s"] == "completed" and "x" in g1, g1
            assert group_stats(grp_q, "g1")["completed"] == 2
            assert json.loads(client("list-groups", grp_q, owner).stdout) == []
            completed = json.loads(client("group-jobs", grp_q, "g1", "completed").stdout)
            assert [entry["id"] for entry in completed] == ["a1", "a3"], completed
            assert [entry["id"] for entry in json.loads(
                client("group-jobs", grp_q, "g1", "completed", "1", "1").stdout)] == ["a3"]
            failed = json.loads(client("group-jobs", grp_q, "g1", "failed").stdout)
            assert [entry["id"] for entry in failed] == ["a2"], failed
            assert failed[0]["failedReason"] == "a2 failed"
            # g2 and g1 each emitted a finished job into the finished queue.
            finished_jobs = []
            for lock in ("wf1", "wf2"):
                claimed = claim_job(fin_cfg, lock)
                assert claimed and claimed["data"] == {} and claimed["groupId"] in ("g1", "g2"), claimed
                assert finish_job(fin_cfg, claimed["id"], lock, "completed", None)
                finished_jobs.append(claimed["groupId"])
            assert sorted(finished_jobs) == ["g1", "g2"], finished_jobs
            assert claim_job(fin_cfg, "wf-empty") is None

            # Cancellation with pending children + sweeper cleanup + remove.
            assert create_group(grp_q, "g3", 5000, owner, maxConcurrency=1)["s"] == "active"
            added = add_jobs(grp_cfg, [
                job("x1", owner, 0, data, "g3"),
                job("x2", owner, 0, data, "g3"),
                job("x3", owner, 0, data, "g3"),
            ], 1, 100)
            assert [entry["status"] for entry in added] == ["queued", "backlog", "backlog"], added
            assert team_pending(grp_q, owner) == 2
            assert cancel_group(grp_q, "g3")
            assert json.loads(client("list-groups", grp_q, owner).stdout) == []
            stats = sweep_queue(grp_cfg)
            assert stats["groupCancelTasks"] == 1, stats
            assert get_job(grp_q, "x2") is None and get_job(grp_q, "x3") is None
            assert get_job(grp_q, "x1")["status"] == "queued"
            assert group_stats(grp_q, "g3") == {
                "queued": 1, "active": 0, "completed": 0, "failed": 0, "backlog": 0,
            }, group_stats(grp_q, "g3")
            assert team_pending(grp_q, owner) == 0
            assert remove_job(grp_cfg, "x1")
            assert get_job(grp_q, "x1") is None
            assert team_active(grp_q, owner) == 0
            assert group_stats(grp_q, "g3")["queued"] == 0
            stats = sweep_queue(grp_cfg)
            assert stats["groupFinishTasks"] == 1, stats
            assert inspect_group(grp_q, "g3")["s"] == "completed"
            claimed = claim_job(fin_cfg, "wf3")
            assert claimed and claimed["groupId"] == "g3" and claimed["data"] == {}, claimed
            assert finish_job(fin_cfg, claimed["id"], "wf3", "completed", None)
            print("FoundationDB grouped enqueue, claims, counters, completion and cancel sweep: 20/20 live checks")

            # === Sweeper: delayed, leases, max stalls, backlog and retention ===
            sw_q = "sw-" + uuid.uuid4().hex
            sw_fin = sw_q + "-finished"
            sw_cfg = qcfg(sw_q, ready=1, buckets=1, pending=1, has_groups=True,
                          finished=sw_fin, lease_ms=1000)
            sw_fin_cfg = qcfg(sw_fin, ready=1, buckets=1, pending=1)
            assert create_group(sw_q, "dg", 120000, owner, maxConcurrency=1, delaySeconds=1)["s"] == "active"
            data = {"mode": "single_urls", "url": "https://delay.invalid"}
            added = add_jobs(sw_cfg, [
                job("d1", owner, 0, data, "dg"),
                job("d2", owner, 0, data, "dg"),
            ], 5, 100)
            assert [entry["status"] for entry in added] == ["queued", "backlog"], added
            assert claim_job(sw_cfg, "wd1", 0)["id"] == "d1"
            assert finish_job(sw_cfg, "d1", "wd1", "completed", None)
            d2_view = get_job(sw_q, "d2")
            assert d2_view["status"] == "backlog", d2_view
            assert group_stats(sw_q, "dg") == {
                "queued": 0, "active": 0, "completed": 1, "failed": 0, "backlog": 1,
            }, group_stats(sw_q, "dg")
            future = int(time.time() * 1000) + 5000
            stats = sweep_queue(sw_cfg, future)
            assert stats["delayedPromoted"] == 1, stats
            assert get_job(sw_q, "d2")["status"] == "queued"
            assert group_stats(sw_q, "dg")["queued"] == 1
            assert claim_job(sw_cfg, "wd2", 0)["id"] == "d2"
            assert finish_job(sw_cfg, "d2", "wd2", "completed", None)
            assert inspect_group(sw_q, "dg")["s"] == "completed"
            dg_finished = claim_job(sw_fin_cfg, "wdf")
            assert dg_finished and dg_finished["groupId"] == "dg"
            assert finish_job(sw_fin_cfg, dg_finished["id"], "wdf", "completed", None)

            added = add_jobs(sw_cfg, [job("stall", owner, 0, {"url": "https://stall.invalid"})], 5, 100)
            assert added[0]["status"] == "queued"
            first_claim = claim_job(sw_cfg, "ws1", 0)
            assert first_claim and first_claim["id"] == "stall"
            stats = sweep_queue(sw_cfg, first_claim["leaseExpiresAtMs"] + 1000)
            assert stats["leasesRequeued"] == 1, stats
            assert get_job(sw_q, "stall")["status"] == "queued"
            second_claim = claim_job(sw_cfg, "ws2", 0)
            assert second_claim and second_claim["id"] == "stall"
            stall_status_key = cli_binary(tuple_text("nuq", sw_q, "j", "stall", "s"))
            mutate(set_record(stall_status_key, {
                "s": "active", "l": "ws2", "e": second_claim["leaseExpiresAtMs"], "st": 9,
            }))
            stats_failed = sweep_queue(sw_cfg, second_claim["leaseExpiresAtMs"] + 1000)
            assert stats_failed["leasesFailed"] == 1, stats_failed
            stalled = get_job(sw_q, "stall")
            assert stalled["status"] == "failed", stalled
            assert stalled["failedReason"] == "Job stalled too many times", stalled
            assert team_active(sw_q, owner) == 0
            # The group TTL (120s) is far enough ahead that only this sweep
            # expires it, independent of Docker invocation latency.
            stats_group = sweep_queue(sw_cfg, second_claim["leaseExpiresAtMs"] + 1000 + 130_000)
            assert stats_group["groupExpiryRecords"] == 1, stats_group
            assert inspect_group(sw_q, "dg") is None
            stats = sweep_queue(sw_cfg, second_claim["leaseExpiresAtMs"] + 1000 + 21_600_000 + 5000)
            assert stats["jobExpiryRecords"] == 1, stats
            assert get_job(sw_q, "stall") is None

            # Backlog timeout drops a pending job without touching the holder.
            timeout_at = int(time.time() * 1000) + 50
            added = add_jobs(sw_cfg, [
                job("hold", owner, 0, {"url": "https://hold.invalid"}),
                job("bt", owner, 0, {"url": "https://bt.invalid"}, timesOutAtMs=timeout_at),
            ], 1, 100)
            assert [entry["status"] for entry in added] == ["queued", "backlog"], added
            assert team_pending(sw_q, owner) == 1
            stats = sweep_queue(sw_cfg, timeout_at + 1000)
            assert stats["backlogTimeouts"] == 1, stats
            assert get_job(sw_q, "bt") is None
            assert team_pending(sw_q, owner) == 0
            assert get_job(sw_q, "hold")["status"] == "queued"
            assert claim_job(sw_cfg, "whold", 0)["id"] == "hold"
            assert finish_job(sw_cfg, "hold", "whold", "completed", None)
            assert team_active(sw_q, owner) == 0
            # Singleton sweeper lock rejects another sweeper until its TTL.
            assert run_json(["try-sweep-lock", sw_q, "sweeper-a"])["acquired"] is True
            assert run_json(["try-sweep-lock", sw_q, "sweeper-b"])["acquired"] is False
            assert run_json(["try-sweep-lock", sw_q, "sweeper-a"])["acquired"] is True
            print("FoundationDB sweeper leases, max stalls, delayed, backlog and retention: 16/16 live checks")

            # === External slots and promotion ==================================
            slot_q = "slot-" + uuid.uuid4().hex
            slot_cfg = qcfg(slot_q, ready=1, buckets=1, pending=1)
            assert slot_acquire(slot_cfg, owner, "browser-1", 60000, 1) is True
            assert team_active(slot_q, owner) == 1
            assert slot_acquire(slot_cfg, owner, "browser-2", 60000, 1) is False
            assert slot_acquire(slot_cfg, owner, "browser-1", 60000, 1) is True
            assert team_active(slot_q, owner) == 1
            added = add_jobs(slot_cfg, [
                job("slotjob1", owner, 0, {"marker": "slot1"}),
                job("slotjob2", owner, 0, {"marker": "slot2"}),
            ], 1, 10)
            assert [entry["status"] for entry in added] == ["backlog", "backlog"], added
            assert team_pending(slot_q, owner) == 2
            assert slot_release(slot_cfg, owner, "browser-1") is True
            assert team_active(slot_q, owner) == 1 and team_pending(slot_q, owner) == 1
            assert get_job(slot_q, "slotjob1")["status"] == "queued"
            assert get_job(slot_q, "slotjob2")["status"] == "backlog"
            assert claim_job(slot_cfg, "wslot1", 0)["id"] == "slotjob1"
            assert finish_job(slot_cfg, "slotjob1", "wslot1", "completed", None)
            assert get_job(slot_q, "slotjob2")["status"] == "queued"
            assert team_active(slot_q, owner) == 1 and team_pending(slot_q, owner) == 0
            assert claim_job(slot_cfg, "wslot2", 0)["id"] == "slotjob2"
            assert finish_job(slot_cfg, "slotjob2", "wslot2", "completed", None)
            assert team_active(slot_q, owner) == 0

            # Expired external slot sweeps and promotes a pending job.
            assert slot_acquire(slot_cfg, owner, "browser-3", 1, 1) is True
            added = add_jobs(slot_cfg, [job("slotjob3", owner, 0, {"marker": "slot3"})], 1, 10)
            assert added[0]["status"] == "backlog"
            time.sleep(0.05)
            assert sweep_slots(slot_cfg) == 1
            assert team_active(slot_q, owner) == 1 and team_pending(slot_q, owner) == 0
            assert get_job(slot_q, "slotjob3")["status"] == "queued"
            assert claim_job(slot_cfg, "wslot3", 0)["id"] == "slotjob3"
            assert finish_job(slot_cfg, "slotjob3", "wslot3", "completed", None)
            assert team_active(slot_q, owner) == 0

            # Concurrent renew during sweep keeps the slot alive.
            assert slot_acquire(slot_cfg, owner, "browser-4", 50, 1) is True
            time.sleep(0.08)
            with ThreadPoolExecutor(max_workers=2) as pool:
                sweep_future = pool.submit(sweep_slots, slot_cfg)
                renew_future = pool.submit(slot_acquire, slot_cfg, owner, "browser-4", 60000, 1)
                released = sweep_future.result()
                renewed = renew_future.result()
            assert renewed is True and released in (0, 1), (released, renewed)
            assert team_active(slot_q, owner) == 1
            assert slot_acquire(slot_cfg, owner, "browser-5", 60000, 1) is False
            assert slot_release(slot_cfg, owner, "browser-4") is True
            assert team_active(slot_q, owner) == 0
            print("FoundationDB external slots acquire, renew, expiry sweep and pending promotion: 10/10 live checks")

            if args.with_original:
                ns = queue + "-original"
                script = Path(__file__).with_name("probe_nuq_fdb_original.cjs").read_text(encoding="utf-8")

                def original(action):
                    probe = docker(
                        "run", "--rm", "-i", "--network", "container:" + database,
                        "--mount", f"type=bind,source={cluster},target=/run/fdb.cluster,readonly",
                        "-e", "FDB_CLUSTER_FILE=/run/fdb.cluster",
                        "-e", "NUQ_FDB_READY_SHARDS=4", "-e", "NUQ_FDB_TIME_BUCKETS=1",
                        "--entrypoint", "node", ORIGINAL, "-", action, ns, input_text=script,
                    )
                    assert json.loads(probe.stdout.splitlines()[-1]) == {"passed": action}

                original("produce")
                original_view = get_job(ns, "original-producer")
                assert original_view["status"] == "queued", original_view
                assert original_view["data"] == {"marker": "upstream payload"}, original_view
                assert original_view["priority"] == 2
                assert original_view["ownerId"] == normalize_owner("test-owner")
                assert original_view["payloadChunks"] == 1
                for shard in range(4):
                    result = client("claim-standalone", ns, str(shard), "4", "1", "90000",
                                    input_text="rust-consumer\n")
                    claimed = json.loads(result.stdout)
                    if claimed is not None:
                        break
                assert claimed is not None and claimed["id"] == "original-producer", claimed
                closed = client("finish-standalone", ns, "original-producer", "1", "completed",
                                input_text=json.dumps({"token": "rust-consumer",
                                                       "value": {"marker": "rust result"}}))
                assert json.loads(closed.stdout)["finished"]
                original("read-rust-result")
                rust_view = get_job(ns, "original-producer")
                assert rust_view["status"] == "completed"
                assert rust_view["returnvalue"] == {"marker": "rust result"}
                assert rust_view["data"] == {"marker": "upstream payload"}
                created = client("enqueue-standalone", ns, "rust-for-original", "4",
                                 input_text=json.dumps({"owner": "tester", "priority": 2,
                                                        "payload": {"marker": "rust payload"}}))
                assert json.loads(created.stdout)["inserted"]
                original("consume")
                status = client("inspect-job", ns, "rust-for-original")
                assert json.loads(status.stdout)["status"] == "completed"
                consumed_view = get_job(ns, "rust-for-original")
                assert consumed_view["returnvalue"] == {"marker": "upstream result"}
                assert consumed_view["data"] == {"marker": "rust payload"}
                print("Pinned Firecrawl and Rust standalone queue interoperability: 2/2 directions")
                assert create_group(ns, "rust-group", 2000)["s"] == "active"
                original("groups")
                assert read_group(ns, "rust-group")["s"] == "cancelled"
                imported = read_group(ns, "original-group")
                assert imported["m"] == 5 and imported["d"] == 0.25, imported
                assert cancel_group(ns, "original-group")
                original("read-cancelled-group")
                print("Pinned Firecrawl and Rust group metadata interoperability: 2/2 directions")

                # Grouped jobs produced upstream, consumed and completed by Rust.
                original("grouped-produce")
                assert inspect_group(ns, "orig-group")["s"] == "active"
                assert group_stats(ns, "orig-group") == {
                    "queued": 2, "active": 0, "completed": 0, "failed": 0, "backlog": 0,
                }, group_stats(ns, "orig-group")
                interop_cfg = qcfg(ns, ready=4, buckets=1, pending=1, has_groups=True,
                                   finished=ns + "-finished")
                interop_fin_cfg = qcfg(ns + "-finished", ready=4, buckets=1, pending=1)
                first = claim_job(interop_cfg, "rust-group-worker")
                assert first and first["id"] in ("orig-g1", "orig-g2"), first
                assert first["data"] == {"mode": "single_urls", "marker": "upstream grouped"}
                assert finish_job(interop_cfg, first["id"], "rust-group-worker", "completed",
                                  {"marker": "rust grouped result"})
                second = claim_job(interop_cfg, "rust-group-worker")
                assert second and second["id"] in ("orig-g1", "orig-g2") and second["id"] != first["id"]
                assert finish_job(interop_cfg, second["id"], "rust-group-worker", "failed",
                                  "rust grouped failure")
                assert group_stats(ns, "orig-group") == {
                    "queued": 0, "active": 0, "completed": 1, "failed": 1, "backlog": 0,
                }, group_stats(ns, "orig-group")
                assert inspect_group(ns, "orig-group")["s"] == "completed"
                completed_view = get_job(ns, first["id"])
                assert completed_view["status"] == "completed"
                assert completed_view["returnvalue"] == {"marker": "rust grouped result"}
                assert completed_view["data"] == {"mode": "single_urls", "marker": "upstream grouped"}
                original("read-grouped-result")
                print("Pinned Firecrawl and Rust grouped queue interoperability: 2/2 directions")

                # External slot created upstream, released and promoted by Rust.
                original("slot-acquire")
                assert team_active(ns, "test-owner") == 1
                assert slot_release(qcfg(ns, ready=4, buckets=1, pending=1),
                                    "test-owner", "orig-slot") is True
                assert team_active(ns, "test-owner") == 0
                original("slot-released")
                print("Pinned Firecrawl and Rust external slot interoperability: 2/2 directions")
    finally:
        docker("stop", database, check=False)

if __name__ == "__main__":
    main()
