//! End-to-end: generate test tracks with FFmpeg, master them, and check the
//! report. Skipped (passes with a note) when FFmpeg isn't installed.

use std::path::{Path, PathBuf};
use std::process::Command;

fn have_ffmpeg() -> bool {
    Command::new("ffmpeg").arg("-version").output().map(|o| o.status.success()).unwrap_or(false)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mastacraf-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ffmpeg(args: &[&str]) {
    let ok = Command::new("ffmpeg").args(["-v", "error", "-y"]).args(args).status().unwrap().success();
    assert!(ok, "ffmpeg failed: {args:?}");
}

/// Run `mastacraf master` from `dir` and return the parsed report.
fn master(dir: &Path, input: &str, preset: &str) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_mastacraf"))
        .current_dir(dir)
        .args(["master", input, "-p", preset, "-o", "out", "--no-visualize"])
        .output()
        .unwrap();
    assert!(out.status.success(), "mastacraf failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let stem = Path::new(input).file_stem().unwrap().to_str().unwrap();
    let report = dir.join("out").join(stem).join(format!("{stem}_master_report.json"));
    serde_json::from_str(&std::fs::read_to_string(report).unwrap()).unwrap()
}

fn post(r: &serde_json::Value, key: &str) -> f64 {
    r["post_analysis"][key].as_f64().unwrap()
}

#[test]
fn steady_material_lands_on_target() {
    if !have_ffmpeg() { eprintln!("skipped: ffmpeg not installed"); return; }
    let dir = scratch("steady");
    ffmpeg(&["-f", "lavfi", "-i", "anoisesrc=c=pink:a=0.05:d=12", "-f", "lavfi", "-i", "sine=f=55:d=12",
             "-filter_complex", "[0][1]amix=inputs=2,pan=stereo|c0=c0|c1=c0,volume=-12dB",
             "-ar", "44100", dir.join("steady.wav").to_str().unwrap()]);
    let r = master(&dir, "steady.wav", "default");
    assert!((post(&r, "integrated_lufs") + 16.0).abs() <= 1.0, "{}", r["post_analysis"]);
    assert!(post(&r, "true_peak_dbtp") <= -0.9, "{}", r["post_analysis"]);
    assert_eq!(r["warnings"].as_array().unwrap().len(), 0, "{}", r["warnings"]);
}

#[test]
fn quiet_material_with_sharp_hits_still_lands_on_target() {
    // The case that used to come out at −28 LUFS against a −16 target.
    if !have_ffmpeg() { eprintln!("skipped: ffmpeg not installed"); return; }
    let dir = scratch("clicks");
    ffmpeg(&["-f", "lavfi", "-i", "anoisesrc=c=pink:a=0.02:d=12",
             "-f", "lavfi", "-i", "aevalsrc='if(lt(mod(t\\,2)\\,0.004)\\,0.95*sin(2*PI*2000*t)\\,0)':d=12:s=44100",
             "-filter_complex", "[0][1]amix=inputs=2:normalize=0,pan=stereo|c0=c0|c1=0.9*c0",
             "-ar", "44100", dir.join("clicks.wav").to_str().unwrap()]);
    let r = master(&dir, "clicks.wav", "default");
    assert!((post(&r, "integrated_lufs") + 16.0).abs() <= 1.0, "{}", r["post_analysis"]);
    assert!(post(&r, "true_peak_dbtp") <= -0.9, "{}", r["post_analysis"]);
    // Heavy limiting is reported, not hidden.
    let warnings = r["warnings"].as_array().unwrap();
    assert!(warnings.iter().any(|w| w.as_str().unwrap().contains("limiter")), "{warnings:?}");
}

#[test]
fn stereo_reports_phase_correlation() {
    if !have_ffmpeg() { eprintln!("skipped: ffmpeg not installed"); return; }
    let dir = scratch("phase");
    ffmpeg(&["-f", "lavfi", "-i", "sine=f=220:d=6", "-af", "pan=stereo|c0=c0|c1=c0,volume=-18dB",
             "-ar", "44100", dir.join("mono_in_stereo.wav").to_str().unwrap()]);
    let r = master(&dir, "mono_in_stereo.wav", "default");
    let corr = r["post_analysis"]["extended"]["phase_correlation"].as_f64()
        .expect("phase correlation should be measured for stereo");
    assert!(corr > 0.95, "identical channels should correlate: {corr}");
}
