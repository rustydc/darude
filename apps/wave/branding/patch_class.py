#!/usr/bin/env python3
"""Rewrite a string literal inside a Java .class file's constant pool.

Apache Wave's host pages are GXP templates compiled to .class files in
the shaded server jar (no .java source is shipped). The browser-tab
<title>, the topbar logo path, and the topbar text are all baked into
those compiled classes, so swapping them in for the Google Wave look
means editing one CONSTANT_Utf8 entry in place and fixing its 2-byte
length field. The class format references constants by index, never by
byte offset, so changing a single Utf8 entry's length is safe.

Usage:  patch_class.py <class-file> <old1> <new1> [<old2> <new2> ...]
Each old->new is applied inside whichever Utf8 constant contains `old`.
Idempotent: an absent `old` is a no-op. Prints CHANGED or NOCHANGE.
"""
import struct
import sys

# Bytes consumed by each constant-pool tag *after* its 1-byte tag.
_FIXED = {7: 2, 8: 2, 16: 2, 19: 2, 20: 2, 15: 3,
          3: 4, 4: 4, 9: 4, 10: 4, 11: 4, 12: 4, 17: 4, 18: 4}


def _find_utf8(data, needle):
    """Return (length_field_pos, length, content_start, content) for the
    Utf8 constant containing `needle`, or None."""
    assert data[:4] == b"\xca\xfe\xba\xbe", "not a .class file"
    p = 8
    cp_count = struct.unpack(">H", data[p:p + 2])[0]
    p += 2
    i = 1
    while i < cp_count:
        tag = data[p]
        p += 1
        if tag == 1:  # CONSTANT_Utf8
            ln = struct.unpack(">H", data[p:p + 2])[0]
            cstart = p + 2
            if needle in data[cstart:cstart + ln]:
                return (p, ln, cstart, data[cstart:cstart + ln])
            p = cstart + ln
        elif tag in (5, 6):  # long/double occupy two pool slots
            p += 8
            i += 1
        elif tag in _FIXED:
            p += _FIXED[tag]
        else:
            raise ValueError(f"unknown constant tag {tag} at offset {p - 1}")
        i += 1
    return None


def _verify(data):
    """Walk the whole constant pool to confirm it is still consistent."""
    p = 8
    cp_count = struct.unpack(">H", data[p:p + 2])[0]
    p += 2
    i = 1
    while i < cp_count:
        tag = data[p]
        p += 1
        if tag == 1:
            ln = struct.unpack(">H", data[p:p + 2])[0]
            p += 2 + ln
        elif tag in (5, 6):
            p += 8
            i += 1
        elif tag in _FIXED:
            p += _FIXED[tag]
        else:
            raise ValueError(f"bad constant tag {tag} at offset {p - 1}")
        i += 1


def replace(data, old, new):
    if old not in data:
        return data, False
    hit = _find_utf8(data, old)
    if not hit:
        raise ValueError(f"{old!r} is present but not inside a Utf8 constant")
    lenpos, ln, cstart, content = hit
    new_content = content.replace(old, new)
    return (data[:lenpos] + struct.pack(">H", len(new_content))
            + new_content + data[cstart + ln:]), True


def main(argv):
    path = argv[1]
    pairs = argv[2:]
    if len(pairs) % 2:
        raise SystemExit("old/new arguments must come in pairs")
    data = open(path, "rb").read()
    changed = False
    for k in range(0, len(pairs), 2):
        data, did = replace(data, pairs[k].encode(), pairs[k + 1].encode())
        changed = changed or did
    _verify(data)
    if changed:
        open(path, "wb").write(data)
    print("CHANGED" if changed else "NOCHANGE")


if __name__ == "__main__":
    main(sys.argv)
