#!/usr/bin/env python3
"""Draws the Quick Start chapter's diagrams (docs/manual/images/00-*.png).

PNG rather than SVG or Mermaid, so they show the same on GitHub and in the
PDF (pandoc's LaTeX route can't take SVG without extra tools). Needs
Pillow and the DejaVu fonts. Run from anywhere:

    python3 scripts/manual-diagrams.py
"""

from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

OUT = Path(__file__).resolve().parent.parent / "docs" / "manual" / "images"
S = 2  # drawn at 2x for sharp text; coordinates below are in 1x units

FONT = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"
BOLD = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"

BG = "#ffffff"
FG = "#16202a"
MUTED = "#586776"
LINE = "#9aa7b4"
BOX = "#f3f5f7"
BOX_EDGE = "#c4ccd5"
ACCENT = "#0b6e8a"
ACCENT_SOFT = "#e0eff4"
GREY_PILL = "#e4e7eb"
WARN = "#a33a1f"


def font(size, bold=False):
    return ImageFont.truetype(BOLD if bold else FONT, size * S)


class Canvas:
    def __init__(self, w, h):
        self.img = Image.new("RGB", (w * S, h * S), BG)
        self.d = ImageDraw.Draw(self.img)

    def box(self, x, y, w, h, fill=BOX, edge=BOX_EDGE, r=10, width=1.5, dash=False):
        if dash:
            self.dashed_rect(x, y, w, h, edge)
            return
        self.d.rounded_rectangle(
            [x * S, y * S, (x + w) * S, (y + h) * S], r * S, fill=fill, outline=edge, width=int(width * S)
        )

    def dashed_rect(self, x, y, w, h, colour):
        for a, b in (((x, y), (x + w, y)), ((x + w, y), (x + w, y + h)), ((x + w, y + h), (x, y + h)), ((x, y + h), (x, y))):
            self.dashed_line(a, b, colour)

    def text(self, x, y, s, size=12, bold=False, colour=FG, anchor="la"):
        self.d.text((x * S, y * S), s, font=font(size, bold), fill=colour, anchor=anchor)

    def pill(self, cx, cy, s, size=13, fill=ACCENT, colour="#ffffff", bold=True, pad=10):
        f = font(size, bold)
        l, t, r, b = self.d.textbbox((0, 0), s, font=f, anchor="lt")
        w, h = (r - l) / S + 2 * pad, (b - t) / S + pad
        self.d.rounded_rectangle(
            [(cx - w / 2) * S, (cy - h / 2) * S, (cx + w / 2) * S, (cy + h / 2) * S], h / 2 * S, fill=fill
        )
        self.d.text((cx * S, cy * S), s, font=f, fill=colour, anchor="mm")

    def line(self, a, b, colour=LINE, width=2.5):
        self.d.line([a[0] * S, a[1] * S, b[0] * S, b[1] * S], fill=colour, width=int(width * S))

    def dashed_line(self, a, b, colour=LINE, width=2, dash=7, gap=5):
        (x0, y0), (x1, y1) = a, b
        length = ((x1 - x0) ** 2 + (y1 - y0) ** 2) ** 0.5
        if length == 0:
            return
        ux, uy = (x1 - x0) / length, (y1 - y0) / length
        pos = 0.0
        while pos < length:
            end = min(pos + dash, length)
            self.line((x0 + ux * pos, y0 + uy * pos), (x0 + ux * end, y0 + uy * end), colour, width)
            pos = end + gap

    def label_on_line(self, cx, cy, s, size=11):
        f = font(size)
        l, t, r, b = self.d.textbbox((cx * S, cy * S), s, font=f, anchor="mm")
        self.d.rectangle([l - 4 * S, t - 3 * S, r + 4 * S, b + 3 * S], fill=BG)
        self.d.text((cx * S, cy * S), s, font=f, fill=MUTED, anchor="mm")

    def save(self, name):
        self.img.save(OUT / name, optimize=True)


