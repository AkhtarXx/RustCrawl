import asyncio
import html
import json

from aiohttp import web


async def serve(request):
    if request.path == "/robots.txt":
        return web.Response(text="User-agent: *\nDisallow:\n")
    if request.path == "/search":
        token = request.query.get("q", "")
        host = "http://127.0.0.1:18200"
        results = [
            {"url": f"{host}/html/{token}-{i}", "title": f"{token} article {i}", "content": "Search fixture article."}
            for i in range(8)
        ]
        return web.json_response({"results": results})
    kind, token = request.match_info["kind"], html.escape(request.match_info["token"])
    if token.startswith("RC-held-"):
        # Delay only the first wave, never the whole queue, to expose overlap.
        millis=int(token.split("-")[2])
        await asyncio.sleep(max(0,min(5,millis/1000-__import__("time").time())))
    if kind == "slow":
        await asyncio.sleep(0.175)
    content = (
        f"<h1>{token}</h1><p>Quality control passage with a verified total. "
        "The inspection crew checked every component before opening the production line.</p>"
    )
    if kind == "table":
        content += "<table><tr><th>Sensor</th><th>Count</th></tr><tr><td>RIVER-DELTA</td><td>1127</td></tr></table>"
    if kind == "large":
        content += "<p>Production inspection verified the component is on the approved parts list.</p>" * 5000
        content += "<h2>END-OF-LARGE-DOCUMENT</h2>"
    if kind == "browser":
        content = (
            "<div id='body'></div><script>setTimeout(() => document.getElementById('body').innerHTML = "
            + json.dumps(content)
            + ", 100);</script>"
        )
    return web.Response(
        text=f"<!doctype html><html><head><title>Inspection</title></head><body><main>{content}</main></body></html>",
        content_type="text/html",
    )


app = web.Application()
app.router.add_get("/robots.txt", serve)
app.router.add_get("/search", serve)
app.router.add_get("/{kind}/{token}", serve)
web.run_app(app, host="127.0.0.1", port=18200, backlog=16384, access_log=None)
