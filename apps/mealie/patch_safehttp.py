#!/usr/bin/env python3
"""Route Mealie's SSRF-guarded fetches through the darude egress proxy.

Mealie's recipe scraper and image fetcher build their httpx client with an
explicit transport (mealie.pkgs.safehttp.AsyncSafeTransport). httpx ignores
HTTPS_PROXY whenever a transport is passed, and the transport resolves the
target's DNS itself to refuse private addresses. A darude grain has no DNS
and no direct route out, so importRecipeUrl fails with "Temporary failure in
name resolution" even though the grain holds an egress cap.

When the supervisor injects a proxy, hand it to the wrapped transport and
skip the local resolve: the darude proxy already refuses private, loopback
and metadata targets (and audits every fetch), which is the check
AsyncSafeTransport exists to make. With no proxy set the upstream behavior
is unchanged.

Usage: patch_safehttp.py <rootfs>. Idempotent; fails if upstream moved.
"""

import glob
import sys

MARK = "# darude: proxy-aware"

INIT_OLD = "        self._wrapper = httpx.AsyncHTTPTransport(**kwargs)\n"
INIT_NEW = (
    f"        {MARK}\n"
    "        import os\n"
    "\n"
    '        proxy = os.environ.get("HTTPS_PROXY") or os.environ.get("https_proxy")\n'
    "        self._proxied = bool(proxy)\n"
    "        self._wrapper = httpx.AsyncHTTPTransport(proxy=proxy or None, **kwargs)\n"
)

HANDLE_OLD = (
    '        request.extensions["timeout"] = '
    "httpx.Timeout(self.timeout, pool=self.timeout).as_dict()\n"
)
HANDLE_NEW = HANDLE_OLD + (
    "\n"
    "        # The darude egress proxy enforces the private/metadata block.\n"
    "        if self._proxied:\n"
    "            return await self._wrapper.handle_async_request(request)\n"
)


def main() -> None:
    root = sys.argv[1]
    hits = glob.glob(f"{root}/opt/mealie/lib/python3*/site-packages/mealie/pkgs/safehttp/transport.py")
    if len(hits) != 1:
        sys.exit(f"patch_safehttp: expected one transport.py under {root}, found {hits}")
    path = hits[0]
    src = open(path).read()
    if MARK in src:
        print(f"patch_safehttp: {path} already patched")
        return
    for old in (INIT_OLD, HANDLE_OLD):
        if src.count(old) != 1:
            sys.exit(f"patch_safehttp: anchor not found once in {path}: {old.strip()!r}")
    src = src.replace(INIT_OLD, INIT_NEW).replace(HANDLE_OLD, HANDLE_NEW)
    open(path, "w").write(src)
    print(f"patch_safehttp: patched {path}")


if __name__ == "__main__":
    main()
