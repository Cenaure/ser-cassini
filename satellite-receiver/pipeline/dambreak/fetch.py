"""
Cached, logged HTTP access for every external dataset.

Rules enforced here:
  * every request is logged with its URL and byte count;
  * responses are cached in cache/ (keyed by URL + body) so reruns are fast;
  * any failure raises DataUnavailable with a clear message. There is no fallback
    to invented values anywhere in the pipeline.
"""
from __future__ import annotations

import datetime as dt
import hashlib
import json
import logging
import time
from pathlib import Path

import requests

log = logging.getLogger("dambreak.fetch")

CACHE_DIR = Path(__file__).resolve().parent.parent / "cache"
USER_AGENT = "dambreak-pipeline/1.0 (dam-breach early warning research; python-requests)"

# Every fetch (cached or not) is recorded here for report.md
FETCH_LOG: list[dict] = []


class DataUnavailable(RuntimeError):
    """A required real dataset could not be obtained. The run must stop."""


def _cache_paths(key: str, suffix: str) -> tuple[Path, Path]:
    h = hashlib.sha1(key.encode()).hexdigest()[:20]
    CACHE_DIR.mkdir(parents=True, exist_ok=True)
    return CACHE_DIR / f"{h}{suffix}", CACHE_DIR / f"{h}{suffix}.meta.json"


def fetch(url: str, *, dataset: str, method: str = "GET", params: dict | None = None,
          data: dict | str | None = None, json_body: dict | None = None, headers: dict | None = None,
          suffix: str = ".bin", timeout: float = 300, retries: int = 3, cache: bool = True,
          accept_status: tuple[int, ...] = (200,)) -> Path:
    """Download `url` (or return the cached copy) and return the local path.

    `dataset` is a human label used in logs and in the report's source table.
    Raises DataUnavailable on any failure.
    """
    key = json.dumps([method, url, params, data, json_body], sort_keys=True, default=str)
    path, meta_path = _cache_paths(key, suffix)
    if cache and path.exists() and meta_path.exists():
        meta = json.loads(meta_path.read_text())
        log.info("[fetch] %s %s -> %d bytes (cache, fetched %s)", method, meta["url"], path.stat().st_size, meta["fetched_utc"])
        FETCH_LOG.append({**meta, "cached": True})
        return path

    hdrs = {"User-Agent": USER_AGENT, **(headers or {})}
    last_err: Exception | None = None
    for attempt in range(retries + 1):
        try:
            r = requests.request(method, url, params=params, data=data, json=json_body, headers=hdrs,
                                 timeout=timeout, stream=True)
            if r.status_code not in accept_status:
                body = r.text[:300] if r.headers.get("content-type", "").startswith(("text", "application/json")) else ""
                raise DataUnavailable(f"{dataset}: HTTP {r.status_code} from {r.url} {body}")
            tmp = path.with_suffix(path.suffix + ".part")
            n = 0
            with open(tmp, "wb") as f:
                for chunk in r.iter_content(1 << 20):
                    f.write(chunk)
                    n += len(chunk)
            tmp.replace(path)
            meta = {"dataset": dataset, "url": r.url, "method": method, "bytes": n,
                    "fetched_utc": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds")}
            if cache:
                meta_path.write_text(json.dumps(meta))
            log.info("[fetch] %s %s -> %d bytes", method, r.url, n)
            FETCH_LOG.append({**meta, "cached": False})
            return path
        except (requests.RequestException, DataUnavailable) as e:
            last_err = e
            log.warning("[fetch] attempt %d/%d failed for %s: %s", attempt + 1, retries + 1, url, e)
            if attempt < retries:
                time.sleep(5 * 2 ** attempt)          # exponential backoff (Overpass asks for it)
    raise DataUnavailable(f"{dataset} could not be downloaded from {url}: {last_err}") from last_err


def fetch_first(urls: list[str], **kw) -> Path:
    """Try equivalent mirrors of the SAME dataset in order (e.g. Overpass instances)."""
    errors = []
    for u in urls:
        try:
            return fetch(u, **kw)
        except DataUnavailable as e:
            errors.append(str(e))
    raise DataUnavailable(f"{kw.get('dataset')}: all mirrors failed:\n  " + "\n  ".join(errors))
