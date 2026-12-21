"""Linux loopback scrape benchmark. Only fixed, private fixture and API ports."""
import asyncio
import base64
import json
import re
import socket
import sys
import time
import zlib
from collections import Counter
from pathlib import Path


def ms():
    return time.time_ns() // 1_000_000


def pack(counts):
    return base64.b64encode(zlib.compress(json.dumps(sorted(counts.items())).encode())).decode()


async def response(reader):
    header = await reader.readuntil(b"\r\n\r\n")
    code = int(header.split(b" ", 2)[1])
    length = re.search(rb"(?i)\r\ncontent-length:\s*(\d+)", header)
    if length:
        return code, await reader.readexactly(int(length[1]))
    if b"chunked" not in header.lower():
        return code, await reader.read()
    data = bytearray()
    while True:
        size = int((await reader.readline()).split(b";")[0], 16)
        if not size:
            return code, data
        data.extend(await reader.readexactly(size))
        assert await reader.readexactly(2) == b"\r\n"


def check(payload, kind, token):
    data = json.loads(payload)
    doc = data.get("data") or {}
    text = doc.get("markdown") or ""
    return (data.get("success") is True and doc.get("metadata", {}).get("statusCode") == 200
            and token in text and "Quality control passage" in text
            and (kind != "table" or ("RIVER-DELTA" in text and "1127" in text))
            and (kind != "large" or "END-OF-LARGE-DOCUMENT" in text))


async def ready(port):
    try:
        r, w = await asyncio.wait_for(asyncio.open_connection("127.0.0.1", port), 3)
        w.write(b"GET /health/readiness HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        status, _ = await asyncio.wait_for(response(r), 5)
        w.close()
        return status
    except Exception as exc:
        return type(exc).__name__


def confirmed(reader, writer):
    # Linux TCP_INFO.tcpi_unacked (segments), output queue and the unread reply.
    import array
    import fcntl
    import termios

    sock = writer.get_extra_info("socket")
    out = array.array("i", [0])
    try:
        fcntl.ioctl(sock.fileno(), termios.TIOCOUTQ, out, True)
        info = sock.getsockopt(socket.IPPROTO_TCP, socket.TCP_INFO, 28)
        return (info[0] == 1 and out[0] == 0 and not int.from_bytes(info[24:28], sys.byteorder)
                and not reader._buffer and not reader.at_eof() and not reader.exception())
    except (ValueError, OSError):
        return False


async def run(name, index, at):
    assert re.fullmatch(r"(pilot|natural|held)\d?-(rust|original)", name)
    assert 0 <= index < 10
    stage, stack = name.split("-")
    held = stage.startswith("held")
    port = {"rust": 13092, "original": 13004}[stack]
    n = 1000 if stage.startswith("pilot") else 10000
    gate = asyncio.Event()
    open_slots = asyncio.Semaphore(320)
    status, outcomes, latency, starts, ends, kinds = [Counter() for _ in range(6)]
    writers = {}
    result = dict(stage=name, index=index, planned=n, at=at, hold_ms=4500 if held else 0,
                  before=await ready(port))
    print("preparing", n, result["before"])
    start_clock = ms()
    monotonic = time.monotonic_ns()

    async def request(i):
        kind = "slow" if i % 100 < 15 else "table" if i % 100 < 35 else "large" if i % 100 == 35 else "html"
        token = f"RC-{'held' if held else stage}-{at + result['hold_ms']}-{index}-{i}-END"
        body = json.dumps(dict(url=f"http://127.0.0.1:18200/{kind}/{token}", formats=["markdown"],
                               fastMode=True, timeout=90000)).encode()
        data = (b"POST /v2/scrape HTTP/1.1\r\nHost: 127.0.0.1:" + str(port).encode() +
                b"\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: " +
                str(len(body)).encode() + b"\r\n\r\n" + body)
        w = sent = None
        state = "connect"
        try:
            async with open_slots:
                r, w = await asyncio.wait_for(asyncio.open_connection("127.0.0.1", port), 8)
            await gate.wait()
            state = "send"
            w.write(data)
            await w.drain()
            if w.transport.get_write_buffer_size():
                raise BufferError
            sent = time.time_ns()
            starts[(sent + 999999) // 1000000] += 1
            writers[i] = (r, w)
            state = "read"
            code, content = await asyncio.wait_for(response(r), 125)
            status[str(code)] += 1
            state = "parse"
            if code != 200:
                outcomes["http-" + str(code)] += 1
            elif check(content, kind, token):
                outcomes["valid"] += 1
                kinds[kind] += 1
            else:
                outcomes["invalid"] += 1
        except Exception as exc:
            outcomes[state + "-" + type(exc).__name__] += 1
        finally:
            if sent is not None:
                end = time.time_ns()
                ends[end // 1000000] += 1
                latency[(end - sent + 999999) // 1000000] += 1
                writers.pop(i, None)
            if w is not None:
                w.close()

    await asyncio.sleep(max(0, (at - ms() - 8500) / 1000))
    tasks = [asyncio.create_task(request(i)) for i in range(n)]
    await asyncio.sleep(max(0, (at - ms()) / 1000))
    gate.set()
    if held:
        await asyncio.sleep(1.6)
        result.update(ack_start=ms(), ack_count=sum(confirmed(*p) for p in writers.values()), ack_end=ms())
        print("confirmed", result["ack_count"])
    await asyncio.gather(*tasks)
    result.update(after=await ready(port), status=status, outcomes=outcomes, valid_kinds=kinds,
                  drift_ms=round(ms()-start_clock-(time.monotonic_ns()-monotonic)/1e6, 2),
                  starts=pack(starts), ends=pack(ends), latency_ms=pack(latency))
    partial = Path(name + ".tmp")
    partial.write_text(json.dumps(result))
    partial.replace(name + ".json")
    print("finished", outcomes)


if __name__ == "__main__":
    asyncio.run(run(sys.argv[1], int(sys.argv[2]), int(sys.argv[3])))
