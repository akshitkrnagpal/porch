#!/usr/bin/env python3
"""Rebuild hero.png: python3 assets/screenshots/generate-hero.py

Needs Python 3, ImageMagick and librsvg. Three layers, back to front:
hero-background.jpg (generated art, no text), the headline and commands
typeset here, and menu-bar.png (the real macOS menu capture, with its own
shadow) placed over the art untouched.
"""
import base64
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent
W, H = 1600, 940
# The capture is the menu window with its shadow; the menu itself starts this
# far in from the capture's top-left corner.
MENU_PAD = 150
# Under the right-hand light, which hangs near x=1295 in the art.
MENU_X, MENU_BOTTOM = 1004, 868


def data(path, kind):
    return f'data:image/{kind};base64,' + base64.b64encode(path.read_bytes()).decode()


def size(path):
    out = subprocess.run(['magick', 'identify', '-format', '%w %h', str(path)],
                         check=True, capture_output=True, text=True).stdout
    return [int(n) for n in out.split()]


with tempfile.TemporaryDirectory() as directory:
    work = Path(directory)
    # Fill the frame with the art, cropping what doesn't fit.
    subprocess.run(['magick', str(ROOT / 'hero-background.jpg'), '-resize', f'{W}x{H}^',
                    '-gravity', 'center', '-extent', f'{W}x{H}', '-quality', '90',
                    str(work / 'bg.jpg')], check=True)
    menu_w, menu_h = size(ROOT / 'menu-bar.png')
    # Bottom edge of the menu (not of its shadow) lines up with the commands.
    menu_y = MENU_BOTTOM - menu_h + MENU_PAD
    svg = f'''<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{W}" height="{H}" viewBox="0 0 {W} {H}">
<defs>
  <clipPath id="frame"><rect width="{W}" height="{H}" rx="28"/></clipPath>
  <!-- The lights along the top stay clear; the art darkens toward the text. -->
  <linearGradient id="fall" x1="0" x2="0" y1="0" y2="1">
    <stop offset="0" stop-color="#131210" stop-opacity="0"/>
    <stop offset=".22" stop-color="#131210" stop-opacity="0"/>
    <stop offset=".6" stop-color="#131210" stop-opacity=".45"/>
    <stop offset="1" stop-color="#131210" stop-opacity=".7"/>
  </linearGradient>
</defs>
<g clip-path="url(#frame)">
  <image width="{W}" height="{H}" xlink:href="{data(work / 'bg.jpg', 'jpeg')}"/>
  <rect width="{W}" height="{H}" fill="url(#fall)"/>
</g>
<!-- Porch's mark and name. -->
<g transform="translate(88 232) scale(1.9)" fill="#f08a5d" stroke="#f08a5d">
  <polyline points="2.5,12 12,4 21.5,12" fill="none" stroke-width="2.25" stroke-linecap="round" stroke-linejoin="round"/>
  <circle cx="5.5" cy="17.5" r="2" stroke="none"/><circle cx="12" cy="17.5" r="2" stroke="none"/><circle cx="18.5" cy="17.5" r="2" stroke="none"/>
</g>
<text x="148" y="266" font-family="Menlo, monospace" font-size="34" fill="#f5f2ea">porch</text>
<g font-family="Arial, sans-serif" fill="#f5f2ea">
  <text x="86" y="362" font-size="62" font-weight="700">Your dev servers.</text>
  <text x="86" y="436" font-size="62" font-weight="700">Across your machines.</text>
  <text x="88" y="492" font-size="29" fill="#cfc9bc">Stable URLs, from your terminal or menu bar.</text>
</g>
<!-- One terminal with both commands; its bottom edge meets the menu's. -->
<rect x="88" y="548" width="760" height="320" rx="14" fill="#131210" fill-opacity=".82" stroke="#4a463e" stroke-width="2"/>
<g fill="#4a463e"><circle cx="118" cy="578" r="7"/><circle cx="142" cy="578" r="7"/><circle cx="166" cy="578" r="7"/></g>
<g xml:space="preserve" font-family="Menlo, monospace" font-size="26" fill="#f5f2ea">
  <text x="118" y="648"><tspan fill="#a19c90">$ </tspan>porch run pnpm dev</text>
  <text x="118" y="690" fill="#f4a47e">http://web.localhost</text>
  <text x="118" y="774"><tspan fill="#a19c90">$ </tspan>porch open storybook --peer mac-mini</text>
  <text x="118" y="816" fill="#f4a47e">http://storybook.mac-mini.localhost</text>
</g>
<image x="{MENU_X - MENU_PAD}" y="{menu_y}" width="{menu_w}" height="{menu_h}" xlink:href="{data(ROOT / 'menu-bar.png', 'png')}"/>
</svg>'''
    source = work / 'hero.svg'
    source.write_text(svg)
    subprocess.run(['rsvg-convert', str(source), '-o', str(work / 'hero.png')], check=True)
    # Art makes a far larger PNG than flat colour did; 256 colours keeps it small.
    subprocess.run(['magick', str(work / 'hero.png'), '-dither', 'FloydSteinberg', '-colors', '256',
                    'PNG8:' + str(ROOT / 'hero.png')], check=True)
