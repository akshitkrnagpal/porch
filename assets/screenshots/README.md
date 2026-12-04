# README demo image

`menu-bar.png` is a real macOS capture of Porch 0.10.0 (with the accent-colored switch from #59) with demo data:
web, api and docs on this device; storybook and admin on a paired Mac mini.
The demo's proxy settings use port 80. `menu-bar-icon.png` is the actual Porch
status item captured with that menu open. No personal desktop content is included.

`hero.png` has three layers. `hero-background.jpg` is generated art (OpenAI image
generation, through Codex) with no text in it: a porch ceiling with three hanging
lights. The headline and commands are typeset over it by the generator; they are
illustrative, not captured terminal output, and are also available as copyable
text in the main README. The menu capture goes on top untouched, with its own shadow.

To rebuild on macOS with Python 3, ImageMagick and librsvg installed:

```sh
python3 assets/screenshots/generate-hero.py
```

The generator contains the layout, text and colors. It reads the menu capture's
size, so a new capture of a different height still lines up; `MENU_PAD` is the
shadow margin around the menu in that capture. The image is 1600 × 940, reduced
to 256 colors, and displayed at 800 pixels wide in the README.
