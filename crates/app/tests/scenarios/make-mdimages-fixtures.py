#!/usr/bin/env python3
"""Fixtures for the mdimages scenario, written into the project folder given as argv[1]:

  pic.png      a 120 x 60 red PNG (relative-path image)
  doc.md       Markdown with a `data:` URI image, the relative one, a remote one and a fenced one
  two.pdf      a two-page PDF (red square on page 1, blue square on page 2)

Standard library only, so the scenario needs nothing installed.
"""
import base64
import struct
import sys
import zlib
from pathlib import Path


def png(width, height, rgb):
    """A solid-colour RGB PNG."""
    row = b"\x00" + bytes(rgb) * width
    raw = row * height

    def chunk(kind, data):
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body) & 0xFFFFFFFF)

    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(raw))
        + chunk(b"IEND", b"")
    )


def pdf(pages):
    """A PDF with one filled square per page; `pages` is a list of 'r g b' fill colours."""
    objects = []  # bodies, object number = index + 1
    kids = " ".join(f"{3 + 2 * i} 0 R" for i in range(len(pages)))
    objects.append("<< /Type /Catalog /Pages 2 0 R >>")
    objects.append(f"<< /Type /Pages /Kids [{kids}] /Count {len(pages)} >>")
    for i, fill in enumerate(pages):
        content = f"{fill} rg 40 40 120 120 re f"
        objects.append(
            f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents {4 + 2 * i} 0 R /Resources << >> >>"
        )
        objects.append(f"<< /Length {len(content)} >>\nstream\n{content}\nendstream")
    out = b"%PDF-1.4\n"
    offsets = []
    for number, body in enumerate(objects, start=1):
        offsets.append(len(out))
        out += f"{number} 0 obj\n{body}\nendobj\n".encode()
    xref = len(out)
    out += f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode()
    for offset in offsets:
        out += f"{offset:010} 00000 n \n".encode()
    out += f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    return out


def main():
    project = Path(sys.argv[1])
    (project / "pic.png").write_bytes(png(120, 60, (200, 30, 30)))
    data = base64.b64encode(png(200, 100, (30, 90, 200))).decode()
    (project / "two.pdf").write_bytes(pdf(["1 0 0", "0 0 1"]))
    (project / "doc.md").write_text(
        "# Pictures\n\n"
        f"![embedded](data:image/png;base64,{data})\n\n"
        "![relative](pic.png)\n\n"
        "![remote](https://example.com/logo.png)\n\n"
        "```\n![fenced](nothing.png)\n```\n\n"
        "The end of the document.\n"
    )


main()
