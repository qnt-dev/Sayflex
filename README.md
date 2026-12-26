# SayFlex

SayFlex is a local-first Windows utility for voice dictation, selected-text
translation, and RU/EN keyboard-layout correction. The current Rust/Slint
release candidate is version **0.8.18**.

Audio, local speech recognition, layout correction, and installed translation
models run on the user's computer by default. Optional cloud providers remain
off until the user supplies credentials and enables them.

## Features

- Hold `Ctrl + Alt + Space` to dictate into the currently focused application.
- Press `Ctrl + Alt + V` to insert the newest successful dictation.
- Press `Ctrl + Alt + R` to have a language model rewrite the selected text or
  the last dictation as clear written text: a local one, or a model of OpenAI,
  Anthropic, Google or another OpenAI-compatible service with your own key.
- Teach dictation your names and terms, and leave hesitations such as “um” out
  of the text.
- Turn audio and video files into text or subtitles on this computer.
- Press `Ctrl + Alt + F` to translate selected text.
- Press `Ctrl + Alt + G` to freeze the desktop, select a region, recognize its
  text locally, and show the translation either as text or on the captured
  image.
- Press `Ctrl + Alt + K` to correct the keyboard layout of selected text.
- Use the standalone Quick translation window for pasted text.
- Choose verified local Whisper and Qwen model packs or configure optional
  cloud speech, translation and rewriting providers.
- Remove installed local model packs from Settings to recover disk space.
- Use CUDA, Vulkan, or CPU speech backends, with automatic verified fallback.
- Keep dictation and translation history locally, or disable and clear it.
- Correct or explicitly confirm screen translations to build a personal,
  context-aware glossary. Ordinary translation and Copy never add entries.
- Inspect aggregate and per-feature CPU, RAM, GPU and VRAM use on Resources;
  resident engines can be released and load again automatically on next use.

Global shortcuts are configurable in Settings. A conflicting replacement does
not discard the previous working shortcut.

## Privacy and downloads

The installer does not bundle multi-gigabyte model files. The first-run screen
asks before downloading the recommended local Whisper model, and translation
models are downloaded only after an explicit choice in Settings. Every model
and local runtime download is pinned and verified by byte length and SHA-256.

An installed copy asks GitHub once a day whether a newer version exists. This
can be switched off under Settings → About. A new version is downloaded and
installed only on request.

Cloud speech, translation and rewriting are separate provider lists. They are
disabled by default, and the application explains when audio or text may leave the device.
Provider keys are protected with Windows DPAPI for the current user.

See [Security and privacy](rust-app/SECURITY.md) for the complete data-handling
and trust-boundary description.

## Download

SayFlex for Windows 10/11 (x64) is published on the
[Releases](https://github.com/qnt-dev/Sayflex/releases) page, with the SHA-256
of each installer. See the [changelog](CHANGELOG.md) for changes in the release
candidate and earlier versions.

The installer is not code-signed yet, so Windows SmartScreen may warn about an
unknown publisher. Do not treat files from a local `dist` directory as an
official release.

## Code signing policy

Free code signing through [SignPath.io](https://about.signpath.io/) with a
certificate by the [SignPath Foundation](https://signpath.org/) has been
requested. What is signed, by whom and how is described in the
[code signing policy](rust-app/CODE_SIGNING_POLICY.md); data handling is
described in the [privacy policy](rust-app/PRIVACY.md).

## Build and test

The maintained application lives in `rust-app`. The older C# implementation in
the repository root is retained for history and is not a build dependency of
SayFlex.

```powershell
cd rust-app
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
./scripts/check-ui-translations.ps1
./scripts/build-installer.ps1
```

Building the universal installer also requires the Windows C++ toolchain, LLVM,
the pinned CUDA/Vulkan build prerequisites, and Inno Setup. The release scripts
refuse dirty source trees, record the exact Git commit and dependency lock hash,
and validate the staged payload before packaging.

Architecture, Windows integration fixtures, and release commands are documented
in [rust-app/README.md](rust-app/README.md). The Store hand-off is documented in
[rust-app/docs/MICROSOFT_STORE_SUBMISSION.md](rust-app/docs/MICROSOFT_STORE_SUBMISSION.md).

## License

SayFlex-owned source files are available under the [MIT License](LICENSE),
except the user interface program `SayFlex.exe`
([`rust-app/apps/desktop`](rust-app/apps/desktop)), which is licensed under the
[GNU General Public License version 3](rust-app/apps/desktop/LICENSE)
(GPL-3.0-only) because it is built with [Slint](https://slint.dev/) under that
license. The input host and the speech, translation and OCR workers are
MIT-licensed.

Third-party components and optional downloaded models keep their respective
licenses; see [third-party notices](rust-app/THIRD_PARTY_NOTICES.md) and
[model licenses](rust-app/docs/THIRD_PARTY_MODELS.md).
