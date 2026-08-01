"""Генерирует assets/icon.ico: два монитора и стрелка курсора между ними."""

from pathlib import Path
from PIL import Image, ImageDraw

SIZE = 256
OUT_DIR = Path(__file__).parent


def lerp(a, b, t):
    return tuple(int(a[i] + (b[i] - a[i]) * t) for i in range(3))


def rounded_rect(draw, box, radius, fill, outline=None, width=1):
    draw.rounded_rectangle(box, radius=radius, fill=fill, outline=outline, width=width)


def draw_monitor(draw, x, y, w, h, screen_color, frame_color):
    frame = (x, y, x + w, y + h)
    rounded_rect(draw, frame, radius=10, fill=frame_color)
    pad = 7
    screen = (x + pad, y + pad, x + w - pad, y + h - pad - 10)
    rounded_rect(draw, screen, radius=5, fill=screen_color)
    # ножка монитора
    stand_w = w * 0.22
    cx = x + w / 2
    draw.rectangle((cx - stand_w / 2, y + h - 6, cx + stand_w / 2, y + h + 10), fill=frame_color)
    draw.rectangle((x + w * 0.18, y + h + 10, x + w * 0.82, y + h + 16), fill=frame_color)


def build_base():
    img = Image.new("RGBA", (SIZE, SIZE), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)

    top = (0x2E, 0x5B, 0xFF)
    bottom = (0x8A, 0x3F, 0xFB)
    steps = 256
    for i in range(steps):
        t = i / (steps - 1)
        color = lerp(top, bottom, t)
        y0 = int(SIZE * i / steps)
        y1 = int(SIZE * (i + 1) / steps) + 1
        draw.rectangle((0, y0, SIZE, y1), fill=color)

    mask = Image.new("L", (SIZE, SIZE), 0)
    mask_draw = ImageDraw.Draw(mask)
    mask_draw.rounded_rectangle((0, 0, SIZE - 1, SIZE - 1), radius=56, fill=255)
    background = Image.new("RGBA", (SIZE, SIZE), (0, 0, 0, 0))
    background.paste(img, (0, 0), mask)
    draw = ImageDraw.Draw(background)

    screen_color = (0xEA, 0xF1, 0xFF, 255)
    frame_color = (0x14, 0x1B, 0x3C, 255)
    mon_w, mon_h = 78, 56

    left_x, mon_y = 26, 78
    right_x = SIZE - 26 - mon_w
    draw_monitor(draw, left_x, mon_y, mon_w, mon_h, screen_color, frame_color)
    draw_monitor(draw, right_x, mon_y, mon_w, mon_h, screen_color, frame_color)

    # двойная стрелка между экранами — передача управления
    arrow_y = mon_y + mon_h / 2 - 5
    ax0 = left_x + mon_w - 6
    ax1 = right_x + 6
    line_color = (255, 255, 255, 255)
    draw.line((ax0 + 10, arrow_y, ax1 - 10, arrow_y), fill=line_color, width=6)
    draw.polygon([(ax1 - 10, arrow_y - 12), (ax1 + 8, arrow_y), (ax1 - 10, arrow_y + 12)],
                fill=line_color)
    draw.polygon([(ax0 + 10, arrow_y - 12), (ax0 - 8, arrow_y), (ax0 + 10, arrow_y + 12)],
                fill=line_color)

    # курсор поверх правого экрана
    cursor_x = right_x + mon_w * 0.42
    cursor_y = mon_y + mon_h * 0.38
    cursor = [
        (cursor_x, cursor_y),
        (cursor_x, cursor_y + 30),
        (cursor_x + 8, cursor_y + 22),
        (cursor_x + 13, cursor_y + 32),
        (cursor_x + 18, cursor_y + 29),
        (cursor_x + 13, cursor_y + 19),
        (cursor_x + 22, cursor_y + 17),
    ]
    draw.polygon(cursor, fill=frame_color, outline=(255, 255, 255, 255))

    return background


def main():
    OUT_DIR.mkdir(exist_ok=True)
    base = build_base()
    base.save(OUT_DIR / "icon.png")

    sizes = [16, 24, 32, 48, 64, 128, 256]
    base.save(OUT_DIR / "icon.ico",
              sizes=[(s, s) for s in sizes])
    print("Готово:", OUT_DIR / "icon.ico")


if __name__ == "__main__":
    main()
