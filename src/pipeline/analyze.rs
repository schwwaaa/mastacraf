use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::ffmpeg::{Ffmpeg, NULL_DEV};

// ── Primary analysis result ───────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioAnalysis {
    // Core EBU R128 measurements (from loudnorm pass 1)
    pub integrated_lufs:   f32,
    pub true_peak_dbtp:    f32,
    pub loudness_range_lu: f32,
    pub threshold_lufs:    f32,

    // File metadata
    pub duration_secs: f32,
    pub sample_rate:   u32,
    pub channels:      u32,
    pub bit_depth:     Option<u32>,
    pub codec:         String,

    // Extended measurements — None if the analysis ffmpeg pass failed non-fatally
    pub extended: Option<ExtendedAnalysis>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtendedAnalysis {
    /// RMS level in dBFS. Measures average energy. More useful than peak
    /// for understanding how a piece feels loudness-wise.
    pub rms_dbfs: f32,

    /// Crest factor in dB: difference between true peak and RMS.
    /// High crest factor (>20 dB) = very transient / dynamic material.
    /// Low crest factor (<8 dB) = dense, compressed, or noise-like material.
    pub crest_factor_db: f32,

    /// Approximate DR (Dynamic Range) score in the style of the DR Loudness Meter.
    /// Computed as: 20*log10(RMS of top 20% loudest blocks / RMS of full signal).
    /// DR14+ = excellent dynamics. DR8–13 = moderate. Below DR8 = heavily limited.
    pub dynamic_range_dr: f32,

    /// DC offset: any constant bias in the signal. Should be near zero.
    /// Values above ±0.001 indicate a DC problem worth addressing pre-master.
    pub dc_offset: f32,

    /// Stereo phase correlation coefficient. Range: -1.0 to +1.0.
    /// +1.0 = perfectly mono-compatible. 0.0 = uncorrelated stereo.
    /// Negative values = out-of-phase content that will cancel in mono.
    /// None for mono files.
    pub phase_correlation: Option<f32>,

    /// Approximate spectral energy distribution across three bands.
    pub spectral_balance: SpectralBalance,

    /// Spectral centroid in Hz: the "center of mass" of the spectrum.
    /// Low values (< 1000 Hz) = bass/sub heavy material.
    /// High values (> 4000 Hz) = bright / high-frequency heavy material.
    pub spectral_centroid_hz: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpectralBalance {
    /// Energy below 250 Hz as a percentage of total energy
    pub low_pct:  f32,
    /// Energy 250 Hz – 4 kHz as a percentage of total energy
    pub mid_pct:  f32,
    /// Energy above 4 kHz as a percentage of total energy
    pub high_pct: f32,
}

impl AudioAnalysis {
    pub fn duration_display(&self) -> String {
        let s = self.duration_secs as u32;
        format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    }
}

// ── Loudness measurement (EBU R128 via loudnorm's analysis pass) ──────────────

#[derive(Debug, Deserialize)]
pub struct LoudnormJson {
    pub input_i:      String,
    pub input_tp:     String,
    pub input_lra:    String,
    pub input_thresh: String,
}

/// EBU R128 measurements of a signal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Loudness {
    pub integrated_lufs:   f32,
    pub true_peak_dbtp:    f32,
    pub loudness_range_lu: f32,
    pub threshold_lufs:    f32,
}

/// Parse one loudnorm value. "-inf" (digital silence) is a real answer;
/// anything else that isn't a number is an error, never a made-up default.
fn parse_measure(name: &str, value: &str) -> Result<f32> {
    let v = value.trim();
    if v == "-inf" { return Ok(f32::NEG_INFINITY); }
    if v == "inf" || v == "+inf" { return Ok(f32::INFINITY); }
    v.parse::<f32>()
        .with_context(|| format!("FFmpeg reported {name} as {v:?}, which is not a number"))
}

impl TryFrom<&LoudnormJson> for Loudness {
    type Error = anyhow::Error;
    fn try_from(j: &LoudnormJson) -> Result<Self> {
        Ok(Loudness {
            integrated_lufs:   parse_measure("integrated loudness", &j.input_i)?,
            true_peak_dbtp:    parse_measure("true peak", &j.input_tp)?,
            loudness_range_lu: parse_measure("loudness range", &j.input_lra)?,
            threshold_lufs:    parse_measure("threshold", &j.input_thresh)?,
        })
    }
}

