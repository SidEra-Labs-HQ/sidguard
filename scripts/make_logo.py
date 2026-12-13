"""Build SidGuard's logo set from the SidEra Labs "S" mark.

Usage: python scripts/make_logo.py <sidera_root>
(<sidera_root> holds both SidGuard/ and the website/ repo, which has the mark and fonts.)
Needs Pillow, fontTools and brotli.
Writes six SVGs into <sidera_root>/SidGuard/assets/.
"""
import base64
import io
import sys
from pathlib import Path

from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.ttLib import TTFont
from PIL import Image

ROOT = Path(sys.argv[1])
OUT = ROOT / "SidGuard" / "assets"
MARK = ROOT / "website" / "assets" / "brand" / "sidera-mark-original-colors-transparent-1024.png"
FONTS = ROOT / "website" / "assets" / "fonts"

BLUE = "#2563EB"
BLUE_LIGHT = "#3B82F6"
SILVER = "#E2E8F0"


def mark_data_uri(width: int = 360) -> tuple[str, float]:
    im = Image.open(MARK).convert("RGBA")
    im = im.crop(im.getbbox())
    ratio = im.height / im.width
    im = im.resize((width, round(width * ratio)), Image.LANCZOS)
    buf = io.BytesIO()
    im.save(buf, "PNG", optimize=True)
    return "data:image/png;base64," + base64.b64encode(buf.getvalue()).decode(), ratio


MARK_URI, MARK_RATIO = mark_data_uri()


def weave_chip(x: float, y: float, s: float, chip_fill: str, border: str) -> str:
    """The SidGuard badge: a shield (blue, edged in silver) on a dark chip."""
    u = s / 100
    shield = (f"M {50 * u:.2f} {17 * u:.2f} L {78 * u:.2f} {27 * u:.2f} L {78 * u:.2f} {49 * u:.2f} "
              f"C {78 * u:.2f} {67 * u:.2f} {66 * u:.2f} {79 * u:.2f} {50 * u:.2f} {85 * u:.2f} "
              f"C {34 * u:.2f} {79 * u:.2f} {22 * u:.2f} {67 * u:.2f} {22 * u:.2f} {49 * u:.2f} "
              f"L {22 * u:.2f} {27 * u:.2f} Z")
    return "\n".join([
        f'<g transform="translate({x:.2f} {y:.2f})">',
        f'<rect x="0" y="0" width="{s:.2f}" height="{s:.2f}" rx="{22 * u:.2f}" '
        f'fill="{chip_fill}" stroke="{border}" stroke-width="{3 * u:.2f}"/>',
        f'<path d="{shield}" fill="{BLUE}" stroke="{SILVER}" stroke-width="{6 * u:.2f}" stroke-linejoin="round"/>',
        f'<path d="M {50 * u:.2f} {27 * u:.2f} L {50 * u:.2f} {76 * u:.2f}" stroke="{SILVER}" stroke-width="{4 * u:.2f}" stroke-linecap="round" opacity="0.55"/>',
        "</g>",
    ])


def mark_group(x: float, y: float, size: float, chip_fill: str, chip_border: str) -> str:
    """The S mark fitted into a size x size square, with the weave chip
    bottom-right (the same spot SidEra AI uses for its "AI" badge)."""
    mw = size * 0.92
    mh = mw * MARK_RATIO
    chip = size * 0.36
    return "\n".join([
        f'<image href="{MARK_URI}" x="{x:.2f}" y="{y + size * 0.04:.2f}" '
        f'width="{mw:.2f}" height="{mh:.2f}"/>',
        weave_chip(x + size - chip, y + size - chip, chip, chip_fill, chip_border),
    ])


def text_path(text_runs: list[tuple[str, str, str]], x: float, baseline: float, px: float) -> tuple[str, float]:
    """Convert (text, weight file, colour) runs to SVG paths. Returns markup and end x."""
    parts = []
    for text, weight, colour in text_runs:
        font = TTFont(FONTS / f"ibm-plex-sans-latin-{weight}-normal.woff2")
        upm = font["head"].unitsPerEm
        scale = px / upm
        cmap = font.getBestCmap()
        gs = font.getGlyphSet()
        hmtx = font["hmtx"]
        d_all = []
        for ch in text:
            gname = cmap[ord(ch)]
            pen = SVGPathPen(gs)
            gs[gname].draw(TransformPen(pen, (scale, 0, 0, -scale, x, baseline)))
            d_all.append(pen.getCommands())
            x += hmtx[gname][0] * scale - px * 0.01  # letter-spacing -.01em, as on the site
        parts.append(f'<path fill="{colour}" d="{" ".join(d_all)}"/>')
    return "\n".join(parts), x


def svg(w: float, h: float, body: str, title: str) -> str:
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w:g} {h:g}" width="{w:g}" height="{h:g}" '
            f'role="img" aria-label="{title}">\n<title>{title}</title>\n{body}\n</svg>\n')


def build() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    light = dict(chip_fill="#0B1220", chip_border=BLUE)
    dark = dict(chip_fill="#0B1220", chip_border=BLUE_LIGHT)

    # Mark only, transparent background.
    (OUT / "logo.svg").write_text(svg(120, 120, mark_group(4, 4, 112, **light), "SidGuard"), encoding="utf-8")
    (OUT / "logo-dark.svg").write_text(svg(120, 120, mark_group(4, 4, 112, **dark), "SidGuard"), encoding="utf-8")

    # App icons: rounded tiles.
    for name, tile, border, opts in [
        ("icon.svg", "#FFFFFF", "#E5E7EB", light),
        ("icon-dark.svg", "#0B0F17", "#1F2937", dark),
    ]:
        body = (f'<rect x="4" y="4" width="504" height="504" rx="112" fill="{tile}" '
                f'stroke="{border}" stroke-width="8"/>\n' + mark_group(72, 72, 368, **opts))
        (OUT / name).write_text(svg(512, 512, body, "SidGuard"), encoding="utf-8")

    # Mark + wordmark: "Sid" semibold, "Weave" light and muted, like "SidEra Labs" on the website.
    for name, ink, muted, opts in [
        ("logo-with-wordmark.svg", "#111827", "#4B5563", light),
        ("logo-with-wordmark-dark.svg", "#F8FAFC", "#94A3B8", dark),
    ]:
        words, end = text_path([("Sid", "600", ink), ("Guard", "300", muted)], 132, 78, 56)
        body = mark_group(10, 10, 100, **opts) + "\n" + words
        width = round(end + 12)
        (OUT / name).write_text(svg(width, 120, body, "SidGuard"), encoding="utf-8")


if __name__ == "__main__":
    build()
    for p in sorted(OUT.glob("*.svg")):
        print(p.name, p.stat().st_size)
