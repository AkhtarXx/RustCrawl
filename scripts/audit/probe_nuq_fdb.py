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

def docker(*args, check=True, input_text=None):
    result = subprocess.run(["docker", *args], capture_output=True, text=True, input=input_text, timeout=30)
    if check and result.returncode:
        raise RuntimeError(result.stderr.strip() or result.stdout.strip())
    return result

def cli_binary(value):
    return "".join(r"\x" + f"{byte:02x}" for byte in value)

def tuple_text(*values):
    return b"".join(b"\x02" + v.encode().replace(b"\0", b"\0\xff") + b"\0" for v in values)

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
            assert json.loads(client("health").stdout)["readVersion"] > 0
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
            job = {"c": 123, "p": 2, "o": "test-owner", "f": 0, "dc": 1}
            mutate(set_record(status_key, {**status, "e": expired}),
                   set_record(metadata_key, {**job, "g": "group"}))
            assert requeue(expired) is False
            mutate(set_record(metadata_key, job))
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
            mutate(set_record(metadata_key, {**job, "f": 1}))
            assert finish(winner, "completed", {"result": 7}, check=False).returncode != 0
            mutate(set_record(metadata_key, job))
            assert finished(winner, "completed", {"result": 8})
            assert finished(winner, "completed", {"result": 9})
            assert not finished(winner, "failed", "late")
            return_key = cli_binary(tuple_text("nuq", queue, "j", "fixture", "r") + b"\x14")
            cli = docker("exec", database, "fdbcli", "--timeout", "5", "--exec",
                         f"get {return_key}; get {status_key}").stdout
            assert '{"result":8}' in cli and '"s":"completed"' in cli, cli
            current = int(time.time() * 1000) + 90_000
            mutate(set_record(metadata_key, {**job, "f": 8}),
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

            def create_group(namespace, group, ttl):
                result = client("create-group", namespace, group, input_text=json.dumps({
                    "owner": "test-owner", "ttlMs": ttl, "maxConcurrency": 3,
                }))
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
                created = client("enqueue-standalone", ns, "rust-for-original", "4",
                                 input_text=json.dumps({"owner": "tester", "priority": 2,
                                                        "payload": {"marker": "rust payload"}}))
                assert json.loads(created.stdout)["inserted"]
                original("consume")
                status = client("inspect-job", ns, "rust-for-original")
                assert json.loads(status.stdout)["status"] == "completed"
                print("Pinned Firecrawl and Rust standalone queue interoperability: 2/2 directions")
                assert create_group(ns, "rust-group", 2000)["s"] == "active"
                original("groups")
                assert read_group(ns, "rust-group")["s"] == "cancelled"
                imported = read_group(ns, "original-group")
                assert imported["m"] == 5 and imported["d"] == 0.25, imported
                assert cancel_group(ns, "original-group")
                original("read-cancelled-group")
                print("Pinned Firecrawl and Rust group metadata interoperability: 2/2 directions")
    finally:
        docker("stop", database, check=False)

if __name__ == "__main__":
    main()
