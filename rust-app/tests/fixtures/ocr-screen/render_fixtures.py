"""Render the immutable OCR benchmark corpus with the Windows text stack.

The checked-in PNG files are the benchmark input. This script exists only so
their origin can be audited and repeated on the release machine. It never runs
as part of the product build.
"""

from __future__ import annotations

import html
import json
import pathlib
import subprocess
import tempfile


ROOT = pathlib.Path(__file__).resolve().parent
MANIFEST = ROOT / "manifest.json"
EDGE_CANDIDATES = (
    pathlib.Path(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
    pathlib.Path(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
)


def edge_path() -> pathlib.Path:
    for candidate in EDGE_CANDIDATES:
        if candidate.is_file():
            return candidate
    raise SystemExit("Microsoft Edge was not found; corpus was not modified")


def fixture_html(fixture: dict[str, str]) -> tuple[str, int, int]:
    category = fixture["category"]
    dark = category == "dark"
    background = "#111317" if dark else "#f3f5f7"
    foreground = "#f5f6f8" if dark else "#111317"
    width, height, size = 1000, 180, 46
    direction = "rtl" if fixture["language"] == "ar" else "ltr"
    body = html.escape(fixture["expected"])

    if category == "small":
        width, height, size = 840, 120, 15
    elif category == "columns":
        width, height, size = 1100, 320, 36
        body = (
            '<div class="columns"><div>Left one<br>Left two</div>'
            '<div>Right one<br>Right two</div></div>'
        )
    elif category == "blank":
        width, height, size = 840, 180, 40
        body = ""

    document = f"""<!doctype html>
<meta charset="utf-8">
<style>
  * {{ box-sizing: border-box; }}
  html, body {{ width: {width}px; height: {height}px; margin: 0; overflow: hidden; }}
  body {{
    display: flex; align-items: center; justify-content: center;
    background: {background}; color: {foreground};
    font-family: "{fixture['font']}"; font-size: {size}px;
    font-weight: 400; line-height: 1.35; text-rendering: geometricPrecision;
  }}
  .text {{ white-space: pre; direction: {direction}; unicode-bidi: plaintext; }}
  .columns {{ display: grid; grid-template-columns: 1fr 1fr; gap: 160px; width: 82%; }}
  .columns > div {{ line-height: 1.75; }}
</style>
<div class="text" lang="{fixture['language']}">{body}</div>
"""
    return document, width, height


def main() -> None:
    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    edge = edge_path()
    with tempfile.TemporaryDirectory(prefix="sayflex-ocr-fixtures-") as temp_dir:
        temp = pathlib.Path(temp_dir)
        for fixture in manifest["fixtures"]:
            if fixture["category"] == "screen-orientation":
                # Preserve the original case images. Their bytes are pinned by
                # the shipped OCR gate and are not produced by the Edge renderer.
                if not (ROOT / fixture["file"]).is_file():
                    raise RuntimeError(f"Missing pinned orientation fixture {fixture['file']}")
                continue
            if fixture["category"] == "screen-small":
                render_small_screen(fixture)
                continue
            if fixture["category"] == "screen-recovery":
                render_recovery_screen(fixture)
                continue
            if fixture["category"] in {"screen-language", "screen-low-contrast", "screen-protected"}:
                render_text_screen(fixture)
                continue
            if fixture["category"] == "screen-decorative":
                render_faint_icons(fixture)
                continue
            document, width, height = fixture_html(fixture)
            source = temp / f"{fixture['file']}.html"
            source.write_text(document, encoding="utf-8")
            output = ROOT / fixture["file"]
            subprocess.run(
                [
                    str(edge),
                    "--headless=new",
                    "--hide-scrollbars",
                    "--disable-gpu",
                    "--force-device-scale-factor=1",
                    f"--window-size={width},{height}",
                    f"--screenshot={output}",
                    source.as_uri(),
                ],
                check=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            if not output.is_file():
                raise RuntimeError(f"Edge did not create {output}")


def render_small_screen(fixture: dict) -> None:
    # Derive the same tiny text from the checked-in Segoe UI raster. The
    # physical glyph height is nine pixels in a 3840 × 2160 desktop selection.
    from PIL import Image

    with Image.open(ROOT / "light-en.png") as original:
        original = original.convert("RGB")
        background = original.getpixel((0, 0))
        patch = original.crop((191, 64, 809, 130))
    patch = patch.resize((124, 13), Image.Resampling.LANCZOS)
    patch = Image.blend(Image.new("RGB", patch.size, background), patch, fixture["contrast"])
    desktop = Image.new("RGB", (3840, 2160), background)
    for row in range(fixture["rows"]):
        desktop.paste(patch, (2113, 943 + 26 * row))
    desktop.save(ROOT / fixture["file"], compress_level=3)


def render_recovery_screen(fixture: dict) -> None:
    from PIL import Image, ImageDraw, ImageFont

    background = (243, 245, 247)
    desktop = Image.new("RGB", (3840, 2160), background)
    for text, (size, contrast, x, y) in zip(fixture["expected"].splitlines(), fixture["labels"], strict=True):
        tile = Image.new("RGB", (141, 50), background)
        color = tuple(round(channel + (18 - channel) * contrast) for channel in background)
        font = ImageFont.truetype(r"C:\Windows\Fonts\segoeui.ttf", size)
        ImageDraw.Draw(tile).text((35, 17), text, fill=color, font=font)
        desktop.paste(tile, (x, y))
    desktop.save(ROOT / fixture["file"], compress_level=3)


def render_text_screen(fixture: dict) -> None:
    from PIL import Image, ImageDraw, ImageFont

    paper, ink = fixture["colors"]
    left, top = fixture["origin"]
    desktop = Image.new("RGB", tuple(fixture.get("dimensions", [1000, 600])), (paper,) * 3)
    font = ImageFont.truetype(r"C:\Windows\Fonts\segoeui.ttf", fixture["font_size"])
    draw = ImageDraw.Draw(desktop)
    step = fixture.get("line_step", fixture["font_size"] + 9)
    for row, text in enumerate(fixture["expected"].splitlines()):
        draw.text((left, top + row * step), text, fill=(ink,) * 3, font=font)
    desktop.save(ROOT / fixture["file"], compress_level=3)


def render_faint_icons(fixture: dict) -> None:
    from PIL import Image, ImageDraw

    desktop = Image.new("L", (1000, 600), 247)
    draw = ImageDraw.Draw(desktop)
    for x in range(276, 349, 18):
        draw.polygon(
            [(x, 285), (x + 5, 289), (x + 5, 294), (x, 297), (x - 5, 294), (x - 5, 289)],
            fill=235,
        )
    desktop.save(ROOT / fixture["file"], compress_level=3)


if __name__ == "__main__":
    main()
