# Changelog

One file for the whole repository. Release notes that used to live in
`docs/RELEASE_*.md` and `rust-app/RELEASE_*.md` stay where they are as history;
new entries belong here.

Format: newest first, grouped by product. Dates are the day the work landed,
not the day it shipped.

## 0.8.19

- Say why a speech service gave no text. The notice names the service, the
  reason and the time from which it takes dictations again, for example
  "Groq: the limit of your account is used up until about 17:20". It used to
  say only that no service returned a text.
- Tell a used up daily limit from too many requests in a short time.
- Update the Providers page right after a dictation and, while it is open,
  every 30 seconds. It shows "Limit used up" with the time, and how many
  requests are left when the service reports it.
- Warn when the last tenth of the requests to Groq is reached, and again after
  the last one. The warning says which service comes next, or that none does.
- Update `field-offset`, a library of the user interface, to 0.3.8. Its author
  withdrew the versions 0.3.2 to 0.3.7; the new one corrects its use of memory.

## 0.8.18

- Insert a dictation whole again. Since 0.8.14 it was typed, and browsers and
  programs built on them showed the text growing. With *Insertion → Paste
  through the clipboard* it is pasted; *Type the text* still types it, and so
  does a command line.
- Never paste the previous contents of the clipboard in place of a dictation.
  They returned after 2.5 seconds even when a busy program had not pasted yet.
  Now they return only after the text is seen in the field or the program's own
  window has read it. Without that proof the dictation stays on the clipboard.
- Show that a dictation is still being recognized. The sphere and the pulse
  matrix keep breathing after the keys are released, and after 0.7 seconds
  three running dots appear under every visualizer. A slow answer of a speech
  service looked like a program that hangs.

## 0.8.17

- Draw the recording visualizer smoothly. A second, hidden window drew the same
  frames and held up the visible one, and a second check of the time dropped
  some of the frames. The visualizer now follows the display: a new picture for
  every refresh, up to 200 a second. A minimized settings window draws none.
- Draw a picture of the Pulse Matrix visualizer in less than half the time.
- Show and unpin a screen translation reliably while another window changes its
  place in the window order. Windows can then report success and leave the window
  always on top, and the translation was not shown.
- Note in the log how many new pictures a recording drew and the longest gap
  between two of them.
- Straighten the look of every page and window. Switches, buttons and states of
  a list stand in columns, headings start at one height, and long words of all
  nine interface languages no longer push the controls out of line or get cut.
- Show the keyboard focus frame of the settings only after the Tab key, and in
  one shape on all controls.
- Scroll a long translation in the translator window.
- Name the speech service in use on the Overview page. It called cloud
  recognition local. A service that cannot translate speech into English, or
  that needs to be told the language, is no longer named when it is passed over.
- Say "Processing locally" only when this computer recognizes the recording. The
  line at the bottom of the settings said so for a cloud service too.
- Keep the question about deleting the screen captures inside the window. Its
  "Yes" and "No" were cut off in a window of the usual size.
- Move a provider to the row where it is dropped. Rows of different heights
  made it stop short of that row.
- Scroll a long original on the translation card. Its end was cut off. A click
  in the corner of the original no longer pins the card, and a translation that
  is not finished cannot be pinned.
- Keep a word whole when a screen translation puts it into a narrow place.
- Name the buttons of the translation card and of the screen translation window
  in the language of the interface. A narrow window shows signs and short words,
  and its toolbar no longer cuts the word on the copy button.

## 0.8.16

- Choose what rewrites text with `Ctrl + Alt + R`: the local Qwen model, a model
  of OpenAI, Anthropic or Google Gemini, or any OpenAI-compatible address, such
  as OpenRouter or Ollama on this computer. Settings → Providers has a new list
  for it, where you enter your key and pick the model from those the service
  offers. A program on this computer needs no key. Services are off until you
  switch them on, and the local model can stay in reserve.

## 0.8.15

- Tap the dictation shortcut to record without holding it. The next press ends
  the recording.
- Say so when the microphone gives no sound during a recording.
- Add the Words page: names and terms that recognition should know, and
  replacements that are applied to every dictation.
- Add `Ctrl + Alt + R`: a local Qwen model rewrites the selected text or the
  last dictation as clear written text, in the same place.
- Offer more models to download: Parakeet v3 and Parakeet Ultra for dictation on
  the processor, and Hy-MT3 7B, Hy-MT3 30B and Qingqiu-MT 9B for translation.
- Leave hesitations such as “um” out of dictated text. The Words page can also
  remove filler phrases or keep everything.
- Add the Files page: audio and video files become text or subtitles on this
  computer. A file that fails or is cancelled leaves the earlier text in place.
