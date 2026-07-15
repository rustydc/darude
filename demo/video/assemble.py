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
    if speed > 1.0:
        s = min(speed, MAX_SPEED)
        vf = f"setpts=PTS/{s:.4f}"
        run(["-i", str(joined), "-i", str(vo),
             "-filter_complex", f"[0:v]{vf}[v]",
             "-map", "[v]", "-map", "1:a", "-t", f"{target:.3f}",
             "-c:v", "libx264", "-preset", "veryfast", "-crf", "19",
             "-c:a", "aac", "-b:a", "160k", str(seg)])
    else:
        # hold the last frame until the narration finishes
        pad = target - vlen
        run(["-i", str(joined), "-i", str(vo),
             "-filter_complex", f"[0:v]tpad=stop_mode=clone:stop_duration={pad + 0.2:.3f}[v]",
             "-map", "[v]", "-map", "1:a", "-t", f"{target:.3f}",
             "-c:v", "libx264", "-preset", "veryfast", "-crf", "19",
             "-c:a", "aac", "-b:a", "160k", str(seg)])
    parts.append(seg)
    print(f"  {name}: clip {vlen:5.1f}s -> {target:5.1f}s (speed {min(speed, MAX_SPEED):.2f}x)")

lst = OUT / "final-list.txt"
lst.write_text("".join(f"file '{p.name}'\n" for p in parts))
concat = OUT / "concat.mp4"
run(["-f", "concat", "-safe", "0", "-i", str(lst), "-c", "copy", str(concat)])

final = OUT / "darude-demo.mp4"
music = HERE / "music" / "sandstorm.mp3"
if music.exists():
    # Bed the track under the narration: louder over the title card,
    # ducked through the body, swelling again for the closer. Piecewise
    # ramps (2–6 s) rather than steps so the moves read as mixing.
    total = dur(concat)
    up2 = total - 24
    vol = (f"if(lt(t,15),0.30,"
           f"if(lt(t,21),0.30-(t-15)*0.0333,"
           f"if(lt(t,{up2:.1f}),0.10,"
           f"if(lt(t,{up2 + 6:.1f}),0.10+(t-{up2:.1f})*0.0283,0.27))))")
    run(["-i", str(concat), "-i", str(music),
         "-filter_complex",
         f"[1:a]volume='{vol}':eval=frame,afade=t=out:st={total - 3:.1f}:d=3[m];"
         f"[0:a][m]amix=inputs=2:duration=first:normalize=0[a]",
         "-map", "0:v", "-map", "[a]",
         "-c:v", "copy", "-c:a", "aac", "-b:a", "192k", str(final)])
    print("music: mixed under narration")
else:
    concat.rename(final)
    print("music: none found (demo/video/music/sandstorm.mp3) — narration only")
print(f"final: {final} ({dur(final):.1f}s, {final.stat().st_size // (1 << 20)} MiB)")
