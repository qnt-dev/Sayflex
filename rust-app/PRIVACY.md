# SayFlex privacy policy

SayFlex is a Windows application for dictation, translation of selected text
and translation of a screen area. It is designed to work on your computer. This
page lists everything SayFlex stores, everything it sends over the network, and
when.

## What stays on your computer

By default, speech recognition, text translation with an installed language
package, and screen text recognition run locally. Audio, text and screenshots
are not sent anywhere.

SayFlex stores its data in `%LOCALAPPDATA%\SayFlex`:

- **Settings** (`settings.json`).
- **Dictation history** (`history.json`) and **translation history**
  (`translation-history.json`), up to 250 entries each, as plain text. History
  can be switched off in Settings and cleared there at any time.
- **Screen translation history** (`screen-translations`) is off by default
  for new profiles. When enabled, SayFlex stores each captured image and a
  local, unencrypted JSON record containing the recognized text, translations,
  edit and layout data, and available window context (such as the title and
  application name). SayFlex does not query the browser for its current URL.
  The default retention period is 24 hours. Turning history off prevents new
  entries. Use History to delete existing captures, or let them expire.
- **Files you transcribe** are read where they are. SayFlex keeps neither a
  copy nor the text: the text stays in the window until the next file or until
  SayFlex closes. Files are always transcribed on this computer.
- **Service keys** you enter for optional online providers (`credentials.dat`,
  `translation-credentials.dat`, `rewrite-credentials.dat`), encrypted with Windows DPAPI for your user
  account.
- **Downloaded models and runtimes** (`models`, `translation-models`,
  `runtimes`) and, until it is installed, a new version (`updates`).
- **Diagnostic logs** (`logs`). Logs record timings, window classes, process
  names, error codes and how many requests a speech service still accepts.
  They do not contain dictated or translated text, window titles, or keys; an
  insertion is identified by its length and a SHA-256 fingerprint only.

## Network connections

SayFlex connects to the internet only in these cases, and only over HTTPS. An
address on this computer that you enter yourself may use HTTP.

| When | Where | What is sent |
|---|---|---|
| You download a speech model | huggingface.co | a file request |
| You download a translation package | Mozilla's Firefox Translations storage, huggingface.co | a file request |
| You choose a contextual translation model | github.com (llama.cpp release), release-assets.githubusercontent.com | a file request |
| SayFlex starts, and once a day after that. Switch this off under Settings → About | api.github.com | a request for the newest version number |
| You press **Check now** or **Download** for a new version of SayFlex | api.github.com, github.com, release-assets.githubusercontent.com | a file request |
| You press **Accept and download** for NVIDIA acceleration | developer.download.nvidia.com | a file request |
| You enable an online provider for speech, translation or rewriting and enter its key | the provider you chose | the audio or text of that request, as that provider's terms describe |
| You save or open the settings of an online provider for rewriting | that provider | your key, to ask which models it offers |

GitHub and huggingface.co can pass a download on to another address of theirs,
for example another name under githubusercontent.com.

Like every connection, these requests show the server your IP address. They
also carry the version of SayFlex.

Every downloaded model and runtime is checked against a pinned SHA-256 value
before use. The installer of a new version is checked against the SHA-256 value
that GitHub publishes with it. It starts only when you press **Install and
restart**.
SayFlex sends no telemetry, analytics or crash reports.

### NVIDIA components

The installer contains no NVIDIA files. On a computer with an NVIDIA graphics
card, Settings → Dictation offers optional CUDA acceleration. Only after you
press **Accept and download** (which accepts the NVIDIA CUDA Toolkit EULA,
linked next to the button) does SayFlex download two archives from
`developer.download.nvidia.com/compute/cuda/redist/`: `libcublas` and
`cuda_cudart` from CUDA 13.3.1. It keeps `cublas64_13.dll`,
`cublasLt64_13.dll`, `cudart64_13.dll` and the NVIDIA license in
`%LOCALAPPDATA%\SayFlex\runtimes`, checks each archive and file by SHA-256,
and never installs a driver or the CUDA Toolkit.

## The clipboard

The clipboard is used in these cases:

- A dictation is inserted, or you press **Insert** in a notice. SayFlex places
  the text on the clipboard for one paste and restores what was there before
  once the text has arrived. If the application gives no sign of that, the text
  stays on the clipboard. Choose **Type the text** under Settings → Dictation →
  Insertion to keep dictations off the clipboard. Command lines and standard
  Windows text fields receive the text without the clipboard in any case.
- You press **Copy**. The text stays on the clipboard as usual.
- You use a shortcut for selected text, and the application does not offer the
  selection in another way. SayFlex then copies the selection and restores the
  clipboard.

The text of a paste is marked so that Windows clipboard history and cloud
clipboard do not keep it. Programs that watch the clipboard can still read it
during that moment: clipboard managers, and the clipboard synchronization of
remote sessions such as Remote Desktop and WSLg.

## Removing SayFlex and your data

Uninstall SayFlex from Windows Settings → Apps. The uninstaller asks whether to
delete the downloaded models and, separately, your history, settings and keys.
To remove the data by hand, close SayFlex and delete
`%LOCALAPPDATA%\SayFlex`.

## Contact

Questions about privacy: open an issue in the SayFlex repository.