def on_a_computer():
    c = Canvas(860, 330)
    c.text(20, 18, "hpsdr-rs on your computer, with any radio on the network", 15, True)

    # The computer.
    c.box(20, 60, 230, 150)
    c.text(135, 80, "Your computer", 14, True, anchor="mt")
    c.text(135, 102, "Windows, Linux, macOS", 11, colour=MUTED, anchor="mt")
    c.text(135, 118, "or a Raspberry Pi", 11, colour=MUTED, anchor="mt")
    c.pill(135, 160, "hpsdr-rs")
    c.text(135, 188, "screen, mouse, speakers, mic", 10, colour=MUTED, anchor="mt")

    # The switch.
    c.box(320, 115, 120, 50, r=6)
    c.text(380, 128, "Network", 12, True, anchor="mt")
    c.text(380, 145, "switch / router", 10, colour=MUTED, anchor="mt")

    # The radios.
    c.box(520, 50, 320, 95)
    c.text(540, 64, "ANAN, Hermes, Hermes Lite 2 ...", 13, True)
    c.text(540, 88, "Protocol 1 or 2, over Ethernet", 11, colour=MUTED)
    c.text(540, 106, "Nothing to install on the radio.", 11, colour=MUTED)

    c.box(520, 165, 320, 140)
    c.text(540, 179, "ANAN G2 or G2 Ultra", 13, True)
    c.text(540, 203, "Its own Raspberry Pi runs p2app,", 11, colour=MUTED)
    c.text(540, 221, "as it does out of the box.", 11, colour=MUTED)
    c.pill(600, 258, "p2app", fill=GREY_PILL, colour=FG)
    c.text(650, 250, "Don't run hpsdr-rs", 11, True, colour=WARN)
    c.text(650, 266, "on the G2 as well.", 11, True, colour=WARN)

    # Cables.
    c.line((250, 140), (320, 140))
    c.label_on_line(285, 140, "Ethernet", 10)
    c.line((440, 140), (480, 140))
    c.line((480, 97), (480, 235))
    c.line((480, 97), (520, 97))
    c.line((480, 235), (520, 235))
    c.save("00-quick-start-computer.png")


def on_the_g2():
    c = Canvas(860, 400)
    c.text(20, 18, "hpsdr-rs on the G2's own Raspberry Pi, in place of p2app", 15, True)

    # The G2's case.
    c.box(20, 50, 520, 330, fill="#fbfcfd", edge=FG, r=12, width=2)
    c.text(40, 64, "ANAN G2 or G2 Ultra", 14, True)

    # Its Pi.
    c.box(40, 100, 220, 140)
    c.text(150, 114, "Its Raspberry Pi", 13, True, anchor="mt")
    c.pill(150, 162, "hpsdr-rs")
    c.text(150, 190, "p2app stopped", 11, colour=MUTED, anchor="mt")
    c.line((105, 196), (195, 196), colour=MUTED, width=1.2)
    c.text(150, 212, "(only one can have the FPGA)", 10, colour=MUTED, anchor="mt")

    # The radio itself.
    c.box(320, 100, 200, 140)
    c.text(420, 114, "The radio", 13, True, anchor="mt")
    c.text(420, 140, "FPGA, ADCs, PA", 11, colour=MUTED, anchor="mt")
    c.text(420, 180, "speaker, headphones,", 11, colour=MUTED, anchor="mt")
    c.text(420, 196, "mic and PTT jacks", 11, colour=MUTED, anchor="mt")

    c.line((260, 170), (320, 170), colour=ACCENT, width=3)
    c.label_on_line(290, 152, "XDMA", 10)
    c.label_on_line(290, 188, "(PCIe)", 10)

    # What's plugged into the Pi.
    c.box(40, 270, 220, 90)
    c.text(150, 282, "Front panel", 12, True, anchor="mt")
    c.text(150, 302, "G2 V1: GPIO and I2C", 10, colour=MUTED, anchor="mt")
    c.text(150, 318, "G2 Ultra: its serial panel", 10, colour=MUTED, anchor="mt")
    c.text(150, 336, "Settings -> Controller", 10, colour=ACCENT, anchor="mt")
    c.line((150, 240), (150, 270))

    c.box(320, 270, 200, 90)
    c.text(420, 282, "Screen, keyboard,", 12, True, anchor="mt")
    c.text(420, 300, "mouse", 12, True, anchor="mt")
    c.text(420, 322, "its built-in display,", 10, colour=MUTED, anchor="mt")
    c.text(420, 338, "or a monitor", 10, colour=MUTED, anchor="mt")
    c.line((230, 240), (230, 255))
    c.line((230, 255), (420, 255))
    c.line((420, 255), (420, 270))

    # Optional remote use.
    c.box(600, 140, 240, 170, edge=LINE, dash=True)
    c.text(720, 154, "Optional: another", 12, True, anchor="mt")
    c.text(720, 172, "computer, phone or tablet", 12, True, anchor="mt")
    c.text(720, 198, "web browser (web client)", 10, colour=MUTED, anchor="mt")
    c.text(720, 214, "hpsdr-remote", 10, colour=MUTED, anchor="mt")
    c.text(720, 230, "WSJT-X, loggers: TCI, CAT,", 10, colour=MUTED, anchor="mt")
    c.text(720, 246, "rigctl", 10, colour=MUTED, anchor="mt")
    c.text(720, 272, "No hpsdr-rs needed here.", 11, True, colour=WARN, anchor="mt")
    c.dashed_line((230, 100), (230, 86))
    c.dashed_line((230, 86), (720, 86))
    c.dashed_line((720, 86), (720, 140))
    c.label_on_line(640, 86, "network", 10)
    c.save("00-quick-start-g2.png")


if __name__ == "__main__":
    on_a_computer()
    on_the_g2()
    print("wrote", OUT / "00-quick-start-computer.png", "and", OUT / "00-quick-start-g2.png")
