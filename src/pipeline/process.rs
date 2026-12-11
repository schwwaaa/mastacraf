use anyhow::{bail, Result};
use std::path::Path;

use crate::config::Preset;
use crate::ffmpeg::Ffmpeg;
use super::analyze::{measure_loudness, Loudness};

// ── How the master reaches its target ─────────────────────────────────────────
//
// 1. The "pre" filters (high-pass, low-pass, compressor) shape the sound.
// 2. Their output is measured, and the gain needed to reach the LUFS target is
//    worked out from THAT measurement — not from the raw input, because the
//    filters change the loudness.
// 3. The gain is applied, then a limiter holds peaks under the true-peak
//    ceiling. The limiter runs at 4× the sample rate so it catches the peaks
//    that appear between samples (true peaks), not only the samples themselves.
// 4. The whole chain is measured again. If limiting pulled the loudness off
//    the target (common with quiet music that has sharp hits), the gain is
//    searched: raised until the target is passed, then the gap is halved.
//    Loudness does NOT always rise with gain: EBU R128 ignores blocks more than
//    10 LU below the average, so once loud hits are limited, quiet passages
//    start to count and the measurement can briefly fall. A bracketing search
//    copes with that; a simple "add the shortfall" step does not.
//
// Earlier versions put FFmpeg's `loudnorm` last with measurements of the raw
// input. When the required gain would push peaks over the ceiling, loudnorm
// silently switched to its dynamic mode and could miss the target by 10 LU or
// more. This approach never hands the decision to loudnorm, and the result is
// always checked (see `check_result`).

/// Loudness within this many LU of the target counts as on target.
pub const LOUDNESS_TOLERANCE_LU: f32 = 0.5;
/// Peaks this far over the ceiling (dB) are reported.
pub const PEAK_TOLERANCE_DB: f32 = 0.1;
/// When the limiter must reduce peaks by more than this (dB), warn the user.
pub const HEAVY_LIMITING_DB: f32 = 6.0;
/// Margin under the ceiling for the limiter, to absorb resampling and encoding.
const LIMITER_MARGIN_DB: f32 = 0.3;
/// Measurements of the full chain while searching for the gain (each is one decode).
const MAX_MEASUREMENTS: usize = 12;
/// Smallest step when the target hasn't been bracketed yet (dB).
const MIN_SEARCH_STEP_DB: f32 = 2.0;
const MAX_GAIN_DB: f32 = 40.0;

/// Everything the render needs, worked out before any file is written.
#[derive(Debug, Clone)]
pub struct Plan {
    pub gain_db: f32,
    /// How far peaks would go over the ceiling without the limiter (dB, ≥ 0).
    pub limiter_reduction_db: f32,
    pub filter_chain: String,
    pub warnings: Vec<String>,
}

/// Options that depend on the FFmpeg build and the input file.
#[derive(Debug, Clone, Copy)]
pub struct ChainContext {
    pub input_sample_rate: u32,
    /// FFmpeg ≥ 5.1 can compensate the limiter's look-ahead delay.
    pub limiter_latency: bool,
}

