#!/usr/bin/env python3
"""Generate the demo VO from narration.json via edge-tts.

Writes vo/<key>.mp3 next to this script plus vo/durations.json
(seconds per line, from ffprobe) for the assembler.

Behind a TLS-intercepting proxy, append its CA to certifi's bundle
first (see /root/.ccr/README.md); edge-tts speaks WSS to Azure.
"""
import asyncio, json, pathlib, subprocess, sys

import edge_tts

HERE = pathlib.Path(__file__).parent
SPEC = json.loads((HERE / "narration.json").read_text())
OUT = HERE / "vo"
OUT.mkdir(exist_ok=True)


async def gen(key: str, text: str) -> None:
    mp3 = OUT / f"{key}.mp3"
    await edge_tts.Communicate(text, SPEC["voice"], rate=SPEC.get("rate", "+0%")).save(str(mp3))
    print(f"  {key}: {mp3.stat().st_size // 1024} KiB")


async def main() -> None:
    for key, text in SPEC["lines"].items():
        await gen(key, text)
    durations = {}
    for key in SPEC["lines"]:
        out = subprocess.run(
            ["ffprobe", "-v", "error", "-show_entries", "format=duration",
             "-of", "csv=p=0", str(OUT / f"{key}.mp3")],
            capture_output=True, text=True)
        durations[key] = float(out.stdout.strip())
    (OUT / "durations.json").write_text(json.dumps(durations, indent=1))
    total = sum(durations.values())
    print(f"total VO: {total:.1f}s across {len(durations)} lines")


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
