"""benchgw.py: the bench gateway client shared by `fetch-run.py`, `manifest.py` and
`verify-raw.py` (standard library only; importable, not run directly).

`get(url, out)` downloads one URL into `out` through `out.part` with one retry; `fetch_run`
downloads every file of one run. Failures raise `FetchError`, whose text is the message the
scripts print on stderr (prefixed `fetch-run:`, as the shell version did).
"""

from __future__ import annotations

import functools
import http.client
import json
import os
import re
import ssl
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_GW = "https://nexdb-bench-gw-nayc2yyo6a-uc.a.run.app"
RUN_RE = re.compile(r"[a-z0-9][a-z0-9-]{0,39}")
NAME_RE = re.compile(r"[A-Za-z0-9._/-]{1,200}")
RUN_USAGE = "usage: scripts/bench/fetch-run.py RUN [DEST] (RUN as the gateway names it)"
# A hung gateway must not hang the script for ever (curl had no limit); this is per socket
# operation, not for the whole download.
TIMEOUT = 600


class FetchError(Exception):
    """A request or listing failed for good; str(e) is the message to print."""


def gateway() -> str:
    return os.environ.get("RIZZDB_BENCH_GW") or DEFAULT_GW


def body_start(data: bytes) -> str:
    """The first 200 bytes on one line, unprintable bytes as spaces."""
    return "".join(chr(b) if 32 <= b < 127 else " " for b in data[:200])


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    # curl does not follow redirects without -L; a 3xx is an error status here too.
    def redirect_request(self, *args, **kwargs):
        return None


@functools.lru_cache(maxsize=1)
def _ssl_context() -> ssl.SSLContext:
    return ssl.create_default_context()


def _opener() -> urllib.request.OpenerDirector:
    # The default handlers: HTTPS_PROXY / NO_PROXY from the environment, reusing the loaded CA bundle.
    return urllib.request.build_opener(
        _NoRedirect, urllib.request.HTTPSHandler(context=_ssl_context())
    )


def _request(url: str) -> urllib.request.Request:
    req = urllib.request.Request(url)
    key = os.environ.get("RIZZDB_BENCH_KEY")
    if key:
        req.add_header("X-Bench-Key", key)
    return req


def _attempt(url: str, part: Path) -> tuple[bool, str, str]:
    """One request. Returns (ok, kind, why); kind is "", "proxy", "key" or "refused" for a
    failure that is not retried, "retry" otherwise."""
    try:
        with _opener().open(_request(url), timeout=TIMEOUT) as resp:
            if resp.status == 200:
                with open(part, "wb") as f:
                    while True:
                        chunk = resp.read(1 << 16)
                        if not chunk:
                            break
                        f.write(chunk)
                return True, "", ""
            return False, "retry", f"HTTP {resp.status}, body: {body_start(resp.read(65536))}"
    except urllib.error.HTTPError as e:
        try:
            body = e.read(65536)
        except OSError:
            body = b""
        why = f"HTTP {e.code}, body: {body_start(body)}"
        if e.code == 401 and re.search(rb'"error" *: *"unauthorized"', body):
            return False, "key", why
        if e.code in (401, 403):
            return False, "refused", why
        return False, "retry", why
    except (OSError, ValueError, http.client.HTTPException) as e:  # URLError is an OSError;
        # ValueError: a key that is not a valid header value
        text = " ".join(str(getattr(e, "reason", e)).split())
        why = f"{type(e).__name__}: {text}"
        m = re.search(r"Tunnel connection failed: (\d+)", text)
        if m and m.group(1) in ("403", "407"):
            return False, "proxy:" + m.group(1), why
        return False, "retry", why


def get(url: str, out, sleep=None) -> None:
    """The body of `url` into `out` (through `out.part`, renamed only on HTTP 200); one retry
    after 2 s; raises FetchError at once on a refusal (proxy or key) and after the second
    failure."""
    sleep = sleep or time.sleep
    out = Path(out)
    part = out.with_name(out.name + ".part")
    why = ""
    try:
        for attempt in (1, 2):
            ok, kind, why = _attempt(url, part)
            if ok:
                os.replace(part, out)
                return
            part.unlink(missing_ok=True)
            if kind.startswith("proxy:"):
                raise FetchError(
                    f"fetch-run: {url}: the egress proxy refused the connection (CONNECT "
                    f"answered HTTP {kind[6:]}), so the request never reached the gateway; "
                    f"this environment's network does not allow its host ({why})"
                )
            if kind == "key":
                raise FetchError(
                    f"fetch-run: {url}: the gateway refused the key ({why}); run on the "
                    "'rizzdb' environment, whose proxy injects it (docs/project/bench-gcp.md)"
                )
            if kind == "refused":
                raise FetchError(
                    f"fetch-run: {url}: refused after the connection was made, so not by "
                    f"the egress proxy ({why})"
                )
            if attempt == 1:
                sleep(2)
        raise FetchError(f"fetch-run: {url}: failed after one retry ({why})")
    finally:
        part.unlink(missing_ok=True)


def fetch_runs(out, gw: str | None = None) -> None:
    """`GET /runs` into `out`."""
    get((gw or gateway()) + "/runs", out)


def fetch_run(run: str, dest, gw: str | None = None) -> list[str]:
    """Every file of `run` into `dest`; returns the names. DEST is created only once the
    listing has been read."""
    import tempfile

    gw = gw or gateway()
    if not RUN_RE.fullmatch(run):
        raise FetchError(RUN_USAGE)
    dest = Path(dest)
    with tempfile.TemporaryDirectory() as tmp:
        listing = Path(tmp) / "listing.json"
        get(f"{gw}/runs/{run}", listing)
        try:
            files = json.loads(listing.read_text(encoding="utf-8"))["files"]
            files = [name for name in files]
            if not all(isinstance(n, str) for n in files):
                raise TypeError
        except (ValueError, KeyError, TypeError, OSError):
            raise FetchError(f"fetch-run: run {run}: the listing is not the gateway's JSON")
    if not files:
        raise FetchError(f"fetch-run: run {run} lists no files")
    for name in files:
        if not NAME_RE.fullmatch(name) or ".." in name:
            raise FetchError(f"fetch-run: run {run} lists an unexpected file name: {name}")
    dest.mkdir(parents=True, exist_ok=True)
    for name in files:
        (dest / name).parent.mkdir(parents=True, exist_ok=True)
        get(f"{gw}/runs/{run}/files/{name}", dest / name)
    return files
