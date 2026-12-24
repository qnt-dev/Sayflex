# SayFlex release checklist

Use this checklist only with the exact installer named in the smoke evidence.
Close every older SayFlex instance before installing or launching the candidate,
because both builds own the same global shortcuts and tray identity.

## Before packaging

- Run `pwsh -File rust-app/scripts/check-ui-translations.ps1`.
- Run `cargo test --workspace --no-fail-fast` from `rust-app`.
- Run `cargo clippy --workspace --all-targets -- -D warnings` from `rust-app`.
- Run `cargo fmt --all -- --check` from `rust-app`.
- Confirm the support destination is the approved HTTPS URL, or build without
  `SAYFLEX_SUPPORT_URL` so the support action stays hidden.
- Run `cargo deny --locked check` from `rust-app`.
- The package job runs the installer maintenance, locale, and NVIDIA test-channel
  suites before building the candidate. Provision Windows PowerShell with Pester
  3.4.0 and Inno Setup 6 on the release runner. The suites use temporary payloads
  and test directories, and the candidate still needs the checks below.
- Public packaging uses `-PublicRelease`. The local and origin tags for the version
  in `rust-app/Cargo.toml` must both point to the commit being packaged. Record the
  published commit. Public packaging stages a fresh payload.
- Public Windows builds currently use the unsigned route. Enable the
  `SAYFLEX_REQUIRE_SIGNATURE` repository variable and provide an approved
  Authenticode certificate when switching to signed releases.
- The build records tool versions in `build-manifest.json`. CI archives the eight PDBs
  in a separate symbols artifact named with the matching installer commit.

To repeat a toolchain selection, set the `SAYFLEX_TOOLCHAIN_VERSIONS` repository
variable for a tag build, or the environment variable of the same name locally.
Use a JSON object with exact values copied from the approved manifest's
`toolchain` object. You can pin a subset. A pin mismatch stops packaging
before it changes the staging directory. With no pins the scripts use the runner's
configured tools or their existing discovery defaults.

For side-by-side installations, select the Visual Studio installation with
`SAYFLEX_VS_INSTALLATION`, its Ninja with `SAYFLEX_NINJA`, and the Inno compiler
with `SAYFLEX_ISCC`. Set `CMAKE` to the desired CMake executable and set
`CUDA_PATH` and `VULKAN_SDK` to their SDK directories. The build uses the selected
Visual Studio instance's default MSVC toolset. The manifest records the toolset,
compiler and Windows SDK versions. For Inno Setup, use `inno_setup_sha256` and
`inno_setup_engine_sha256` when present. Some Inno binaries report no usable
version. These pins verify toolchain inputs. A separate comparison of output
hashes is needed to verify byte-for-byte reproduction.

## Installed interaction matrix

Record every row separately in witnessed smoke evidence. Use `BLOCKED` or
`NOT_RUN` when it was not actually observed; never turn an unavailable test
into a pass.