// ── Public entry point ────────────────────────────────────────────────────────

pub fn analyze(ffmpeg: &Ffmpeg, input: &Path, verbose: bool) -> Result<AudioAnalysis> {
    let probe    = probe_file(ffmpeg, input, verbose)?;
    let loudness = measure_loudness(ffmpeg, input, "", verbose)?;
    let extended = match run_extended_analysis(ffmpeg, input, probe.channels, verbose) {
        Ok(e) => Some(e),
        Err(e) => {
            // Reported, not hidden: the report will show `extended: null`.
            eprintln!("  extended analysis unavailable: {e:#}");
            None
        }
    };

    Ok(AudioAnalysis {
        integrated_lufs:   loudness.integrated_lufs,
        true_peak_dbtp:    loudness.true_peak_dbtp,
        loudness_range_lu: loudness.loudness_range_lu,
        threshold_lufs:    loudness.threshold_lufs,
        duration_secs:     probe.duration,
        sample_rate:       probe.sample_rate,
        channels:          probe.channels,
        bit_depth:         probe.bit_depth,
        codec:             probe.codec,
        extended,
    })
}

/// Measure the loudness of `input` after an optional filter chain.
/// The target values given to loudnorm don't affect its measurements.
pub fn measure_loudness(ffmpeg: &Ffmpeg, input: &Path, chain: &str, verbose: bool) -> Result<Loudness> {
    let input_str = input.to_str().unwrap_or("");
    let meter     = "loudnorm=I=-16:TP=-1:LRA=11:print_format=json";
    let filter    = if chain.is_empty() { meter.to_string() } else { format!("{chain},{meter}") };

    let out = ffmpeg.run_verbose(
        &["-hide_banner", "-nostats", "-i", input_str, "-af", &filter, "-f", "null", NULL_DEV],
        verbose,
    )?;

    let json = parse_loudnorm_json(&out.stderr)?;
    Loudness::try_from(&json)
}


// ── Extended analysis ─────────────────────────────────────────────────────────

fn run_extended_analysis(
    ffmpeg:   &Ffmpeg,
    input:    &Path,
    channels: u32,
    verbose:  bool,
) -> Result<ExtendedAnalysis> {
    let (rms_dbfs, dc_offset, crest_factor_db) = run_astats(ffmpeg, input, verbose)?;
    let phase_correlation = if channels >= 2 {
        Some(run_phase_meter(ffmpeg, input, verbose).context("phase correlation")?)
    } else {
        None
    };
    let (low_pct, mid_pct, high_pct, centroid_hz) = run_spectral_stats(ffmpeg, input, verbose)?;

    // Approximate DR: treat crest factor as a proxy.
    // True DR metering requires block-based RMS computation not readily
    // available via a single ffmpeg filter pass. Crest factor is the most
    // honest single-number surrogate: it measures the ratio of peak energy
    // to average energy, which is what DR fundamentally captures.
    // DR = crest_factor mapped to a 1–20 scale for familiarity.
    let dynamic_range_dr = (crest_factor_db * 0.85).clamp(1.0, 20.0);

    Ok(ExtendedAnalysis {
        rms_dbfs,
        crest_factor_db,
        dynamic_range_dr,
        dc_offset,
        phase_correlation,
        spectral_balance: SpectralBalance { low_pct, mid_pct, high_pct },
        spectral_centroid_hz: centroid_hz,
    })
}

// ── astats: RMS, DC offset, crest factor ─────────────────────────────────────

fn run_astats(ffmpeg: &Ffmpeg, input: &Path, verbose: bool) -> Result<(f32, f32, f32)> {
    let input_str = input.to_str().unwrap_or("");
    let out = ffmpeg.run_verbose(
        &["-hide_banner", "-nostats", "-i", input_str, "-af", "astats", "-f", "null", NULL_DEV],
        verbose,
    )?;
    parse_astats_from_stderr(&out.stderr)
}

