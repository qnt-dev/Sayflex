# SayFlex 0.8.13

## Screen translation

- Keep completed rows visible when one block fails. The result explains the
  failure and can retry the remaining blocks.
- Preserve the selected target language when reopening a capture. Keep manual
  corrections in the archive and through retries.
- Improve recognition of small, faint, mixed-language, and rotated text. Filter
  decorative symbols while retaining actual text and counters.
- When a local language pack is missing, keep the recognized language and show
  which pack to install.
- Protect numbers, percentage labels, links, paths, and file names during
  translation.
- Improve line wrapping and spacing on the image. Keep failure markers clear of
  adjacent translated text.
- Copy a block, the original text, the translation, or both. Save the original
  or translated image independently of temporary capture history.

## Quick translator

- Reverse the last translation's language pair when swapping its fields.
  Editing the source returns to automatic language detection.
- Improve Russian and Ukrainian detection in short sentences.
- Confirm copying only after Windows accepts the text. Keep the translation
  available for another attempt if copying fails.

## Windows and dictation

- Remove the bundled Companion Orb visualizer and clean up its obsolete files
  and settings during upgrade. The other recording indicators remain available.
- Use a Windows clipboard owner when copying text or restoring the previous
  clipboard after dictation.
- Use one speech-detection thread when Windows limits the speech worker to
  one logical processor.