fn db_to_linear(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// The filters that shape the sound before gain: high-pass, low-pass, compressor.
pub fn pre_filters(preset: &Preset) -> Vec<String> {
    let mut filters = vec![];
    if preset.filters.highpass_hz > 0.0 {
        filters.push(format!("highpass=f={:.1}", preset.filters.highpass_hz));
    }
    if preset.filters.lowpass_hz > 0.0 {
        filters.push(format!("lowpass=f={:.1}", preset.filters.lowpass_hz));
    }
    if preset.compressor.enabled {
        let c = &preset.compressor;
        filters.push(format!(
            "acompressor=threshold={:.2}dB:ratio={:.2}:attack={:.1}:release={:.1}:makeup={:.2}:knee={:.2}",
            c.threshold_db, c.ratio, c.attack_ms, c.release_ms, c.makeup_db, c.knee_db,
        ));
    }
    filters
}

/// The complete filter chain for a given gain.
///
/// Order: highpass → [lowpass] → [compressor] → volume → [4× oversampled limiter]
pub fn build_filter_chain(preset: &Preset, gain_db: f32, ctx: ChainContext) -> String {
    let mut filters = pre_filters(preset);
    filters.push(format!("volume={gain_db:.2}dB"));

    if preset.limiter.enabled {
        let sr = ctx.input_sample_rate.max(8000);
        let oversampled = if sr <= 48_000 { sr * 4 } else { sr * 2 };
        let limit = db_to_linear(preset.target.true_peak - LIMITER_MARGIN_DB).clamp(0.0625, 1.0);
        let l = &preset.limiter;
        filters.push(format!("aresample={oversampled}"));
        filters.push(format!(
            "alimiter=limit={limit:.6}:attack={:.1}:release={:.1}:level=0{}",
            l.attack_ms,
            l.release_ms,
            if ctx.limiter_latency { ":latency=1" } else { "" },
        ));
        filters.push(format!("aresample={sr}"));
    }

    filters.join(",")
}

/// Gain for the first attempt, and how hard the limiter will have to work.
///
/// Without a limiter, the gain is capped so peaks stay under the ceiling; the
/// loudness target may then be missed, and a warning says so.
pub fn initial_gain(preset: &Preset, pre: &Loudness) -> (f32, f32, Option<String>) {
    let wanted = (preset.target.lufs - pre.integrated_lufs).clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
    let over_ceiling = (pre.true_peak_dbtp + wanted - preset.target.true_peak).max(0.0);

    if preset.limiter.enabled || over_ceiling == 0.0 {
        return (wanted, over_ceiling, None);
    }
    let capped = wanted - over_ceiling;
    let note = format!(
        "The limiter is off, so gain was held to {capped:+.1} dB to keep peaks under {:.1} dBTP; \
         the master will be about {over_ceiling:.1} LU quieter than the {:.1} LUFS target.",
        preset.target.true_peak, preset.target.lufs,
    );
    (capped, 0.0, Some(note))
}

/// Measure, work out the gain, correct for limiting, and return the final chain.
pub fn plan(
    ffmpeg: &Ffmpeg,
    input: &Path,
    preset: &Preset,
    ctx: ChainContext,
    verbose: bool,
) -> Result<Plan> {
    let pre_chain = pre_filters(preset).join(",");
    let pre = measure_loudness(ffmpeg, input, &pre_chain, verbose)?;
    if !pre.integrated_lufs.is_finite() || pre.integrated_lufs < -70.0 {
        bail!(
            "The input is silent or too quiet to measure ({} LUFS after the pre-filters). Nothing to master.",
            if pre.integrated_lufs.is_finite() { format!("{:.1}", pre.integrated_lufs) } else { "−∞".into() },
        );
    }

    let (mut gain, limiter_reduction_db, note) = initial_gain(preset, &pre);
    let mut warnings: Vec<String> = note.into_iter().collect();

    let target = preset.target.lufs;
    let measure = |g: f32| -> Result<f32> {
        Ok(measure_loudness(ffmpeg, input, &build_filter_chain(preset, g, ctx), verbose)?.integrated_lufs)
    };

    let mut best = (gain, measure(gain)?);
    if preset.limiter.enabled {
        let (mut below, mut above): (Option<f32>, Option<f32>) = (None, None);
        let (mut g, mut level) = best;
        for _ in 1..MAX_MEASUREMENTS {
            if (level - target).abs() <= LOUDNESS_TOLERANCE_LU { break; }
            if level < target { below = Some(g) } else { above = Some(g) }
            let next = match (below, above) {
                (Some(lo), Some(hi)) => (lo + hi) / 2.0,
                (Some(_), None)      => g + (target - level).max(MIN_SEARCH_STEP_DB),
                (None, Some(_))      => g - (level - target).max(MIN_SEARCH_STEP_DB),
                (None, None)         => unreachable!(),
            }.clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
            if (next - g).abs() < 0.05 { break; } // at the gain limit, or converged
            g = next;
            level = measure(g)?;
            if (level - target).abs() < (best.1 - target).abs() { best = (g, level); }
        }
    }
    gain = best.0;
    let chain = build_filter_chain(preset, gain, ctx);

    let total_limiting = (pre.true_peak_dbtp + gain - preset.target.true_peak).max(limiter_reduction_db);
    if preset.limiter.enabled && total_limiting > HEAVY_LIMITING_DB {
        warnings.push(format!(
            "The limiter is reducing peaks by about {total_limiting:.1} dB to reach {:.1} LUFS. \
             Sharp hits will be flattened. For more natural transients, lower the LUFS target \
             or turn on the compressor to tame the hits first.",
            preset.target.lufs,
        ));
    }

    Ok(Plan {
        gain_db: gain,
        limiter_reduction_db: total_limiting.max(0.0),
        filter_chain: chain,
        warnings,
    })
}

/// Compare a finished master with its targets. Returns one message per miss.
pub fn check_result(preset: &Preset, out: &Loudness) -> Vec<String> {
    let mut misses = vec![];
    let off = out.integrated_lufs - preset.target.lufs;
    if !out.integrated_lufs.is_finite() || off.abs() > 1.0 {
        misses.push(format!(
            "Loudness missed the target: {:.1} LUFS against {:.1} LUFS ({off:+.1} LU).",
            out.integrated_lufs, preset.target.lufs,
        ));
    }
    if out.true_peak_dbtp > preset.target.true_peak + PEAK_TOLERANCE_DB {
        misses.push(format!(
            "True peak is over the ceiling: {:.1} dBTP against {:.1} dBTP.",
            out.true_peak_dbtp, preset.target.true_peak,
        ));
    }
    misses
}

/// Map preset output config → ffmpeg codec name + extra args
fn codec_args(preset: &Preset) -> (&'static str, Vec<String>) {
    match preset.output.format.as_str() {
        "flac" => ("flac",        vec!["-compression_level".into(), "8".into()]),
        "mp3"  => ("libmp3lame",  vec!["-q:a".into(), "0".into()]),
        "aac"  => ("aac",         vec!["-b:a".into(), "320k".into()]),
        _      => {
            // Default: PCM WAV at chosen bit depth
            let codec = match preset.output.bit_depth {
                16 => "pcm_s16le",
                32 => "pcm_s32le",
                _  => "pcm_s24le",  // 24-bit default
            };
            (codec, vec![])
        }
    }
}

// ── Master run ────────────────────────────────────────────────────────────────

/// Render the planned chain to the output file.
pub fn render(
    ffmpeg:  &Ffmpeg,
    input:   &Path,
    output:  &Path,
    preset:  &Preset,
    plan:    &Plan,
    verbose: bool,
) -> Result<()> {
    let (codec, extra) = codec_args(preset);

    let sample_rate = preset.output.sample_rate.to_string();
    let input_str   = input.to_str().unwrap_or("");
    let output_str  = output.to_str().unwrap_or("");

    let mut args: Vec<&str> = vec![
        "-hide_banner",
        "-y",               // overwrite output if exists
        "-i", input_str,
        "-af", &plan.filter_chain,
        "-acodec", codec,
        "-ar", &sample_rate,
    ];
    for s in &extra {
        args.push(s.as_str());
    }
    args.push(output_str);

    ffmpeg.run_verbose(&args, verbose)?;
    Ok(())
}

// ── Tests (no FFmpeg needed) ──────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn loud(i: f32, tp: f32) -> Loudness {
        Loudness { integrated_lufs: i, true_peak_dbtp: tp, loudness_range_lu: 5.0, threshold_lufs: i - 10.0 }
    }
    const CTX: ChainContext = ChainContext { input_sample_rate: 44_100, limiter_latency: true };

    #[test]
    fn chain_order_and_oversampling() {
        let p = Preset::default();
        let chain = build_filter_chain(&p, 4.0, CTX);
        let hp = chain.find("highpass").unwrap();
        let vol = chain.find("volume=4.00dB").unwrap();
        let lim = chain.find("alimiter").unwrap();
        assert!(hp < vol && vol < lim, "{chain}");
        assert!(chain.contains("aresample=176400,alimiter"), "{chain}");
        assert!(chain.ends_with("aresample=44100"), "{chain}");
        assert!(chain.contains("level=0"), "auto-level must be off: {chain}");
        assert!(!chain.contains("loudnorm"), "{chain}");
    }

    #[test]
    fn limiter_sits_under_the_ceiling() {
        let p = Preset::default(); // ceiling −1.0 dBTP
        let chain = build_filter_chain(&p, 0.0, CTX);
        // −1.3 dB → 0.861
        assert!(chain.contains("limit=0.86"), "{chain}");
    }

    #[test]
    fn no_latency_option_on_old_ffmpeg() {
        let p = Preset::default();
        let old = ChainContext { limiter_latency: false, ..CTX };
        assert!(!build_filter_chain(&p, 0.0, old).contains("latency"));
    }

    #[test]
    fn gain_comes_from_the_target() {
        let p = Preset::default(); // −16 LUFS
        let (gain, limiting, note) = initial_gain(&p, &loud(-30.0, -22.0));
        assert_eq!(gain, 14.0);
        assert_eq!(limiting, 0.0);
        assert!(note.is_none());
    }

    #[test]
    fn peaky_input_reports_limiting() {
        let p = Preset::default();
        let (gain, limiting, _) = initial_gain(&p, &loud(-20.0, -0.9));
        assert_eq!(gain, 4.0);
        assert!((limiting - 4.1).abs() < 0.01, "{limiting}");
    }

    #[test]
    fn without_limiter_gain_is_capped_and_explained() {
        let mut p = Preset::default();
        p.limiter.enabled = false;
        let (gain, _, note) = initial_gain(&p, &loud(-20.0, -0.9));
        assert!((gain - (-0.1)).abs() < 0.01, "{gain}");
        assert!(note.unwrap().contains("limiter is off"));
    }

    #[test]
    fn result_check_flags_misses() {
        let p = Preset::default();
        assert!(check_result(&p, &loud(-16.3, -1.05)).is_empty());
        let misses = check_result(&p, &loud(-28.0, -0.9));
        assert_eq!(misses.len(), 1, "{misses:?}");
        assert!(misses[0].contains("-28.0"), "{}", misses[0]);
        assert_eq!(check_result(&p, &loud(-16.0, -0.5)).len(), 1);
    }
}
