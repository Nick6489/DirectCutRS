# Batch audio import

File > Open Audio and Open Audio Files from Clipboard share a batch import flow. Clipboard folders are expanded recursively for MP3, MP2 and AAC files. Explorer shortcuts and symbolic links to audio files are followed, and a shortcut takes its place in the order by its own name. Shortcuts, symbolic links and junctions to folders are followed when chosen directly; inside a folder they are listed in the prompt as skipped, as are broken shortcuts; traversal is bounded to 32 levels, and duplicate paths/hard links are removed. A folder that cannot be read is listed in the prompt and the rest of the import continues; an audio file that cannot be read is named when it is opened or combined. Natural ordering compares path components so disc folders stay together.

For multiple files, the native Yes/No/Cancel prompt offers:

- Yes: combine into one unsaved editing window, with a filename-based CUE marker for each input.
- No: open separate editor windows. More than 20 are confirmed first.
- Cancel: open nothing.

Discovery and parsing run in cancellable modal progress windows. Cancellation discards the result; a single ongoing file read/parse may finish before its worker stops. Choosing a single file opens it directly, without a progress window.

## Combined documents

Combining does not write audio to disk. The suggested name uses a meaningful shared filename prefix (ignoring leading track numbers), falling back to the nearest shared folder name. Save uses the existing filename dialog and edited-name convention.

All inputs must have compatible codecs, sample rates, channels and AAC profiles. MP3s whose average bitrates round to different numbers are combined only after the same warning Insert gives. Empty, damaged or discontinuous streams abort the entire combined import without opening a partial document. Frames, source spans and track boundaries feed the existing lossless export and CUE machinery. Originals and companion CUE sheets remain protected across editor windows, including Windows file aliases and sources moved after import.

Existing multi-file CUE ordering and metadata are not imported when combining; the prompt explicitly warns about this. No silence trimming is performed. Analyze Source MP3 is refused in a combined window, which has no single source file. Startup command-line batches retain their existing behavior.

CUE text uses standard 1/75-second timestamps and the existing frame-snapping reader. Exact frame round trips depend on the sample rate and frame size; the native compressed-frame boundaries are preserved independently of that text representation.

## Validation

Normal regression tests cover natural ordering, nested disc folders, Unicode names, duplicate paths and hard links, source and CUE protection, shared-name inference, incompatible/corrupt inputs and cancellation.

```powershell
cargo fmt --check
cargo test --locked
cargo clippy --all-targets -- -D warnings
cargo build --release --locked
./scripts/verify-source.ps1 -WithFixtures
```

An optional real-media test exercises the full combine/export/reopen path, verifies CUE positions and titles, and checks SHA-256 hashes of all original inputs. Point it at a folder of compatible audio files. Generated audio/CUE output is owned by a temporary directory and removed on normal completion or assertion unwinding.

```powershell
$env:DIRECTCUT_BATCH_FIXTURE = 'C:\path\to\compatible-audio'
cargo test --release --locked batch_import_real_media_roundtrip -- --ignored --nocapture
Remove-Item Env:DIRECTCUT_BATCH_FIXTURE
```

The general generated-fixture runner excludes this personal-media test, which requires its own explicit input directory.
