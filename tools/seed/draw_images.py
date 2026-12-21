#!/usr/bin/env python3
"""Draw the demo article pictures in tools/seed/images/ (needs Pillow; the seed itself does not).

Every picture is drawn here from boxes, cylinders and text: product sketches of machines, assemblies
and parts, typographic book covers and stationery. Nothing is taken from photos, logos or trademarks.
The fonts are DejaVu (free licence). Run again after changing a drawing:

    python3 tools/seed/draw_images.py
"""
import math
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

OUT = Path(__file__).with_name("images")
S = 3  # drawn at three times the size, then scaled down for smooth edges
FONTS = Path("/usr/share/fonts/truetype/dejavu")
BACKGROUND = (241, 243, 245)
STEEL, DARK, GLASS = (176, 184, 194), (72, 80, 92), (196, 222, 236)
ORANGE, GREEN, BLUE, YELLOW, RED = (226, 132, 52), (62, 132, 96), (52, 102, 160), (232, 190, 64), (196, 64, 56)


def shade(color, factor):
    return tuple(max(0, min(255, round(c * factor))) for c in color)


class Sketch:
    def __init__(self, width=400, height=300, background=BACKGROUND):
        self.image = Image.new("RGB", (width * S, height * S), background)
        self.draw = ImageDraw.Draw(self.image)

    def poly(self, points, color, outline=None):
        self.draw.polygon([(x * S, y * S) for x, y in points], fill=color,
                          outline=outline or shade(color, 0.7), width=S)

    def box(self, x, y, w, h, d, color):
        """A box with its front face at (x, y, w, h) and depth d drawn up and to the right."""
        dx, dy = d * 0.6, -d * 0.4
        self.poly([(x, y), (x + dx, y + dy), (x + w + dx, y + dy), (x + w, y)], shade(color, 1.15))
        self.poly([(x + w, y), (x + w + dx, y + dy), (x + w + dx, y + h + dy), (x + w, y + h)], shade(color, 0.8))
        self.poly([(x, y), (x + w, y), (x + w, y + h), (x, y + h)], color)

    def rect(self, x, y, w, h, color, radius=0):
        self.draw.rounded_rectangle([x * S, y * S, (x + w) * S, (y + h) * S], radius=radius * S, fill=color,
                                    outline=shade(color, 0.7), width=S)

    def cylinder(self, x, y, w, h, color, upright=True):
        """A cylinder whose top ellipse spans x..x+w at y (upright) or lying with its face at x."""
        if upright:
            e = w * 0.28
            self.rect(x, y, w, h, shade(color, 0.92))
            self.draw.ellipse([x * S, (y + h - e / 2) * S, (x + w) * S, (y + h + e / 2) * S],
                              fill=shade(color, 0.92), outline=shade(color, 0.65), width=S)
            self.rect(x + 1, y, w - 2, h, shade(color, 0.92))
            self.draw.ellipse([x * S, (y - e / 2) * S, (x + w) * S, (y + e / 2) * S], fill=shade(color, 1.15),
                              outline=shade(color, 0.7), width=S)
        else:
            e = h * 0.36
            self.rect(x, y, w, h, shade(color, 0.92))
            self.draw.ellipse([(x - e / 2) * S, y * S, (x + e / 2) * S, (y + h) * S], fill=shade(color, 1.12),
                              outline=shade(color, 0.7), width=S)

    def circle(self, x, y, r, color, outline=None):
        self.draw.ellipse([(x - r) * S, (y - r) * S, (x + r) * S, (y + r) * S], fill=color,
                          outline=outline or shade(color, 0.7), width=S)

    def line(self, points, color, width):
        self.draw.line([(x * S, y * S) for x, y in points], fill=color, width=round(width * S), joint="curve")
        for x, y in points:
            self.draw.ellipse([(x - width / 2) * S, (y - width / 2) * S, (x + width / 2) * S, (y + width / 2) * S],
                              fill=color)

    def text(self, xy, value, size, color, bold=False, serif=False, anchor="la"):
        name = ("DejaVuSerif" if serif else "DejaVuSans") + ("-Bold" if bold else "") + ".ttf"
        font = ImageFont.truetype(str(FONTS / name), size * S)
        self.draw.text((xy[0] * S, xy[1] * S), value, font=font, fill=color, anchor=anchor)
        return font.getlength(value) / S

    def floor(self, y=262):
        self.draw.ellipse([40 * S, (y - 10) * S, 360 * S, (y + 14) * S], fill=shade(BACKGROUND, 0.93))

    def save(self, name):
        small = self.image.resize((self.image.width // S, self.image.height // S), Image.LANCZOS)
        small.quantize(64, method=Image.MEDIANCUT, dither=Image.Dither.NONE).save(OUT / f"{name}.png", optimize=True)


# Machines: a housing with a window and a control panel, plus what the family does.
def housing(s, x=70, y=90, w=200, h=160, d=60, color=(232, 234, 236), accent=GREEN):
    s.floor()
    s.box(x, y, w, h, d, color)
    s.rect(x + 14, y + 16, w - 70, h - 60, GLASS, 4)
    s.rect(x + w - 44, y + 18, 30, 44, DARK, 3)
    for i, c in enumerate((GREEN, YELLOW, RED)):
        s.circle(x + w - 36 + i * 8, y + 74, 3, c)
    s.rect(x, y + h - 14, w, 14, accent)
    return x + 14, y + 16, w - 70, h - 60


def machine(index):
    s = Sketch()
    if index == 0:  # pick-and-place cell: a gantry with a gripper behind glass
        wx, wy, ww, wh = housing(s)
        s.rect(wx + 8, wy + 10, ww - 16, 8, STEEL)
        s.rect(wx + 50, wy + 18, 10, 40, DARK)
        s.rect(wx + 44, wy + 58, 22, 8, ORANGE)
        s.rect(wx + 20, wy + wh - 18, 30, 14, YELLOW)
    elif index == 1:  # palletizer: a column with an arm over a pallet of boxes
        s.floor()
        s.box(70, 230, 140, 18, 50, (176, 132, 84))
        for row, col in ((0, 0), (0, 1), (0, 2), (1, 0), (1, 1)):
            s.box(78 + col * 42, 196 - row * 34, 40, 34, 40, (214, 172, 112))
        s.box(250, 70, 34, 180, 30, ORANGE)
        s.rect(130, 76, 150, 16, DARK)
        s.rect(140, 92, 14, 40, STEEL)
        s.rect(128, 132, 38, 10, ORANGE)
    elif index == 2:  # case packer: boxes leave on a conveyor
        housing(s, x=50, w=180)
        s.box(230, 206, 130, 14, 40, STEEL)
        for i in range(2):
            s.box(244 + i * 54, 176, 38, 30, 30, (214, 172, 112))
    elif index == 3:  # labeling machine: bottles pass a label roll
        s.floor()
        s.box(40, 200, 300, 26, 50, (232, 234, 236))
        s.rect(40, 226, 300, 26, GREEN)
        for i in range(5):
            s.cylinder(60 + i * 56, 140, 30, 60, BLUE)
            s.rect(60 + i * 56, 166, 30, 18, (250, 250, 250))
        s.box(150, 60, 70, 60, 30, DARK)
        s.circle(185, 90, 22, (250, 250, 250))
        s.circle(185, 90, 8, STEEL)
    elif index == 4:  # flow wrapper: a long machine with a film reel
        s.floor()
        s.box(30, 150, 320, 80, 50, (232, 234, 236))
        s.rect(30, 216, 320, 14, GREEN)
        s.circle(120, 120, 34, (236, 236, 236))
        s.circle(120, 120, 12, STEEL)
        for i in range(3):
            s.rect(200 + i * 46, 160, 38, 22, YELLOW, 8)
        s.rect(60, 165, 100, 40, GLASS, 4)
    elif index == 5:  # screw assembly station: a spindle above a fixture
        wx, wy, ww, wh = housing(s)
        s.rect(wx + 50, wy, 12, 50, DARK)
        s.rect(wx + 53, wy + 50, 6, 22, STEEL)
        s.rect(wx + 30, wy + wh - 16, 52, 12, ORANGE)
    elif index == 6:  # portal milling machine: a gantry over the table
        s.floor()
        s.box(50, 200, 280, 40, 70, (210, 214, 220))
        s.box(80, 70, 26, 140, 26, BLUE)
        s.box(270, 70, 26, 140, 26, BLUE)
        s.box(80, 60, 216, 26, 26, BLUE)
        s.box(176, 86, 30, 60, 20, DARK)
        s.rect(187, 146, 8, 24, STEEL)
        s.box(140, 184, 100, 16, 40, (190, 196, 204))
    elif index == 7:  # laser marking station: a head with a red beam
        wx, wy, ww, wh = housing(s, color=(220, 224, 230), accent=DARK)
        s.rect(wx + 40, wy + 4, 34, 22, DARK)
        s.line([(wx + 57, wy + 26), (wx + 57, wy + wh - 14)], RED, 2.5)
        s.rect(wx + 32, wy + wh - 14, 50, 10, STEEL)
    elif index == 8:  # conveyor line on legs with boxes
        s.floor()
        for x in (60, 170, 280):
            s.rect(x, 190, 10, 66, DARK)
        s.box(40, 168, 290, 22, 60, STEEL)
        s.rect(40, 168, 290, 6, DARK)
        for i in range(3):
            s.box(70 + i * 90, 126, 50, 42, 40, (214, 172, 112))
    elif index == 9:  # vision inspection cell: camera and ring light
        wx, wy, ww, wh = housing(s, color=(232, 234, 236), accent=BLUE)
        s.rect(wx + 44, wy + 4, 26, 26, DARK, 3)
        s.circle(wx + 57, wy + 40, 12, (250, 250, 210))
        s.circle(wx + 57, wy + 40, 5, DARK)
        s.rect(wx + 20, wy + wh - 16, 74, 10, STEEL)
    elif index == 10:  # dosing and filling unit: a tank over bottles
        s.floor()
        s.box(50, 190, 280, 40, 50, (232, 234, 236))
        s.rect(50, 216, 280, 14, GREEN)
        s.cylinder(150, 50, 80, 80, STEEL)
        for i in range(3):
            s.rect(162 + i * 24, 130, 8, 30, DARK)
            s.cylinder(156 + i * 24 - 2, 162, 20, 28, (120, 170, 210))
    else:  # robotic welding cell: a robot arm over a table, sparks
        s.floor()
        s.box(200, 200, 130, 30, 50, DARK)
        s.cylinder(80, 210, 60, 36, ORANGE)
        s.line([(110, 212), (130, 120), (210, 100), (240, 170)], ORANGE, 18)
        s.circle(130, 120, 11, shade(ORANGE, 0.8))
        s.circle(210, 100, 9, shade(ORANGE, 0.8))
        s.line([(240, 170), (250, 190)], DARK, 6)
        for dx, dy in ((14, -6), (18, 6), (6, 14), (-6, 12)):
            s.line([(252, 194), (252 + dx, 194 + dy)], YELLOW, 2)
    s.save(f"machine-{index:02d}")


# Assemblies of the demo machines (tools/seed/demo_structure.py) and bought-in parts.
def part(name):
    s = Sketch()
    s.floor(250)
    if name == "frame":
        for x, y in ((90, 110), (260, 110)):
            s.box(x, y, 16, 130, 16, STEEL)
        s.box(90, 100, 186, 16, 70, STEEL)
        s.box(90, 210, 186, 14, 70, STEEL)
    elif name == "drive":
        s.cylinder(80, 110, 120, 90, BLUE, upright=False)
        s.box(200, 120, 90, 80, 50, DARK)
        s.cylinder(290, 150, 40, 22, STEEL, upright=False)
        s.box(110, 92, 50, 18, 30, DARK)
    elif name == "cabinet":
        s.box(110, 40, 150, 210, 50, (222, 226, 230))
        s.line([(185, 46), (185, 244)], shade((222, 226, 230), 0.8), 1.5)
        s.rect(236, 130, 8, 30, DARK, 2)
        s.rect(130, 60, 40, 24, (250, 250, 250), 2)
        s.circle(140, 110, 6, GREEN)
        s.circle(160, 110, 6, RED)
    elif name == "guard":
        s.box(60, 70, 280, 170, 20, YELLOW)
        for x in range(80, 330, 36):
            s.line([(x, 84), (x, 226)], shade(YELLOW, 0.75), 2)
        s.rect(76, 84, 250, 142, (*GLASS,))
        for x in range(90, 330, 30):
            s.line([(x, 90), (x - 10, 220)], (230, 240, 248), 1)
    elif name == "gearbox":
        s.cylinder(110, 120, 110, 100, STEEL, upright=False)
        s.cylinder(220, 145, 70, 50, shade(STEEL, 0.9), upright=False)
        s.cylinder(290, 160, 40, 20, DARK, upright=False)
        s.rect(80, 210, 80, 14, DARK)
    elif name == "axis":
        s.box(40, 160, 320, 30, 40, STEEL)
        s.rect(40, 168, 320, 6, DARK)
        s.box(160, 120, 80, 40, 40, BLUE)
        s.cylinder(340, 150, 40, 40, DARK, upright=False)
    elif name == "gripper":
        s.box(150, 70, 100, 70, 40, STEEL)
        s.rect(160, 140, 24, 80, DARK)
        s.rect(216, 140, 24, 80, DARK)
        s.rect(160, 210, 30, 14, ORANGE)
        s.rect(210, 210, 30, 14, ORANGE)
    elif name == "pneumatics":
        s.box(80, 150, 240, 40, 40, STEEL)
        for i in range(6):
            s.box(90 + i * 38, 100, 30, 50, 30, BLUE)
            s.circle(105 + i * 38, 118, 5, DARK)
    elif name == "column":
        s.box(170, 40, 60, 210, 40, ORANGE)
        s.box(120, 120, 160, 24, 40, DARK)
        s.box(100, 232, 200, 18, 60, DARK)
    elif name == "conveyor":
        for x in (80, 300):
            s.rect(x, 180, 10, 66, DARK)
        s.box(60, 150, 260, 30, 70, STEEL)
        for x in range(70, 320, 22):
            s.line([(x, 152), (x + 30, 132)], shade(STEEL, 0.8), 2)
        s.box(140, 110, 90, 40, 60, (176, 132, 84))
    elif name == "motor":
        s.cylinder(90, 100, 150, 110, DARK, upright=False)
        for y in range(110, 205, 14):
            s.line([(110, y), (230, y)], shade(DARK, 1.2), 2)
        s.cylinder(240, 145, 50, 20, STEEL, upright=False)
        s.box(140, 78, 50, 22, 30, DARK)
    elif name == "servo":
        s.box(130, 90, 110, 110, 50, DARK)
        s.cylinder(240, 135, 50, 20, STEEL, upright=False)
        s.box(150, 68, 40, 22, 26, ORANGE)
    elif name == "sensor":
        s.cylinder(120, 135, 180, 34, STEEL, upright=False)
        for x in range(150, 290, 10):
            s.line([(x, 136), (x, 168)], shade(STEEL, 0.8), 1)
        s.cylinder(100, 140, 22, 24, BLUE, upright=False)
        s.line([(300, 152), (340, 170), (360, 200)], DARK, 6)
        s.circle(130, 144, 3, YELLOW)
    elif name == "light-curtain":
        for x in (110, 270):
            s.box(x, 40, 26, 200, 20, YELLOW)
            for y in range(56, 232, 16):
                s.circle(x + 13, y, 3, RED)
        for y in range(56, 232, 32):
            s.line([(140, y), (268, y)], (240, 180, 170), 1)
    elif name == "cylinder":
        s.cylinder(80, 135, 200, 50, STEEL, upright=False)
        s.cylinder(280, 152, 80, 16, (220, 222, 226), upright=False)
        s.rect(90, 128, 26, 64, DARK)
        s.rect(256, 128, 26, 64, DARK)
    elif name == "valve":
        s.box(130, 130, 150, 60, 40, DARK)
        s.box(160, 80, 70, 50, 30, BLUE)
        s.cylinder(110, 150, 20, 20, STEEL, upright=False)
        s.cylinder(280, 150, 30, 20, STEEL, upright=False)
    elif name == "plc":
        s.rect(60, 110, 280, 10, STEEL)
        for i, c in enumerate((DARK, (220, 224, 228), (220, 224, 228), (220, 224, 228), (220, 224, 228))):
            s.box(70 + i * 50, 90, 46, 140, 30, c)
            s.circle(84 + i * 50, 106, 3, GREEN)
        s.rect(80, 140, 26, 40, (52, 58, 66))
    elif name == "hmi":
        s.box(90, 60, 220, 150, 20, DARK)
        s.rect(104, 72, 192, 120, (210, 232, 244))
        s.rect(114, 82, 80, 30, BLUE)
        s.rect(204, 82, 80, 30, GREEN)
        s.rect(114, 122, 170, 12, STEEL)
        s.rect(114, 142, 120, 12, STEEL)
    elif name == "rail":
        s.box(40, 180, 320, 20, 40, STEEL)
        s.line([(50, 184), (350, 184)], shade(STEEL, 0.7), 2)
        s.box(150, 140, 90, 40, 46, BLUE)
        for x in (60, 120, 270, 330):
            s.circle(x, 190, 4, DARK)
    elif name == "screw":
        s.cylinder(150, 70, 70, 40, DARK)
        s.rect(172, 64, 26, 10, shade(DARK, 0.5), 2)
        s.rect(165, 110, 40, 130, STEEL)
        for y in range(130, 238, 8):
            s.line([(165, y), (205, y - 5)], shade(STEEL, 0.75), 1.5)
    elif name == "power-supply":
        s.box(110, 70, 160, 170, 40, (220, 224, 228))
        for x in range(124, 260, 12):
            s.line([(x, 90), (x, 130)], shade((220, 224, 228), 0.75), 3)
        s.rect(124, 200, 132, 22, DARK)
        s.circle(140, 160, 5, GREEN)
    elif name == "belt":
        s.draw.rounded_rectangle([60 * S, 110 * S, 340 * S, 200 * S], radius=45 * S, outline=DARK, width=14 * S)
        s.circle(105, 155, 36, STEEL)
        s.circle(295, 155, 36, STEEL)
        s.circle(105, 155, 8, DARK)
        s.circle(295, 155, 8, DARK)
    elif name == "bearing":
        s.circle(200, 150, 90, STEEL)
        s.circle(200, 150, 70, shade(STEEL, 0.8))
        for i in range(10):

            angle = i * math.pi / 5
            s.circle(200 + 58 * math.cos(angle), 150 + 58 * math.sin(angle), 10, (230, 232, 236))
        s.circle(200, 150, 44, STEEL)
        s.circle(200, 150, 30, BACKGROUND)
    s.save(f"part-{name}")


# Book covers: title, author and publisher of tools/seed/bookstore.py on a plain pattern.
BOOKS = {
    "BUCH-1001": ("Der stille Hafen", "Erika Beispiel", "Verlag Lindenblatt", (38, 84, 124), "waves"),
    "BUCH-1002": ("Sommer am Kanal", "Jonas Muster", "Verlag Lindenblatt", (232, 176, 72), "sun"),
    "BUCH-1003": ("Die Uhr im Turm", "Petra Probe", "Kranich Verlag", (40, 40, 48), "clock"),
    "BUCH-1004": ("Nebel über Altstadt", "Max Mustermann", "Kranich Verlag", (96, 112, 124), "roofs"),
    "BUCH-1005": ("Der kleine Bär und der Mond", "Anna Beispiel", "Wolkenhaus Kinderbuch", (34, 52, 96), "moon"),
    "BUCH-1006": ("Fünf Freunde im Garten", "Lena Probe", "Wolkenhaus Kinderbuch", (120, 172, 92), "flowers"),
    "BUCH-1007": ("Brot backen für Anfänger", "Tom Beispiel", "Verlag Lindenblatt", (196, 144, 92), "wheat"),
    "BUCH-1008": ("Wege durch den Schwarzwald", "Clara Muster", "Kranich Verlag", (36, 82, 60), "hills"),
}


def wrap(s, text, size, width):
    lines, line = [], ""
    for word in text.split():
        trial = f"{line} {word}".strip()
        if line and s.text((-999, -999), trial, size, (0, 0, 0), bold=True, serif=True) > width:
            lines.append(line)
            line = word
        else:
            line = trial
    return lines + [line]


def cover(sku):
    title, author, publisher, color, motif = BOOKS[sku]
    s = Sketch(240, 360, color)
    light = shade(color, 1.45) if sum(color) < 300 else shade(color, 0.7)
    ink = (250, 248, 240) if sum(color) < 400 else (40, 36, 32)
    if motif == "waves":
        for y in range(230, 330, 18):
            s.draw.arc([-40 * S, y * S, 120 * S, (y + 40) * S], 200, 340, fill=light, width=3 * S)
            s.draw.arc([100 * S, y * S, 280 * S, (y + 40) * S], 200, 340, fill=light, width=3 * S)
    elif motif == "sun":
        s.circle(170, 270, 46, (250, 226, 150), outline=(250, 226, 150))
        s.rect(0, 296, 240, 64, (72, 132, 168))
    elif motif == "clock":
        s.circle(120, 260, 50, (236, 228, 210))
        s.line([(120, 260), (120, 226)], (40, 40, 48), 4)
        s.line([(120, 260), (146, 270)], (40, 40, 48), 4)
    elif motif == "roofs":
        for i, x in enumerate(range(-10, 240, 50)):
            s.poly([(x, 330), (x + 25, 280 - i % 2 * 20), (x + 50, 330)], light)
        s.rect(0, 330, 240, 30, shade(color, 0.8))
    elif motif == "moon":
        s.circle(170, 250, 34, (246, 232, 170), outline=(246, 232, 170))
        s.circle(186, 240, 30, color, outline=color)
        for x, y in ((40, 230), (80, 290), (120, 220), (60, 320)):
            s.circle(x, y, 3, (246, 232, 170))
    elif motif == "flowers":
        for x, y, c in ((50, 290, RED), (110, 260, YELLOW), (170, 300, (240, 240, 240)), (200, 250, RED)):
            s.line([(x, y), (x, 360)], shade(color, 0.6), 4)
            s.circle(x, y, 14, c)
            s.circle(x, y, 5, (250, 220, 100))
    elif motif == "wheat":
        for x in (80, 120, 160):
            s.line([(x, 340), (x, 240)], (250, 236, 200), 3)
            for y in range(244, 300, 12):
                s.draw.ellipse([(x - 10) * S, y * S, (x - 1) * S, (y + 10) * S], fill=(250, 236, 200))
                s.draw.ellipse([(x + 1) * S, y * S, (x + 10) * S, (y + 10) * S], fill=(250, 236, 200))
    else:
        s.poly([(0, 300), (70, 240), (140, 290), (240, 230), (240, 360), (0, 360)], light)
        s.poly([(0, 330), (90, 290), (180, 330), (240, 300), (240, 360), (0, 360)], shade(color, 0.7))
    y = 46
    for line in wrap(s, title, 22, 200):
        s.text((20, y), line, 22, ink, bold=True, serif=True)
        y += 30
    s.text((20, y + 8), author, 13, ink)
    s.text((20, 22), publisher.upper(), 9, ink)
    s.save(f"book-{sku.lower()}")


def stationery(name):
    s = Sketch()
    s.floor(250)
    if name == "pen":
        s.line([(80, 200), (300, 110)], BLUE, 16)
        s.line([(80, 200), (64, 207)], STEEL, 8)
        s.line([(250, 128), (276, 140)], STEEL, 4)
    elif name == "fountain-pen":
        s.line([(80, 210), (290, 100)], (32, 32, 36), 20)
        s.poly([(80, 210), (60, 228), (72, 202)], (214, 180, 96))
        s.line([(110, 194), (130, 184)], (214, 180, 96), 20)
        for i in range(3):
            s.rect(250 + i * 30, 190, 16, 50, BLUE, 6)
    elif name == "notebook":
        s.box(110, 60, 160, 200, 14, RED)
        s.rect(110, 60, 14, 200, shade(RED, 0.8))
        s.rect(150, 100, 90, 30, (250, 246, 236), 3)
        s.line([(258, 66), (258, 266)], (40, 40, 40), 2)
    elif name == "calendar":
        s.box(100, 50, 200, 210, 10, (250, 250, 250))
        s.rect(100, 50, 200, 40, (72, 132, 168))
        s.text((200, 62), "2027", 18, (250, 250, 250), bold=True, anchor="ma")
        for row in range(5):
            for col in range(7):
                s.rect(112 + col * 26, 104 + row * 30, 20, 22, (234, 238, 242) if (row + col) % 6 else (250, 214, 160))
    else:  # gift card with envelope
        s.box(80, 110, 220, 130, 10, (236, 226, 206))
        s.poly([(80, 110), (190, 180), (300, 110)], (222, 210, 186))
        s.rect(140, 60, 170, 104, (122, 59, 46), 8)
        s.text((225, 98), "Gutschein", 18, (250, 240, 220), bold=True, serif=True, anchor="ma")
        s.line([(150, 140), (300, 140)], (214, 180, 96), 3)
    s.save(f"stationery-{name}")


PARTS = ("frame", "drive", "cabinet", "guard", "gearbox", "axis", "gripper", "pneumatics", "column", "conveyor",
         "motor", "servo", "sensor", "light-curtain", "cylinder", "valve", "plc", "hmi", "rail", "screw",
         "power-supply", "belt", "bearing")
STATIONERY = ("pen", "fountain-pen", "notebook", "calendar", "gift-card")


if __name__ == "__main__":
    OUT.mkdir(exist_ok=True)
    for index in range(12):
        machine(index)
    for name in PARTS:
        part(name)
    for sku in BOOKS:
        cover(sku)
    for name in STATIONERY:
        stationery(name)
