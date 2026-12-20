"""Square fallback thumbnails for TIDAL's personalized feeds."""
from io import BytesIO

from PIL import Image, ImageDraw, ImageFont, ImageOps


SIZE = 1280
PALETTES = [('#403222', '#efb76d'), ('#3c3829', '#ecda99'), ('#402821', '#e78069'),
            ('#403f2c', '#f6eca1'), ('#41332c', '#f8bd98'), ('#302b43', '#cfb0ef'),
            ('#253843', '#9cdbed'), ('#432d39', '#f4aac7')]


def render(art, photos):
    kind = art['kind']
    number = art.get('number', 1)
    if kind == 'mix':
        bg, ink = PALETTES[(number-1) % len(PALETTES)]
    elif kind == 'new-release':
        bg, ink = '#26413d', '#b7f5c6'
    elif kind == 'discovery':
        bg, ink = '#352e2a', '#f9d69a'
    else:
        bg, ink = '#263744', '#a3e1f4'
    # Layout coordinates use a 640-unit square; rasterize at full resolution.
    scale = SIZE // 640
    image = Image.new('RGB', (SIZE, SIZE), bg)
    draw = ImageDraw.Draw(image, 'RGBA')

    def diamond(x, y, radius, color):
        x, y, radius = x*scale, y*scale, radius*scale
        draw.polygon([(x, y-radius), (x+radius, y), (x, y+radius), (x-radius, y)], fill=color)

    for row in range(17):
        for col in range(17):
            if kind == 'new-release':
                if abs(col-6) <= row and (col+row) % 2 == 0 and col+row <= 24:
                    diamond(20+col*36, 84+row*36, 19, ink if row == col-6 and row < 4 else ink+'37')
            elif (row+col) % 2 == 0 and 4 <= row+col <= 12 and col < 8 and row < 7:
                diamond(4+col*64, 58+row*64, 12, ink if (row*3+col) % 7 == 0 else ink+'32')

    if kind == 'mix':
        half = SIZE // 2
        for i, data in enumerate(photos):
            if not data:
                continue
            try:
                with Image.open(BytesIO(data), formats=['JPEG','PNG','WEBP']) as src:
                    if src.width * src.height > 4096**2:
                        continue
                    tile = ImageOps.fit(src.convert('RGB'), (half, half))
            except (OSError, ValueError, Image.DecompressionBombError):
                continue
            image.paste(tile, (i%2*half, i//2*half))
        for y in range(SIZE):
            opacity = 78 + int(146 * max(0, (y/scale-395)/245))
            draw.line((0,y,SIZE-1,y), fill=bg+f'{opacity:02x}')
        font = ImageFont.load_default(size=72*scale)
        draw.text((44*scale, 572*scale), 'My Mix', font=font, anchor='lm', fill=ink, stroke_width=2*scale)
        x = 90*scale + round(font.getlength('My Mix'))
        draw.ellipse((x-35*scale,537*scale,x+35*scale,607*scale), fill=ink)
        badge = ImageFont.load_default(size=(48 if number < 10 else 38)*scale)
        draw.text((x,572*scale), str(number), font=badge, anchor='mm', fill=bg, stroke_width=scale)
    else:
        title = {'discovery':'My Daily\nDiscovery', 'new-release':'My New\nArrivals', 'daily':'Daily\nMixes'}[kind]
        draw.multiline_text((44*scale, 586*scale), title, anchor='ld', font=ImageFont.load_default(size=78*scale),
                            spacing=12*scale, fill=ink, stroke_width=2*scale)
    for x, y in [(526,58), (554,58), (582,58), (554,86)]:
        diamond(x, y, 13, ink)
    output = BytesIO()
    image.save(output, 'JPEG', quality=90)
    return output.getvalue()
