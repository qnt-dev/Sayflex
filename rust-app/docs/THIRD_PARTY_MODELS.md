# Third-party translation and speech models

Translation models are not distributed inside the installer. The application
downloads a user-selected pack directly from the pinned upstream revision and
verifies every artifact before installation.

| Catalog entry | Upstream model | Pinned revision | License |
| --- | --- | --- | --- |
| 16 compact English pairs | Firefox Translations v3 base-memory/tiny models | Mozilla Remote Settings records pinned by artifact URL, compressed and expanded byte length, and SHA-256 | MPL-2.0 |
| Fast multilingual | `Qwen/Qwen3.5-4B`, GGUF by `bartowski` | `4168f45a16a1290d65a4ec0fa312ae917a4c15d6` | Apache-2.0 |
| Quality multilingual | `Qwen/Qwen3.5-9B`, GGUF by `bartowski` | `182be2fd6c7bc44887d88a91cb03ff009cc9f549` | Apache-2.0 |
| Hy-MT3 7B | `tencent/Hy-MT3-7B-GGUF` | `4447cb3fa166b0a9b7219fe942a7fa979ac46423` | Apache-2.0 |
| Qingqiu-MT 9B | `WPS-Qingqiu/Qingqiu-MT-9B`, GGUF by `mradermacher` | `f0912f7c759e0da84a5ee0a8e588899b4314ee7d` | Apache-2.0 |
| Hy-MT3 30B | `tencent/Hy-MT3-30B-A3B-GGUF` | `f42e8581c94e4d1b2259d6171fa199a7fae56edd` | Apache-2.0 |

The Hy-MT3 and Qingqiu-MT models are trained only for translation. They receive
the request in the wording of their model cards, translate screen blocks one by
one, and are never used to rewrite text.

The compact catalog provides independent bidirectional packages between
English and Russian, Ukrainian, Spanish, Portuguese (Brazil), German, French,
Italian, Simplified Chinese, Traditional Chinese, Japanese, Korean, Hindi,
Arabic, Polish, Czech, and Turkish. Each package uses the MPL-2.0 `fxtranslate` Rust runtime and Firefox
Translations model artifacts. A package is installed only when the user
chooses it or first requests its language pair, expanded from the upstream
Zstandard payloads, and verified twice: first against the compressed upstream
checksum and then against the expanded-file checksum. Installing one package
does not remove any other package. Neither the models nor an extra Python,
WebAssembly, or MKL runtime is bundled in the SayFlex installer.

- Firefox Translations models: <https://github.com/mozilla/translations>
- fxtranslate: <https://github.com/gregtatum/translations>

Inference uses the official llama.cpp Windows Vulkan archive from release
`b10164`, downloaded from `ggml-org/llama.cpp` and verified before atomic
extraction. llama.cpp is MIT-licensed.

The exact URLs, compressed and installed sizes, and SHA-256 values used by the installer live in
`crates/translation-engine/models/catalog.json`.

## Speech models

Speech models are downloaded in the same way, only when the user chooses one.

| Catalog entry | Upstream model | Pinned revision | License |
| --- | --- | --- | --- |
| Whisper Small, Medium, Large v3 Turbo, Large v3 | OpenAI Whisper, converted by `ggerganov/whisper.cpp` | SHA-256 of each file | MIT |
| NVIDIA Parakeet v3 | `nvidia/parakeet-tdt-0.6b-v3`, ONNX by `istupakov` | `14bad591109f9512ad41f964d38c55b3c5d4a67e` | CC-BY-4.0 |
| Parakeet Ultra | `moondream/parakeet-ultra`, ONNX by `Olicorne`, based on NVIDIA Parakeet v3 | `1024c48eabd5238be40858ec784ddd2c67ab0a5a` | CC-BY-4.0 |

Parakeet consists of four files: encoder, decoder, sound features and
vocabulary. They are one installation in the interface. The model runs through
ONNX Runtime on the processor in every speech program, also in the CUDA and
Vulkan ones. It recognizes 25 European languages. It cannot be told the
language, does not report it, takes no list of names, and does not translate.

The exact URLs, sizes, and SHA-256 values live in
`crates/model-manager/models/catalog.json`.

## Screen OCR bundle

Unlike optional translation packs, the ordinary SayFlex payload includes the
CPU-only `screen-ocr-ppocrv5-mobile-v3.9.2` bundle. The bundle contains one
PP-OCRv5 detector, seven script-family recognizers, and their dictionaries from
RapidOCR. It also contains the [PaddleOCR text-line orientation model](https://huggingface.co/PaddlePaddle/PP-LCNet_x0_25_textline_ori)
in ONNX format from [GreatV/oar-ocr v0.3.0](https://github.com/GreatV/oar-ocr/releases/tag/v0.3.0).
All 16 artifacts use Apache-2.0.

The model catalog pins the byte length and SHA-256 of each file in
`crates/model-manager/src/ocr_catalog.rs`. Publishing verifies those pins and
writes `bundle.verified.json`. OCR runs on the CPU.

The release benchmark drives the packaged `SayFlex.Ocr.exe` through the same
versioned JSON protocol as the desktop. Current measurements and known small
text, Hindi, and raw multi-column limitations are recorded in
`../../docs/evidence/screen-translation-ocr-benchmark.md`.

## Evaluated but not admitted

HY-MT2-1.8B Q4_K_M remains an experiment, not a catalog entry. It used less
memory and was faster than Qwen3.5 4B in the recorded probe, but lost a blank
paragraph boundary and produced a Russian agreement error. The exact revision,
hash, measurements, and rejection are recorded in
`evidence/contextual-translation-resources.md`. No HY-MT2 files are bundled or
retained.

Before publishing a catalog update:

1. Review the model card and license at the exact pinned revision.
2. Verify that commercial redistribution or user-directed download matches the
   intended release channel.
3. Recompute byte lengths and SHA-256 independently.
4. Run an interrupted-download test and both translation directions.
5. Update this notice and any attribution shown by the public download page.