| Check id | Witnessed result |
| --- | --- |
| `dictation_editor` | Dictation reaches an editor once. |
| `dictation_browser` | A long dictation reaches an editable browser field as one complete insertion. Repeat with a distinct marker already on the clipboard and a temporarily slow target. The field receives only the dictated text, once. |
| `dictation_terminal` | Dictation reaches the supported terminal path once. |
| `clipboard_delayed_image_firefox` | After a real insertion, Firefox remains responsive and receives the exact pre-existing image after the witnessed delay. |
| `clipboard_delayed_image_telegram` | After a real insertion, Telegram remains responsive and receives the exact pre-existing image after the witnessed delay. |
| `translation_popup` | Selected-text success or terminal error opens at the selection anchor. In Telegram Desktop, select part of a disposable message and use the configured selected-text shortcut. Verify the translation and clipboard restoration. In Chrome, translate an English headline with a hyphenated age in automatic and fixed English-to-Russian modes. Verify a Russian result in both modes. |
| `translation_orig` | ORIG displays the original text correctly. |
| `translation_dual` | DUAL displays the paired original and translation. |
| `translation_pin_resize` | A pinned popup remains usable after resize. |
| `translation_multi_pin` | Multiple pinned popups keep independent content and position. |
| `translation_click_away` | An unpinned popup dismisses on click-away. |
| `translation_quota_fallback` | A typed quota failure names the provider and a later provider still completes the translation. |
| `translation_bad_key` | A rejected credential produces the localized credential action. |
| `translation_no_providers` | An entirely disabled provider list produces the localized no-provider state. |
| `translation_timeout` | An unavailable or timed-out provider produces its localized retry state. |
| `translation_unsupported_pair` | An unsupported language pair produces its localized terminal state. |
| `translation_empty_source` | Empty input is rejected locally without a provider request. |
| `translation_ctrl_enter` | `Ctrl+Enter` starts exactly the same command as the Translate button. |
| `translation_copy` | The icon action copies the displayed result exactly once. |
| `translation_swap` | The icon action swaps direction and fields without stale state. |
| `microphone_switch` | Changing the input device keeps subsequent dictation functional. |
| `provider_fallback` | Provider order and fallback match the configured rows. |
| `settings_wheel_touchpad_rail` | Wheel, touchpad, and scroll rail remain responsive on every long settings page. |
| `recording_visuals` | Every shipped visualizer has a live preview and recording state. |
| `screen_translation_capture` | Capture the selected screen region and observe OCR and translation in the result window. |
| `screen_translation_orig_dual` | ORIG shows the saved image. DUAL shows the source and its matching translated lines in reading order. |
| `screen_translation_on_image` | A dense capture keeps its translated labels readable. A failed block keeps the visible original and does not cover adjacent translations. |
| `screen_translation_edit_save_retry` | Save a correction to a chosen block, reopen the capture, and retry failed blocks. The correction and completed neighbors remain available. |
| `screen_translation_glossary_rules` | The applicable glossary entry changes its intended block. Unrelated or conflicting entries do not replace the text. |
| `screen_translation_context_fallback` | Translate a region whose surrounding context is unavailable. The supported route completes the request and reports context availability. |
| `screen_translation_retention` | Reopen a retained capture and verify expiration or deletion removes its temporary image. Text history and glossary entries remain available. |
| `screen_translation_monitor_dpi` | Capture text with the installed app at two different Windows display scales. At each scale, verify the selected region matches the capture and the translated text aligns with its source. Record each observed percentage once in `scale_percentages`, for example `[100, 125]`. If the first capture passes and a second scale is unavailable, record `BLOCKED` and the observed percentage. |
| `screen_translation_ocr_restart` | After the OCR worker stops, a subsequent capture starts its replacement and obtains a result. An old request cannot change the new result. |
| `resource_release_reload` | Complete the next request after each required worker or model reload. On a GPU, verify that Fast response keeps the speech model loaded through the idle period. In the lower-resource mode, compare a short dictation after eviction with one while the model is loaded. In Fast response, also record the release-to-insertion time for a long dictation with extended speech between pauses and verify the final spoken words appear. |
| `gpu_counters_localized` | On a localized Windows installation, observe available GPU counters and verify an unavailable counter is identified as unavailable. |
| `fresh_install` | First run waits for explicit Continue and respects the model-download choice. |
| `upgrade_install` | Existing settings, models, provider order, and shortcuts survive upgrade. |

The evidence may contain provider identity, typed failure reason, timing, and
the visible UI state. It must not contain API keys, selected source text,
dictation text, or translated output.

## Artifact closure

- Run the automated delayed-image matrix against the installed InputHost:
  `powershell.exe -NoProfile -STA -ExecutionPolicy Bypass -Command "& 'rust-app/scripts/test-delayed-clipboard-image.ps1' -InputHostPath (Join-Path $env:LOCALAPPDATA 'Programs\SayFlex\SayFlex.InputHost.exe') -Consumers @('FixtureConsumer') -DelaySeconds @(0,1,10,60) -ReceiptPath 'rust-app/dist/delayed-clipboard-image-receipt.json'"`.
- Close SayFlex and its workers before a silent upgrade. The installer
  refuses to continue when the desktop mutex is active.
- Install the exact candidate and run `rust-app/scripts/smoke-installed.ps1`
  with its installer path, witnessed evidence JSON, and
  `-DelayedImageReceiptPath rust-app/dist/delayed-clipboard-image-receipt.json`.
- Require a complete receipt before publishing.
- Verify staged, installed, and packaged hashes refer to the same commit.
- Run dictation and translation once more from the installed copy, not `target`.
