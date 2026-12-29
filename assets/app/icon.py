"""Draws icon.ico and icon.png. Run it with Pillow installed: python assets/app/icon.py"""

from pathlib import Path

from PIL import Image, ImageDraw

SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256]
TOP, BOTTOM = (0x5B, 0x9B, 0xFF), (0x24, 0x4F, 0xC9)
WHITE, SHADE, PLAY = (255, 255, 255, 255), (0xC4, 0xD8, 0xFF, 255), (0x22, 0xC5, 0x7A, 255)


def draw(size: int) -> Image.Image:
    # Drawn larger and reduced, for smooth edges.
    n = size * 8
    u = n / 64
    small = size < 32

    def box(x0, y0, x1, y1):
        return [x0 * u, y0 * u, x1 * u, y1 * u]

    ramp = Image.new("RGBA", (1, n))
    for y in range(n):
        t = y / n
        ramp.putpixel((0, y), tuple(round(a + (b - a) * t) for a, b in zip(TOP, BOTTOM)) + (255,))
    mask = Image.new("L", (n, n))
    ImageDraw.Draw(mask).rounded_rectangle(box(1, 1, 63, 63), 14 * u, fill=255)
    image = Image.new("RGBA", (n, n))
    image.paste(ramp.resize((n, n)), (0, 0), mask)
    blue = Image.new("RGBA", (n, n))
    blue.paste(ramp.resize((n, n)))
    d = ImageDraw.Draw(image)

    # The cylinder, with gaps that show the background. Fewer of them when there is no room.
    left, right, tilt = 13, 47, 5.5
    d.rectangle(box(left, 16, right, 48), fill=WHITE)
    d.ellipse(box(left, 48 - tilt, right, 48 + tilt), fill=WHITE)
    gaps = Image.new("L", (n, n))
    g = ImageDraw.Draw(gaps)
    width = round((4.5 if small else 2.6) * u)
    for y in ([32] if small else [27, 37.5]):
        g.arc(box(left - 1, y - tilt, right + 1, y + tilt), 0, 180, fill=255, width=width)
    image.paste(blue, (0, 0), gaps)
    d.ellipse(box(left, 16 - tilt, right, 16 + tilt), fill=WHITE if small else SHADE)

    # Run.
    r = 15 if small else 13
    x, y = 46, 46
    edge = 3
    ring = Image.new("L", (n, n))
    ImageDraw.Draw(ring).ellipse(box(x - r - edge, y - r - edge, x + r + edge, y + r + edge), fill=255)
    clipped = Image.new("L", (n, n))
    clipped.paste(ring, (0, 0), mask)
    image.paste(blue, (0, 0), clipped)
    d.ellipse(box(x - r, y - r, x + r, y + r), fill=PLAY)
    k = r / 13
    d.polygon([((x + dx * k) * u, (y + dy * k) * u) for dx, dy in [(-4, -7), (-4, 7), (7.5, 0)]], fill=WHITE)
    return image.resize((size, size), Image.LANCZOS)


if __name__ == "__main__":
    images = [draw(size) for size in SIZES]
    images[-1].save(Path(__file__).with_name("icon.png"))
    images[-1].save(
        Path(__file__).with_name("icon.ico"), sizes=[(s, s) for s in SIZES], append_images=images[:-1]
    )