- Show a new version of SayFlex on the About page, and download and install it
  on request. SayFlex asks GitHub at start and once a day unless that is
  switched off. An update keeps the folder and does not bring back shortcuts
  that were deleted.
- Keep the program the user works in active when SayFlex shows a window.
- Do not insert a dictation when another window came to the front, and keep
  clipboard content in more formats.
- Explain a failed dictation, translation, rewrite or insertion in plain words,
  also when a SayFlex process stops.
- Replace selected text with its translation only while that text is still
  selected.
- Give long translations more time, keep a finished translation when a second
  pass fails, and divide blocks and sentences that are too long for the model.
- Resume an interrupted download instead of starting again. Parts that nobody
  touched for 14 days are deleted.
- Take the screen another way when the display driver does not answer.
- Restore letters such as č, ł or ß in captures only where the reading is
  certain.
- Choose where a screenshot is saved without freezing SayFlex.
- Clearing “Start SayFlex with Windows” in Setup removes the earlier shortcut.

## 0.8.14

- Improve screen OCR for small text and dense layouts. Keep translated blocks
  when the translation provider fails partway through a capture.
- Continue other screen blocks when a provider changes a protected value and
  its backup cannot translate that block. New profiles start with screenshot
  history off. Existing model files may be verified again on first use.
- Keep screen translation aligned when moving between displays with different
  scaling. Convert HDR captures for display and text recognition.
- Keep long local dictation running while the decoder is making progress and
  reduce missed final speech in recordings with repeated phrases.
- In efficient dictation mode, stop an unfinished preview when the recording
  ends and keep any segments that were already prepared.
- When direct dictation insertion is unavailable, automatic delivery types
  single-line text without using the clipboard. Multiline text stays in the
  insertion card. The clipboard preference applies to manual insertion.
- Skip automatic typing when Windows identifies a non-editable control. Allow
  Right Ctrl with Left Alt for Ctrl+Alt commands and keep Right Alt for typing.
- Close SayFlex, StyleFlex or Rust Voice before upgrading. Setup checks for
  running instances before changing any files.

## 0.8.13

- Improve recognition and layout in screen translation, especially for small,
  faint or rotated text. Preserve completed blocks and corrections through retries.
- Keep the selected languages when reopening captures and allow copying or
  saving the original and translation independently.
- Restore Windows clipboard ownership after dictation and remove the retired
  Companion Orb visualizer.
- Harden the Windows release build, update dependency advisories and attach the
  exact build-tool versions to the packaged file manifest.

## 0.8.12

