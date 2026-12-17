"""Generates crates/sw-format/src/row_widths.bin: Revit's character widths for breaking rows of text.

Revit measures a row with Windows GDI's hinted advance widths of its font at 384 dpi (lfHeight =
-ppem, ppem = the font size in 1/384 inch, rounded), the row fitting when their sum is at most
its box width in 1/384 inch, rounded (measured in Revit 2025: modelcraft_ref/probe_measure.py).
Layout: zlib of u8, [face][char of CHARS][ppem PMIN..=PMAX]: the advance at PMIN, then each one
less the one before, modulo 256 (it compresses tenfold better), faces Arial, Arial bold,
italic, bold italic, then the same of Arial Narrow. Windows only; rerun when CHARS or the range
changes (keep them in step with `row_widths` in sw-format's lib.rs).
"""
import ctypes, os, zlib

PMIN, PMAX = 4, 200
CHARS = list(range(32, 127)) + list(range(160, 256)) + [0x152, 0x153, 0x2013, 0x2014, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2026, 0x2030, 0x20AC]
gdi = ctypes.windll.gdi32
hdc = gdi.CreateCompatibleDC(None)
out = bytearray()
for face in ("Arial", "Arial Narrow"):
    for weight, italic in ((400, 0), (700, 0), (400, 1), (700, 1)):
        adv = []
        for ppem in range(PMIN, PMAX + 1):
            f = gdi.CreateFontW(-ppem, 0, 0, 0, weight, italic, 0, 0, 0, 0, 0, 0, 0, face)
            old = gdi.SelectObject(hdc, f)
            row = []
            for c in CHARS:
                w = ctypes.c_int()
                assert gdi.GetCharWidth32W(hdc, c, c, ctypes.byref(w))
                row.append(w.value)
            adv.append(row)
            gdi.SelectObject(hdc, old)
            gdi.DeleteObject(f)
        for i in range(len(CHARS)):
            prev = 0
            for row in adv:
                d = row[i] - prev
                out.append(d & 0xFF)
                prev = row[i]
path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "crates", "sw-format", "src", "row_widths.bin")
open(path, "wb").write(zlib.compress(bytes(out), 9))
print(len(out), "->", os.path.getsize(path), "bytes", len(CHARS), "chars")