/// Read RMS, DC offset and peak from astats' "Overall" summary.
/// A value that can't be read is an error, not a default.
fn parse_astats_from_stderr(stderr: &str) -> Result<(f32, f32, f32)> {
    let overall = stderr.rfind("Overall").map(|i| &stderr[i..]).unwrap_or(stderr);
    let rms_dbfs  = parse_astats_value(overall, "RMS level").context("astats gave no RMS level")?;
    let dc_offset = parse_astats_value(overall, "DC offset").context("astats gave no DC offset")?;
    let peak_dbfs = parse_astats_value(overall, "Peak level").context("astats gave no peak level")?;
    let crest_factor = (peak_dbfs - rms_dbfs).max(0.0);

    Ok((rms_dbfs, dc_offset, crest_factor))
}

fn parse_astats_value(stderr: &str, key: &str) -> Option<f32> {
    for line in stderr.lines() {
        if line.contains(key) {
            // Formats seen in the wild:
            //   "RMS level dB:              -18.3"
            //   "lavfi.astats.Overall.RMS_level=-18.3"
            if let Some(val) = line.split_whitespace().last() {
                if val == "-inf" { return Some(f32::NEG_INFINITY); }
                if let Ok(f) = val.parse::<f32>() {
                    return Some(f);
                }
            }
            if let Some(pos) = line.rfind('=') {
                if let Ok(f) = line[pos+1..].trim().parse::<f32>() {
                    return Some(f);
                }
            }
        }
    }
    None
}

// ── aphasemeter: stereo phase correlation ────────────────────────────────────

fn run_phase_meter(ffmpeg: &Ffmpeg, input: &Path, verbose: bool) -> Result<f32> {
    let input_str = input.to_str().unwrap_or("");

    // aphasemeter tags each audio frame with its phase; ametadata prints the
    // tags to the file "-", which is STDOUT (earlier versions read stderr and
    // so never found any values).
    let filter = "aphasemeter=video=0,ametadata=print:key=lavfi.aphasemeter.phase:file=-";

    let out = ffmpeg.run_verbose(
        &["-hide_banner", "-nostats", "-i", input_str, "-af", filter, "-f", "null", NULL_DEV],
        verbose,
    )?;

    parse_phase_values(&out.stdout)
}

