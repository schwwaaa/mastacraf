<p align="center">
  <img width="300px" height="950px" src="https://raw.githubusercontent.com/schwwaaa/mastacraf/fe6a69781039c83d3660d499631af76bdb4d7be7/icons/mastacraf-wordmark-light.svg"/>  
</p>

<p align="center">
  <strong>audio mastering for experimental music</strong><br/>
</p>

---

## Install

### Download (no Rust needed)

Get the program for your computer from [Releases](https://github.com/schwwaaa/mastacraf/releases):
`mastacraf-macos-arm64` (Apple silicon), `mastacraf-macos-x64` (Intel Mac), `mastacraf-windows-x64.exe`, or `mastacraf-linux-x64`.
You still need FFmpeg (`brew install ffmpeg` on a Mac), either on your PATH or in the same folder as `mastacraf`.

On macOS, in Terminal, in the folder you downloaded to:

```sh
xattr -d com.apple.quarantine mastacraf-macos-arm64
chmod +x mastacraf-macos-arm64
./mastacraf-macos-arm64 --help
```

### Build from source

**Prerequisites:** Rust toolchain + FFmpeg on your PATH.

```sh
# macOS
brew install ffmpeg rust

# Ubuntu / Debian
sudo apt install ffmpeg
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

**Build:**

```sh
git clone https://github.com/schwwaaa/mastacraf.git
cd mastacraf
cargo build --release
# Binary: ./target/release/mastacraf
```

---

## Usage

### Master a file

```sh
mastacraf master track.wav
mastacraf master track.wav --preset noise
mastacraf master track.wav --preset film --output ./deliverables/
mastacraf master track.wav --lufs -18 --true-peak -0.5
```

**Options:**

| Flag              | Default      | Description                          |
|-------------------|--------------|--------------------------------------|
| `--preset`        | `default`    | Preset name (see `presets/`)         |
| `--output`        | `./mastered/`| Output directory                     |
| `--suffix`        | `_master`    | Appended to output stem              |
| `--lufs`          | from preset  | Override integrated loudness target  |
| `--true-peak`     | from preset  | Override true peak ceiling           |
| `--no-visualize`  | off          | Skip spectrogram / waveform images   |
| `--dry-run`       | off          | Analyze only, write nothing          |
| `--verbose` / `-v`| off          | Print ffmpeg commands                |

### Analyze only

```sh
mastacraf analyze track.wav
mastacraf analyze track.wav --visualize
```

### Preset management

```sh
mastacraf presets            # list all available presets
mastacraf preset noise       # dump noise.toml to stdout
```

---

## Output

Each track gets its own folder inside `mastered/` (or the folder you give with `-o`):

```
mastered/
  track/
    track_master.wav              # mastered file
    track_master_report.json      # full mastering report
    pre_spectrogram.png           # input spectrogram
    pre_waveform.png              # input waveform
    post_spectrogram.png          # output spectrogram
    post_waveform.png             # output waveform
    compare_spectrogram.png       # input above output
    compare_waveform.png
    diff_spectrogram.png          # what changed
    diff_waveform.png
```

The JSON report contains all loudness measurements, the exact filter chain
used, the gain and how hard the limiter worked, pre/post comparison, and preset
settings — so a master is reproducible.

**Every master is checked.** If the result is more than 1 LU off the LUFS target,
over the true-peak ceiling, or the limiter had to flatten peaks by more than 6 dB,
you get a warning on screen and in the report's `warnings` list.

---

## Presets

mastacraf looks for presets in three places, in order: `./presets/` (your
working directory), `presets/` next to the `mastacraf` program, and your config
folder (`~/Library/Application Support/mastacraf/presets/` on macOS,
`~/.config/mastacraf/presets/` on Linux, `%APPDATA%\mastacraf\presets\` on
Windows). Keep your personal presets in the config folder so they work from any
directory and stay out of the repository. Run `mastacraf presets` to confirm
one is found.

Included presets:

| Preset    | LUFS  | TP     | LRA   | For                                  |
|-----------|-------|--------|-------|--------------------------------------|
| `default` | −16.0 | −1 dBTP| 11 LU | General experimental / abstract      |
| `noise`   | −20.0 | −0.5   | 18 LU | Harsh noise / power electronics      |
| `film`    | −23.0 | −2.0   | 20 LU | Film scoring / cinematic / broadcast |
| `office`  | −18.0 | −1.0   | 20 LU | Drone / sparse, slow-moving material |

Create as many as you need. The preset system is designed for per-aesthetic
tuning — you might have `ambient.toml`, `drone.toml`, `release.toml`, etc.

---

## AI Integration

### matchering (reference-based mastering)

[matchering](https://github.com/sergree/matchering) is an open-source Python
library that analyzes a reference track and matches your mix to it. It works
well as a pre-pass before running mastacraf's loudnorm/limiting stage.

```sh
pip install matchering

# Pre-process with a reference before mastering:
python3 -c "
import matchering as mg
mg.process(
    target='track.wav',
    reference='reference.wav',
    results=[mg.Result('track_matched.wav', use_limiter=False)]
)
"

# Then master the matched output:
mastacraf master track_matched.wav --preset default
```

### Local ONNX models

For spectral enhancement or denoising before mastering, ONNX models can be
run via [onnxruntime](https://onnxruntime.ai) in a Python preprocessing step.
Models like `demucs` (source separation) can be used to inspect or isolate
elements before the final master.

### Future AI hook

A `--ai-preprocess` flag is planned in a future version to chain a Python/ONNX
preprocessing step inline with the mastering pipeline. The architecture is
already split so `pipeline/process.rs` can be preceded by an arbitrary step.

---

## Bundling (future Tauri path)

When you're ready to wrap this in a Tauri app:

1. Compile the Rust binary as a Tauri sidecar:
   ```toml
   # tauri.conf.json
   "bundle": { "externalBin": ["../mastacraf/target/release/mastacraf"] }
   ```

2. Bundle the FFmpeg binary as a second sidecar (or use `ffmpeg-sidecar` crate
   for automatic platform-specific FFmpeg download on first run).

3. The preset system already supports loading from the executable directory,
   so bundled presets will resolve automatically.

---

## Extending

The pipeline is intentionally linear and transparent:

```
analyze() → [visualize(pre)] → process() → [visualize(post)] → report()
```

Each stage is its own module in `src/pipeline/`. To add a stage (e.g. a
mid/side matrix step, a custom EQ curve, or an AI pass), add a module and
wire it in `src/pipeline/mod.rs`.

The filter chain is built as a plain string in `process::build_filter_chain()`.
FFmpeg's audio filter graph is extremely deep — browse
https://ffmpeg.org/ffmpeg-filters.html for anything you need.
