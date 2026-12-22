"""Check the Rust NuQ diagnostic executable against a disposable FoundationDB."""
import argparse
import json
import subprocess
import tempfile
import time
import uuid
from pathlib import Path

FDB = "foundationdb/foundationdb@sha256:ac1d17084ca3f245d963168b9fc9abe8b38c747dad6fbcb2ee7390b06353a35a"

def docker(*args, check=True):
    result = subprocess.run(["docker", *args], capture_output=True, text=True, timeout=30)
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
            def client(*cmd, check=True):
                return docker(
                    "run", "--rm", "--network", "container:" + database,
                    "--mount", f"type=bind,source={cluster},target=/run/fdb.cluster,readonly",
                    "-e", "FDB_CLUSTER_FILE=/run/fdb.cluster", args.client, *cmd,
                    check=check,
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
            print("FoundationDB diagnostics: 5/5 live checks")
    finally:
        docker("stop", database, check=False)

if __name__ == "__main__":
    main()