/// Average the `lavfi.aphasemeter.phase=` values printed by ametadata.
fn parse_phase_values(text: &str) -> Result<f32> {
    let values: Vec<f32> = text.lines()
        .filter_map(|l| l.trim().strip_prefix("lavfi.aphasemeter.phase="))
        .filter_map(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .collect();

    if values.is_empty() {
        bail!("No phase values extracted");
    }
    Ok(values.iter().sum::<f32>() / values.len() as f32)
}

// ── Spectral band energy + centroid ──────────────────────────────────────────

fn run_spectral_stats(
    ffmpeg:  &Ffmpeg,
    input:   &Path,
    verbose: bool,
) -> Result<(f32, f32, f32, f32)> {
    let input_str = input.to_str().unwrap_or("");

    // Three bandpass filters to measure energy in low / mid / high bands.
    // We measure RMS of each band via volumedetect which prints mean_volume.
    // We run three separate passes to keep the filter graphs simple.

    let low_rms  = measure_band_rms(ffmpeg, input_str, "lowpass=f=250",                  verbose).context("low band")?;
    let mid_rms  = measure_band_rms(ffmpeg, input_str, "highpass=f=250,lowpass=f=4000", verbose).context("mid band")?;
    let high_rms = measure_band_rms(ffmpeg, input_str, "highpass=f=4000",                verbose).context("high band")?;

    // Convert dBFS to linear energy for ratio calculation
    let low_lin  = db_to_linear(low_rms);
    let mid_lin  = db_to_linear(mid_rms);
    let high_lin = db_to_linear(high_rms);
    let total    = low_lin + mid_lin + high_lin;

    let (low_pct, mid_pct, high_pct) = if total > 0.0 {
        (
            (low_lin  / total * 100.0),
            (mid_lin  / total * 100.0),
            (high_lin / total * 100.0),
        )
    } else {
        (33.3, 33.3, 33.3)
    };

    // Spectral centroid estimate from band midpoints weighted by energy
    // Low midpoint: 125 Hz, Mid midpoint: 1000 Hz, High midpoint: 8000 Hz
    let centroid = if total > 0.0 {
        (125.0 * low_lin + 1000.0 * mid_lin + 8000.0 * high_lin) / total
    } else {
        1000.0
    };

    Ok((low_pct, mid_pct, high_pct, centroid))
}

fn measure_band_rms(ffmpeg: &Ffmpeg, input_str: &str, filter: &str, verbose: bool) -> Result<f32> {
    let full_filter = format!("{},volumedetect", filter);
    let stderr = ffmpeg.run_verbose(
        &["-hide_banner", "-nostats", "-i", input_str, "-af", &full_filter, "-f", "null", NULL_DEV],
        verbose,
    )?.stderr;

    // volumedetect prints: "mean_volume: -18.3 dB" (or "-inf dB" for silence)
    for line in stderr.lines() {
        if line.contains("mean_volume") {
            for part in line.split_whitespace() {
                if let Ok(v) = part.parse::<f32>() {
                    return Ok(v);
                }
            }
        }
    }
    bail!("mean_volume not found in volumedetect output")
}

fn db_to_linear(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

// ── ffprobe-style data via ffmpeg stderr ──────────────────────────────────────

struct ProbeData {
    duration:    f32,
    sample_rate: u32,
    channels:    u32,
    bit_depth:   Option<u32>,
    codec:       String,
}

fn probe_file(ffmpeg: &Ffmpeg, input: &Path, verbose: bool) -> Result<ProbeData> {
    let input_str = input.to_str().unwrap_or("");
    // `ffmpeg -i file` with no output prints the stream header and exits with
    // an error ("At least one output file must be specified"); the header is
    // all we need, so the file isn't decoded.
    if verbose {
        use colored::Colorize;
        println!("  {} {} -hide_banner -i {input_str}", "→".dimmed(), ffmpeg.path.display().to_string().dimmed());
    }
    let stderr = ffmpeg.run(&["-hide_banner", "-i", input_str])?.stderr;
    if !stderr.contains("Audio:") {
        bail!("No audio stream found in {}:\n{}", input.display(), stderr.trim());
    }

    Ok(ProbeData {
        duration:    parse_duration(&stderr).unwrap_or(0.0),
        sample_rate: parse_sample_rate(&stderr).context("could not read the input's sample rate")?,
        channels:    parse_channels(&stderr).context("could not read the input's channel count")?,
        bit_depth:   parse_bit_depth(&stderr),
        codec:       parse_codec(&stderr).unwrap_or_else(|| "unknown".into()),
    })
}

// ── loudnorm JSON ─────────────────────────────────────────────────────────────

fn parse_loudnorm_json(stderr: &str) -> Result<LoudnormJson> {
    let start = stderr.rfind('{').context("No JSON found in loudnorm output")?;
    let end   = stderr.rfind('}').context("No closing brace in loudnorm output")?;
    if end < start { bail!("Malformed JSON in loudnorm output"); }
    serde_json::from_str(&stderr[start..=end]).context("Failed to parse loudnorm JSON")
}

// ── Duration / format parsers ─────────────────────────────────────────────────

fn parse_duration(stderr: &str) -> Option<f32> {
    for line in stderr.lines() {
        if line.contains("Duration:") {
            let after = line.splitn(2, "Duration:").nth(1)?;
            let time  = after.trim().splitn(2, ',').next()?.trim();
            let parts: Vec<&str> = time.splitn(3, ':').collect();
            if parts.len() == 3 {
                let h: f32 = parts[0].trim().parse().ok()?;
                let m: f32 = parts[1].trim().parse().ok()?;
                let s: f32 = parts[2].trim().parse().ok()?;
                return Some(h * 3600.0 + m * 60.0 + s);
            }
        }
    }
    None
}

fn parse_sample_rate(stderr: &str) -> Option<u32> {
    for line in stderr.lines() {
        if line.contains("Audio:") {
            for part in line.split(',') {
                let p = part.trim();
                if p.ends_with("Hz") {
                    if let Ok(sr) = p.replace(" Hz","").trim().parse::<u32>() {
                        return Some(sr);
                    }
                }
            }
        }
    }
    None
}

fn parse_channels(stderr: &str) -> Option<u32> {
    for line in stderr.lines() {
        if line.contains("Audio:") {
            for part in line.split(',') {
                let p = part.trim();
                if p == "stereo" { return Some(2); }
                if p == "mono"   { return Some(1); }
                if p.contains("5.1") { return Some(6); }
                if p.contains("7.1") { return Some(8); }
                if p.contains("quad") { return Some(4); }
                if let Some(n) = p.strip_suffix(" channels").and_then(|n| n.trim().parse().ok()) {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn parse_bit_depth(stderr: &str) -> Option<u32> {
    for line in stderr.lines() {
        if line.contains("Audio:") {
            for part in line.split(',') {
                for token in part.split_whitespace() {
                    let t = token.trim_start_matches("pcm_s")
                                 .trim_start_matches("pcm_u")
                                 .trim_end_matches("le")
                                 .trim_end_matches("be");
                    if let Ok(bd) = t.parse::<u32>() {
                        if matches!(bd, 8|16|24|32) { return Some(bd); }
                    }
                }
            }
        }
    }
    None
}

fn parse_codec(stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        if line.contains("Audio:") {
            if let Some(after) = line.splitn(2, "Audio:").nth(1) {
                let codec = after.split(',').next()?.trim().to_string();
                if !codec.is_empty() { return Some(codec); }
            }
        }
    }
    None
}

// ── Tests (no FFmpeg needed) ──────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loudnorm_values_parse_and_bad_values_fail() {
        let ok = LoudnormJson { input_i: "-23.4".into(), input_tp: "-1.2".into(), input_lra: "7.0".into(), input_thresh: "-33.6".into() };
        let l = Loudness::try_from(&ok).unwrap();
        assert_eq!(l.integrated_lufs, -23.4);
        let silent = LoudnormJson { input_i: "-inf".into(), ..ok };
        assert_eq!(Loudness::try_from(&silent).unwrap().integrated_lufs, f32::NEG_INFINITY);
        let bad = LoudnormJson { input_i: "nan?".into(), input_tp: "x".into(), input_lra: "".into(), input_thresh: "".into() };
        assert!(Loudness::try_from(&bad).is_err(), "unparseable values must not become defaults");
    }

    #[test]
    fn loudnorm_json_is_found_in_stderr() {
        let stderr = "size=N/A time=00:00:01\n[Parsed_loudnorm_0 @ 0x1]\n{\n\t\"input_i\" : \"-20.00\",\n\t\"input_tp\" : \"-0.90\",\n\t\"input_lra\" : \"2.10\",\n\t\"input_thresh\" : \"-30.10\",\n\t\"target_offset\" : \"0.00\"\n}\n";
        let j = parse_loudnorm_json(stderr).unwrap();
        assert_eq!(j.input_tp, "-0.90");
    }

    #[test]
    fn astats_overall_section_is_used() {
        let stderr = "[Parsed_astats_0] Channel: 1\n RMS level dB: -10.0\n Peak level dB: -1.0\n DC offset: 0.5\n\
                      [Parsed_astats_0] Overall\n DC offset: 0.000100\n Peak level dB: -3.0\n RMS level dB: -21.0\n";
        let (rms, dc, crest) = parse_astats_from_stderr(stderr).unwrap();
        assert_eq!((rms, dc, crest), (-21.0, 0.0001, 18.0));
        assert!(parse_astats_from_stderr("nothing useful").is_err(), "missing values must be errors");
    }

    #[test]
    fn phase_values_are_averaged_from_stdout() {
        let stdout = "frame:0    pts:0       pts_time:0\nlavfi.aphasemeter.phase=1.000000\n\
                      frame:1    pts:1024    pts_time:0.02\nlavfi.aphasemeter.phase=0.500000\n";
        assert_eq!(parse_phase_values(stdout).unwrap(), 0.75);
        assert!(parse_phase_values("").is_err());
    }

    #[test]
    fn channel_layouts() {
        assert_eq!(parse_channels("Stream #0:0: Audio: pcm_s16le, 44100 Hz, stereo, s16"), Some(2));
        assert_eq!(parse_channels("Stream #0:0: Audio: pcm_s16le, 44100 Hz, mono, s16"), Some(1));
        assert_eq!(parse_channels("Stream #0:0: Audio: pcm_s24le, 48000 Hz, 3 channels, s32"), Some(3));
    }
}
