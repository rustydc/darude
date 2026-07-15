#!/usr/bin/env python3
"""Assemble the demo video: fit each scene's clip to its VO line, mux,
concat, and encode demo/video/out/darude-demo.mp4 (1080p H.264 + AAC).

Fitting rule per segment: if the clip runs longer than the narration it
gets sped up (timelapse-style, capped at MAX_SPEED then tail-trimmed);
if shorter, the last frame holds. Title cards are recorded to length.
"""
import json, pathlib, subprocess, sys

HERE = pathlib.Path(__file__).parent
TAKES, VO, OUT = HERE / "takes", HERE / "vo", HERE / "out"
OUT.mkdir(exist_ok=True)
MAX_SPEED = 2.8
TAIL = 0.7          # seconds of silence after each VO line

# segment -> ([clips...], vo key)
SEGMENTS = [
    ("s01", ["s01.webm"], "s01_cold_open"),
    ("s02", ["s02.webm"], "s02_shelf"),
    ("s03", ["s03.webm"], "s03_morning"),
    ("s04", ["s04.webm"], "s04_audit_flash"),
    ("s05", ["s05.webm"], "s05_chicken"),
    ("s06", ["s06.webm"], "s06_case"),
    ("s07", ["s07.webm"], "s07_forest"),
    ("s08", ["s08.webm", "s08b-grandma.webm"], "s08_album"),
    ("s09", ["s09-friend.webm"], "s09_tripdoc"),
    ("s10b", ["s10b.webm"], "s10b_lowering"),
    ("s10", ["s10.webm"], "s10_sever_link"),
    ("s11", ["s11.webm"], "s11_leash_audit"),
    ("s12", ["s12.webm"], "s12_sever"),
    ("s13", ["s13.webm"], "s13_closer"),
]


def dur(p: pathlib.Path) -> float:
    out = subprocess.run(
        ["ffprobe", "-v", "error", "-show_entries", "format=duration",
         "-of", "csv=p=0", str(p)], capture_output=True, text=True)
    return float(out.stdout.strip())


def run(args):
    r = subprocess.run(["ffmpeg", "-y", "-v", "error", *args],
                       capture_output=True, text=True)
    if r.returncode != 0:
        sys.exit(f"ffmpeg failed: {r.stderr[-800:]}")


parts = []
for name, clips, vokey in SEGMENTS:
    vo = VO / f"{vokey}.mp3"
    target = dur(vo) + TAIL
    seg = OUT / f"seg-{name}.mp4"

    # normalize + concat this segment's clips (pillar-box to 1920x1080)
    norm = []
    for i, c in enumerate(clips):
        n = OUT / f"norm-{name}-{i}.mp4"
        run(["-i", str(TAKES / c),
             "-vf", "scale=1920:1080:force_original_aspect_ratio=decrease,"
                    "pad=1920:1080:(ow-iw)/2:(oh-ih)/2:color=0x0b0d12,fps=30",
             "-an", "-c:v", "libx264", "-preset", "veryfast", "-crf", "19", str(n)])
        norm.append(n)
    joined = OUT / f"join-{name}.mp4"
    if len(norm) == 1:
        joined = norm[0]
    else:
        lst = OUT / f"list-{name}.txt"
        lst.write_text("".join(f"file '{n.name}'\n" for n in norm))
        run(["-f", "concat", "-safe", "0", "-i", str(lst), "-c", "copy", str(joined)])

    vlen = dur(joined)
    speed = vlen / target
    # VIDEO ONLY here: per-segment AAC encodes carry priming/padding
    # silence that clicks at every concat boundary. The full audio
    # timeline is built in ONE pass below instead.
    if speed > 1.0:
        sp = min(speed, MAX_SPEED)
        vf = f"setpts=PTS/{sp:.4f}"
    else:
        pad = target - vlen
        vf = f"tpad=stop_mode=clone:stop_duration={pad + 0.2:.3f}"
    run(["-i", str(joined),
         "-filter_complex", f"[0:v]{vf}[v]",
         "-map", "[v]", "-an", "-t", f"{target:.3f}",
         "-c:v", "libx264", "-preset", "veryfast", "-crf", "19", str(seg)])
    parts.append((seg, vo))
    print(f"  {name}: clip {vlen:5.1f}s -> {target:5.1f}s (speed {min(speed, MAX_SPEED):.2f}x)")

lst = OUT / "final-list.txt"
lst.write_text("".join(f"file '{seg.name}'\n" for seg, _ in parts))
concat = OUT / "concat.mp4"
run(["-f", "concat", "-safe", "0", "-i", str(lst), "-c", "copy", str(concat)])
total = dur(concat)

# One continuous audio timeline: every VO line dropped at its scene's
# actual offset (measured from the encoded segments, so drift can't
# accumulate), the music bedded underneath, ONE aac encode — no
# per-boundary priming gaps, no dropouts between scenes.
offsets, at = [], 0.0
for seg, vo in parts:
    offsets.append(at)
    at += dur(seg)

final = OUT / "darude-demo.mp4"
music = HERE / "music" / "sandstorm.mp3"
inputs, chains, mix = ["-i", str(concat)], [], []
for i, ((seg, vo), off) in enumerate(zip(parts, offsets)):
    inputs += ["-i", str(vo)]
    ms = int(off * 1000)
    chains.append(f"[{i + 1}:a]aresample=48000,adelay={ms}:all=1[v{i}]")
    mix.append(f"[v{i}]")
n = len(parts)
if music.exists():
    up2 = total - 24
    vol = (f"if(lt(t,15),0.30,"
           f"if(lt(t,21),0.30-(t-15)*0.0333,"
           f"if(lt(t,{up2:.1f}),0.10,"
           f"if(lt(t,{up2 + 6:.1f}),0.10+(t-{up2:.1f})*0.0283,0.27))))")
    inputs += ["-i", str(music)]
    chains.append(
        f"[{n + 1}:a]aresample=48000,volume='{vol}':eval=frame,"
        f"afade=t=out:st={total - 3:.1f}:d=3[m]")
    mix.append("[m]")
    print("music: bedded under narration")
else:
    print("music: none found (demo/video/music/sandstorm.mp3) — narration only")
fc = ";".join(chains) + ";" + "".join(mix) +      f"amix=inputs={len(mix)}:duration=longest:normalize=0,apad,atrim=0:{total:.3f}[a]"
run([*inputs, "-filter_complex", fc,
     "-map", "0:v", "-map", "[a]",
     "-c:v", "copy", "-c:a", "aac", "-b:a", "192k", str(final)])
print(f"final: {final} ({dur(final):.1f}s, {final.stat().st_size // (1 << 20)} MiB)")
