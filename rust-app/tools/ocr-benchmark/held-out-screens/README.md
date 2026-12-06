# Held-out screen OCR pilot

Five public application screenshots were selected independently of the shipped OCR fixtures and SayFlex's saved captures. The references were manually transcribed from the crops before any OCR measurement. Use different examples when developing or tuning OCR rules.

All cases use automatic language detection. The set covers English, Spanish, Russian with an English heading, and Japanese with Latin shortcut letters. It includes a form, an icon grid, a document with table lines, and two dark menus. The crops retain the source pixel size. The screen scaling at capture time is unknown. This small, non-random set supports per-case OCR comparisons. It cannot establish general OCR quality, behavior at a known Windows scale, or accuracy of translated text placement.

## Image provenance

The original images and these cropped PNGs are available under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/). The crops were saved as RGB PNGs with source metadata removed. Each crop uses `(left, top, right, bottom)` pixel coordinates with exclusive right and bottom edges.

| Fixture | Creator and source license | Original file | Crop | Original SHA-256 |
| --- | --- | --- | --- | --- |
| `kde-virtual-desktop-options.png` | Nate Graham, [KDE System Settings](https://commons.wikimedia.org/w/index.php?title=File:Kde-system-settings.png&oldid=946085835) | [PNG](https://upload.wikimedia.org/wikipedia/commons/6/6e/Kde-system-settings.png) | `(320, 585, 980, 711)` | `8230fa38831b7f781088d0bfefc4b3288daf2ebab1428506e5584dff2f7a8c84` |
| `ubuntu-hardware-settings.png` | Jaod98, [Ubuntu system settings in Spanish](https://commons.wikimedia.org/w/index.php?title=File:Ubuntu_14.04_system_settings_(Spanish).png&oldid=1213520604) | [PNG](https://upload.wikimedia.org/wikipedia/commons/b/b6/Ubuntu_14.04_system_settings_%28Spanish%29.png) | `(6, 217, 847, 448)` | `88f9f5afce4dfc0041a8a6f53db1e8684b322f75f14ccbe5af348a89b1665963` |
| `writer-document-table.png` | Yanpas, [LibreOffice Writer with Cyrillic text](https://commons.wikimedia.org/w/index.php?title=File:LibreOffice_Writer_screenshot_showing_a_table_(Cyrillic).png&oldid=911862471) | [PNG](https://upload.wikimedia.org/wikipedia/commons/1/19/LibreOffice_Writer_screenshot_showing_a_table_%28Cyrillic%29.png) | `(79, 173, 878, 467)` | `2bd55708228352eb52d007e7f40abb0c0953a34e67a3253d98d1b9cc0c1dd395` |
| `mediawiki-dark-appearance.png` | Jon (WMF), [Vector 2022 appearance menu](https://commons.wikimedia.org/w/index.php?title=File:Screenshot_of_Vector_2022_appearance_menu_with_dark_mode_enabled.png&oldid=1217285399) | [PNG](https://upload.wikimedia.org/wikipedia/commons/6/62/Screenshot_of_Vector_2022_appearance_menu_with_dark_mode_enabled.png) | `(0, 0, 230, 132)` | `f4e6849e64c3d88f33efa4e1c231a7dedaf4791932732a433a9690b5c24d65ac` |
| `inkscape-japanese-menu.png` | すじにくシチュー, [Inkscape with a new document in Japanese](https://commons.wikimedia.org/w/index.php?title=File:Inkscape_1-3_new_file_japanese.png&oldid=933785215) | [PNG](https://upload.wikimedia.org/wikipedia/commons/4/4f/Inkscape_1-3_new_file_japanese.png) | `(0, 8, 803, 68)` | `f1677825194970bbe2aadc6e84cc44abd777d5ff4266f05c88bda2b20abd8b9d` |

The local manifest records the SHA-256 of each distributed crop. Its text follows top-to-bottom reading order, with left-to-right labels within each row. Wrapped labels in the Ubuntu grid are kept together. Menu labels include their visible shortcut letters. Icons, borders, and cursor marks are excluded from the reference text.

## Measurement

From the repository root, use a `sayflex-ocr-benchmark.exe` built from the evaluated application's revision, the matching packaged `SayFlex.Ocr.exe`, and its verified `screen-ocr-ppocrv5-mobile-v3.9.2` bundle. Set `$benchmark`, `$worker`, and `$bundle` to their paths. Use the same manifest and model files for each comparable run.

```powershell
$fixtureRoot = 'rust-app/tools/ocr-benchmark/held-out-screens'
$manifest = Join-Path $fixtureRoot 'manifest.json'
$output = Join-Path $env:TEMP "sayflex-ocr-held-out-$([Guid]::NewGuid().ToString('N')).jsonl"
$cases = (Get-Content -Raw -Encoding UTF8 $manifest | ConvertFrom-Json).fixtures
foreach ($case in $cases) {
    $image = Join-Path $fixtureRoot $case.file
    if ((Get-FileHash -LiteralPath $image).Hash -ne $case.sha256) {
        throw "Unexpected OCR fixture bytes in $image"
    }
}
$arguments = @(
    '--measure-worker-quality', '--manifest', $manifest, '--ocr-worker', $worker,
    '--ocr-bundle', $bundle, '--output-jsonl', $output
)
& $benchmark @arguments
if ($LASTEXITCODE -ne 0) { throw 'OCR measurement failed.' }
Get-Content -Encoding UTF8 $output | ForEach-Object { $_ | ConvertFrom-Json } |
    Format-Table fixture, normalized_char_distance, word_recall, word_precision
```

Use all five rows and keep the JSONL with the candidate revision, benchmark and manifest SHA-256, and bundle identity. The tool records the worker and image hashes. The top-level `normalized_char_distance`, `word_recall` and `word_precision` measure reconstructed text. A different reading order on grid content can raise CER while token recall stays high. Use CER for the Japanese case, where whitespace is less informative. The JSONL contains metrics without reference or recognized strings.

Use `raw_worker_accuracy` for comparisons with the archival raw OCR measurement. `raw_character_error_rate` compares the reference with the worker's emitted lines joined by LF in their original order. It counts Unicode character edits, including case, punctuation and whitespace. `whitespace_folded_raw_character_error_rate` collapses whitespace runs in both strings to single spaces and trims surrounding whitespace. `token_recall` and `token_precision` count exact whitespace-delimited tokens and preserve repeated occurrences.

## Reconstruction geometry and delivery

The KDE form, Writer page, and MediaWiki menu have reference visual rows. The annotation follows the reading order. Each rectangle encloses the visible text of one visual row, with icons, input outlines and table lines excluded when locating the glyphs. The text areas were identified from the PNGs independently of worker output. Within those areas, pixel luminance below 145 on light backgrounds and above 125 on the dark menu bounds the glyphs. The manifest stores the resulting exclusive right and bottom coordinates as fractions of the crop width and height.

Each output row now separates these stages:

- `raw_worker_accuracy` scores the emitted OCR text before reconstruction.
- `raw_worker_geometry` scores the raw worker line rectangles before reconstruction.
- `reconstructed_text_accuracy` scores the paragraph text and reports the number of visual rows and paragraphs. The previous top-level text scores remain available with the same meaning.
- `reconstructed_geometry` scores the reconstructed visual rows. Both geometry measurements accept intersection-over-union of at least 0.30. They start with stronger overlaps and reassign existing pairs when that allows more rows to match. A reference and a detection can each match once. Recall is measured over reference rows and precision over observed rows. Mean IoU covers matched rows, and reading order is reported when at least two rows match. Empty or out-of-crop detections are counted separately.
- `rendered_delivery.status` is `not_measured`. These measurements stop before translation placement and rendering. Layout at known Windows scale settings needs a separate evaluation with the result view and its text measurement backend.

The Ubuntu grid and Inkscape menu keep their text references. Their visual-row geometry is labeled `not_annotated` because shared vertical positions and wrapped labels make a single row rectangle an ambiguous reference. The added annotations leave all five crop hashes and text references unchanged, so the raw OCR scores remain comparable to the prior manifest.
