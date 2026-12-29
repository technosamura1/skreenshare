#!/usr/bin/env python3
"""Draws the screenshare logo and writes everything the build needs into assets/:
icon.png (256), icon.ico (16..256), icon128.rgba (window icon, raw RGBA) and icon.res (Win32 resources for the exe).
Run: python3 tools/make-icon.py   (needs Pillow)."""
import io, struct
from PIL import Image, ImageDraw

S = 1024  # drawn big, shrunk with LANCZOS = clean edges

def draw():
    """Two overlapping displays, matching the launcher mark at taskbar sizes."""
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle((28, 28, 996, 996), radius=228, fill="#171F32")
    d.rounded_rectangle((114, 221, 786, 694), radius=88, outline="#8E99FF", width=68)
    d.rounded_rectangle((238, 330, 927, 818), radius=90, fill="#5B65ED", outline="#AFB8FF", width=54)
    d.polygon([(510, 441), (510, 707), (727, 574)], fill="white")
    return img

big = draw()
sizes = [256, 48, 32, 24, 16]
pngs = {}
for n in sizes:
    im = big.resize((n, n), Image.LANCZOS)
    b = io.BytesIO(); im.save(b, "PNG"); pngs[n] = b.getvalue()
big.resize((256, 256), Image.LANCZOS).save("assets/icon.png")
open("assets/icon128.rgba", "wb").write(big.resize((128, 128), Image.LANCZOS).tobytes())

# .ico with PNG-compressed images
ico = struct.pack("<HHH", 0, 1, len(sizes))
off = 6 + 16 * len(sizes)
data = b""
for n in sizes:
    ico += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(pngs[n]), off + len(data))
    data += pngs[n]
open("assets/icon.ico", "wb").write(ico + data)

# .res: RT_GROUP_ICON (14) id 1 + RT_ICON (3) ids 1..n, neutral language
def res_entry(rtype, rid, payload):
    def idnum(v): return struct.pack("<HH", 0xFFFF, v)
    body = idnum(rtype) + idnum(rid)
    body += b"\x00" * ((-len(body)) % 4)
    body += struct.pack("<IHHII", 0, 0x1030, 0, 0, 0)  # DataVersion, MemoryFlags(MOVEABLE|PURE|DISCARDABLE), Lang, Version, Characteristics
    hsize = 8 + len(body)
    out = struct.pack("<II", len(payload), hsize) + body + payload
    out += b"\x00" * ((-len(out)) % 4)
    return out

res = struct.pack("<II", 0, 32) + struct.pack("<HHHHIHHII", 0xFFFF, 0, 0xFFFF, 0, 0, 0, 0, 0, 0)  # empty header entry
group = struct.pack("<HHH", 0, 1, len(sizes))
icons = b""
for i, n in enumerate(sizes, 1):
    group += struct.pack("<BBBBHHIH", n % 256, n % 256, 0, 0, 1, 32, len(pngs[n]), i)
    icons += res_entry(3, i, pngs[n])
res += icons + res_entry(14, 1, group)
open("assets/icon.res", "wb").write(res)
print("ok", {n: len(p) for n, p in pngs.items()})