- See the [0.8.12 release](https://github.com/qnt-dev/Sayflex/releases/tag/v0.8.12).

## 0.8.11 - 2026-10-03

### SayFlex (rust-app)

Follow-up to the installed 0.8.10; details and the verification boundary are
in `rust-app/RELEASE_0.8.11.md`.

- Settings: the page list scrolls with the mouse wheel in a short window.
- Screen OCR: the detector works at up to 2560 px, so small letter-spaced
  captions are read; rows join only across gaps of at most half their height,
  so neighbouring card titles and a caption with its link stay apart.
- Screen translation on the picture: the source text is rebuilt from its
  background and the translation drawn straight on it, without plates, in the
  source's size, weight, colour and baseline; capitals stay capitals and
  Cyrillic gets guillemets; quotes left outside the OCR box are cleared.
  DUAL keeps a plate.


### SayFlex (rust-app)

Fixes from the review of the installed 0.8.9; details and the verification
boundary are in `rust-app/RELEASE_0.8.10.md`.

- Shortcuts: the chosen chords are saved instead of what Windows registered;
  a chord held by another application no longer resets the table or locks
  the editor.
- A translation-worker exit no longer cancels the dictation in progress; the
  translator window and history clearing report what actually happened.
- Screen translation: picture-coloured labels, scrollable text mode, working
  source-window context, confirmed copy.
- No part of a provider key reaches the log; panic logs carry resolvable frames.
- The compact translator's SIMD kernel builds on Windows (about 8x faster).
- `cargo deny check` passes; worker protocol 33.

## 0.7.2 - 2026-09-11

### Localized state correctness

- Made page claims wrap inside the settings viewport and verified the longest
  privacy combinations in every bundled locale, including the state where no
  speech provider can run while selected text is still sent to DeepL.
- Separated stable row and action identities from translated display text.
  Non-English speech providers now keep the speech heading, a translated
  model-cancel button cancels rather than selecting the model, and the custom
  endpoint hint no longer depends on the translated field label.
- Reworded provider headings, local/cloud privacy notices, provider names and
  output labels as product copy rather than literal translations.
- Added rendered state-matrix checks for provider configuration, model
  downloads, hotkey capture, visible text bounds and expanded key forms across
  all eight bundled non-English locales.
- Made detented mouse wheels move settings lists immediately, without Slint's
  180 ms animation tail; high-resolution touchpad gestures keep their native
  physics.
- Reworked shortcut replacement into an explicit capture field with Save and
  Cancel, and kept rejected chords visible until the user changes or cancels
  them. Durable Windows conflicts stay on their affected row instead of
  occupying the global footer after the editor closes.
- Finished the product-first About page with only a quiet framework credit,
  and regenerated the app, taskbar and tray marks from one red-waveform source
  without the dark centre stripe.

## 0.7.1 - 2026-09-11

### Localization and translated layout

- Reworked the eight bundled non-English catalogs around UI meaning instead of
  literal word substitution. Brand and technical labels remain stable, action
  names now describe the operation they perform, and the History page no
  longer exposes the internal name `Insert-last`.
- Moved the interface-language selector from the global header to the About
  page, corrected every page index to the real nine-page total, and refreshes
  the idle status and configured dictation shortcut immediately after a locale
  change.
- Made translated backend cards and provider rows size from their actual text
  while keeping every action inside the page. List delegates and row identity
  columns are now explicitly bounded by the visible viewport.
- Catalog generation now rejects duplicate message identifiers and any change
  to the exact set of named placeholders instead of silently rewriting the
  translation. Regression tests construct every locale and verify semantic
  copy, page numbering, interactive bounds, engine-card separation, and
  provider-action geometry.

## 0.7.0 - 2026-09-11

### Release hardening

- Settings pages use Slint's native wheel/touchpad physics with one vertical
  scroll owner; the graphite rail remains a draggable projection.
- All five global shortcuts are typed, editable, atomically registered by the
  input host, conflict-checked, resettable, and persisted only after Windows
  accepts the complete set. Pause/resume now suppresses every other action.
- The interface and installer ship System, English, Russian, Ukrainian,
  Spanish, Brazilian Portuguese, German, French, Italian, and Korean locales.
- Provider drafts survive refresh and reorder. Speech and translation request
  queues are bounded; control commands remain responsive while network work is
  in flight, and superseded results cannot publish.
- Settings use flushed same-directory temporary files and Windows atomic
  replacement with recovery from primary, previous, or temporary candidates.
  Credential read failures are no longer mistaken for an empty key store.
- Translation shows its resolved direction, supports exact swap/retry, and
  anchors to selection, caret, pointer, then the monitor work area.
- Every selectable visual has a live transparent preview; custom controls have
  keyboard and accessibility contracts; About and generated dependency notices
  are included.
- Release tooling validates exact artifacts, supports Authenticode without
  accepting certificate passwords, records incomplete smoke checks explicitly,
  and requires signatures for public tag builds.

### SayFlex (rust-app)

Work from the architecture review of 31 August 2026. Every change below is
covered by `cargo fmt`, `cargo clippy -D warnings` and `cargo test --workspace`.

**Latency and responsiveness**

- The insertion command is now dispatched before the history list model is
  touched. Rebuilding up to 250 rows sat inside the release-to-insertion path
  that `docs/LATENCY_ARCHITECTURE.md` reserves for delivery. The list is also
  mutated in place, so it no longer loses its scroll position on every
  dictation.
- Microphone frames are coalesced into a single slot instead of queueing about
  thirty-one events a second on the UI thread. A stalled UI drops the backlog
  rather than replaying stale frames, and a completed transcript no longer
  waits behind them.
- Commands to workers are serialized by the caller and written by a thread that
  owns the pipe. A worker that stops reading can no longer block the UI thread,
  which previously had no timeout at all.

**Corrections after review**

The first version of the transcription work had defects that would have shipped
wrong behaviour; they are fixed here.

- Routing was two decisions that disagreed. A fast-path flag said "use the
  local engine" both when the user had put it first and when nothing at all was
  available, so switching the local engine off still produced local
  transcription. The same flag folded in the failure ledger, so one rate-limited
  service made every later recording bypass the router, and nothing recomputed
  it when the cooldown expired — a service that hit a limit once was gone until
  the settings changed or the application restarted. The flag now answers a
  question about the configuration only; everything else is the router's.
- Providers are no longer treated as interchangeable. A capability model knows
  that Azure's short-audio endpoint stops at sixty seconds, needs to be told the
  language and cannot translate; that only the OpenAI-compatible route has a
  translation endpoint, and that it needs the full model rather than turbo; that
  Groq caps an upload at 25 MB. A provider that cannot serve a recording is
  stepped over untried and without penalty.
- The language reaches the services. Azure was being told en-US for every
  dictation and Deepgram was never asked to detect one, so Russian speech came
  back as English nonsense.
- Translate-to-English is honoured on the network path instead of silently
  transcribing.
- Silence is a failed dictation, not an empty success, matching the local
  engine.
- The deadline belongs to the recording rather than to each provider, and a
  cancelled dictation stops the walk instead of arriving late.
- The interface no longer claims audio stays on the device while a service is
  enabled, and no longer reports a key as stored before the worker has written
  it. The key store writes before it adopts, so a failed write cannot leave a
  key that works until the next restart.
- A custom endpoint must be HTTPS; response bodies are read with a limit; a key
  echoed back inside an error body is removed from diagnostics; a 403 is only a
  key problem when the service says so; Retry-After is capped; the provider list
  is deduplicated and bounded.
- A cancellation arriving while an install request was still queued no longer
  vanishes.

### Repository

- The desktop monolith is being split. `apps/desktop/src/main.rs` went from
  9,300 lines to 3,620 by moving — not rewriting — the visualizer, the worker
  supervisor, the preview modes, the translation preview, the provider list and
  all window wiring into modules of their own. Behaviour and tests are
  unchanged.
- `platform-api` is removed. It defined capability traits nothing implemented
  and nothing called, promising a portability the code did not have.
- The speech worker gains a hardware-free diagnostic mode so the protocol can
  be tested against the executable the product actually ships.

**Transcription through API services**

- Dictation can go to a network service instead of the local engine: Groq,
  Cloudflare Workers AI, Azure Speech, Deepgram, or any OpenAI-compatible
  endpoint. Each has a free allowance; the point of the list is to use the next
  one when the one before it runs out.
- The order is the user's, arranged by dragging rows in Settings. The local
  engine is a row like the others and can be moved or switched off. A row can
  be switched off without losing its place or its settings.
- Failing over is decided by what the service answered, not by a local counter:
  a refused key takes a row out until it is replaced, a spent allowance holds it
  until the allowance resets, throttling honours Retry-After, and a request the
  service rejected as malformed stops the walk instead of spending every other
  quota on audio nobody will accept.
- Keys are encrypted with DPAPI in user scope and kept in their own file, never
  in settings.json. Settings shows a masked tail and never the value.
- The local path is unchanged. While no service is ahead of the local engine —
  a fresh installation, or one with no keys — a finished recording goes
  straight to inference as before: no audio encoded, no thread crossed.
- The worker reports which service produced a transcript. Audio leaving the
  machine is not something to infer from a settings screen.
- Protocol version 15 carries the list, the keys and each row's availability.

**Model installation**

- Installation runs on each worker's own installer thread. Both workers used to
  download gigabytes inside their command loop, which meant they read nothing
  else for minutes.
- Protocol version 14 adds `CancelModelInstall`. An installation can be stopped
  within about a megabyte, choosing a different model or tier cancels the one
  in flight, and shutdown cancels before asking a worker to exit. Partial
  downloads are kept and resumed.
- A visible cancel control in Settings is not part of this work.

**Translation runtime**

- A lost race for the local server port is retried on a freshly drawn port, up
  to three times, instead of surfacing as a ninety-second timeout.
- The server's API key travels in its environment rather than on its command
  line.

**Settings**

- One typed document with a `schema_version`, replacing a hand-written parser
  and a separate `json!` literal that had to be kept in step by hand. Reading
  is field by field on purpose: one unusable value no longer resets every other
  preference. Unknown fields are ignored, so a document from a newer build stays
  readable.
- Migration tests the format never had: a document from the previous build,
  absent fields, unknown fields, an unparseable document, out-of-range values,
  and a save/load round trip.

**Tests and build**

- First cross-process test in the workspace: a stand-in worker binary proves
  that commands arrive whole and in order, and that a worker which stops reading
  produces an error rather than a hang. No model, microphone or GPU needed.
- The quality workflow also triggers on `desktop-pet/**`, because the companion
  renderer builds against crates in that workspace.
- The single HTTP artifact fetcher lives in `model-manager`; the two byte-identical
  copies in the workers are gone.
- Path dependencies no longer declare version 0.5.12 while the workspace is at
  0.5.27.

### Repository

- The working tree is under version control again: 119 uncommitted paths were
  inventoried and committed, including two source files that were untracked and
  without which a fresh clone did not compile.
- `design/concept-form-system` and `design/concept-minimal` are tracked. The two
  web prototypes keep their own git history and are excluded rather than
  embedded as gitlinks.
- `__pycache__`, prototype dependencies and prototype build output are ignored.

## History

Earlier notes: `docs/RELEASE_0.1.0.md` … `docs/RELEASE_0.5.2.md` and
`rust-app/RELEASE_*.md`.
