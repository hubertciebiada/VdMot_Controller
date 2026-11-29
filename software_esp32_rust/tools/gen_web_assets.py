#!/usr/bin/env python3
"""The minify, gzip and ETag rules of the embedded dashboard (web/*).

software_esp32_rust/glue/build.rs (feature `dashboard`) imports this module and embeds every
regular file of web/ (recursively, hidden files skipped), minified (`minify`) and
gzip-compressed deterministically (level 9, mtime 0, no file name), so identical sources give
identical bytes and ETags (the CRC32 of the gzip bytes), within the budget of MAX_TOTAL_GZ.
"""
from __future__ import annotations

import gzip
import io
import os

CONTENT_TYPES = {
    ".html": "text/html; charset=utf-8",
    ".js": "application/javascript; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".json": "application/json",
    ".svg": "image/svg+xml",
    ".ico": "image/x-icon",
    ".png": "image/png",
    ".txt": "text/plain; charset=utf-8",
}
# Budget for the embedded UI (compressed).
MAX_TOTAL_GZ = 160 * 1024


def gzip_bytes(data: bytes) -> bytes:
    buf = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=buf, compresslevel=9, mtime=0) as gz:
        gz.write(data)
    return buf.getvalue()


def collect(web_dir: str) -> list[tuple[str, str]]:
    files = []
    for root, dirs, names in os.walk(web_dir):
        dirs[:] = sorted(d for d in dirs if not d.startswith("."))
        for name in sorted(names):
            if name.startswith("."):
                continue
            full = os.path.join(root, name)
            url = "/" + os.path.relpath(full, web_dir).replace(os.sep, "/")
            files.append((url, full))
    return files


MINIFIED = (".js", ".css", ".html")


def minify(ext: str, data: bytes) -> bytes:
    """The embedded form of a dashboard source: no indentation, no blank lines and no lines that
    are one comment. It works line by line (split at LF; spaces, tabs and CR trimmed) and keeps
    every other line and its line break, so a line of the embedded file is a line of the source
    and no statement changes its meaning.

    The sources keep to what makes that safe, and the build fails when one does not: no template
    literal and no line continuation in a script (a string never spans lines), no element in the
    page whose text keeps its white space.
    """
    if ext not in MINIFIED:
        return data
    text = data.decode("utf-8")
    lines = [line.strip(" \t\r") for line in text.split("\n")]
    if ext == ".js" and ("`" in text or any(line.endswith("\\") for line in lines)):
        raise SystemExit("gen_web_assets: a template literal or a line continuation in a script")
    kept = ("<pre", "<textarea", "<script>", "<style")
    if ext == ".html" and any(tag in text.lower() for tag in kept):
        raise SystemExit("gen_web_assets: an element that keeps white space, or code, in the page")
    out = []
    for line in lines:
        if not line:
            continue
        if ext == ".js" and line.startswith("//"):
            continue
        one_comment = line.startswith("/*") and line.endswith("*/") and line.count("*/") == 1
        if ext == ".css" and one_comment:
            continue
        out.append(line)
    return ("\n".join(out) + "\n").encode("utf-8")
