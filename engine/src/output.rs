//! Works out whether the engine's audio reaches the output device bit-perfect, from what
//! PipeWire/PulseAudio report about our stream and its sink (`pactl -f json`, `pw-dump`).
//!
//! Bit-perfect here means: the engine applies no gain, the stream isn't attenuated, the
//! sink's graph runs at the track's sample rate (no resampling), the sink volume is either
//! 100% or applied in hardware, and the device format is wide enough for the track. Other
//! apps mixing sound into the same device at the same time is not detected.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::process::Command;

const PA_VOLUME_NORM: u64 = 65536;
/// Tolerance for PulseAudio/PipeWire 16-bit volume rounding near 100% (< 0.007 dB).
const PA_VOLUME_TOLERANCE: u64 = 16;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OutputInfo {
    pub device: String,
    pub sample_rate: u32,
    pub format: String,
    pub bit_perfect: bool,
    /// Why it isn't bit-perfect; empty when it is.
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamState {
    pub sink_index: u64,
    pub unity_volume: bool,
    pub muted: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SinkState {
    pub name: String,
    pub description: String,
    pub unity_volume: bool,
    pub hardware_volume: bool,
    pub graph_rate: u32,
    pub format: String,
}

/// Bits of precision the sink format carries (f32 holds 24-bit PCM exactly).
fn format_bits(format: &str) -> u32 {
    let f = format.to_ascii_uppercase();
    if f.starts_with("S16") || f.starts_with("U16") {
        16
    } else if f.starts_with("U8") || f.starts_with("S8") {
        8
    } else {
        24
    }
}

pub fn evaluate(stream: &StreamState, sink: &SinkState, source_rate: u32, source_bits: u32, engine_unity_gain: bool) -> OutputInfo {
    let mut reasons = Vec::new();
    if !engine_unity_gain || !stream.unity_volume || stream.muted {
        reasons.push("Volume or Sound Check is changing the level".to_string());
    }
    if source_rate > 0 && sink.graph_rate > 0 && sink.graph_rate != source_rate {
        reasons.push(format!(
            "Resampled from {} to {} kHz",
            fmt_khz(source_rate),
            fmt_khz(sink.graph_rate)
        ));
    }
    if !sink.unity_volume && !sink.hardware_volume {
        reasons.push("System volume is applied in software".to_string());
    }
    if source_bits > 0 && format_bits(&sink.format) < source_bits {
        reasons.push(format!("Output is {}-bit", format_bits(&sink.format)));
    }
    OutputInfo {
        device: if sink.description.is_empty() { sink.name.clone() } else { sink.description.clone() },
        sample_rate: sink.graph_rate,
        format: sink.format.clone(),
        bit_perfect: reasons.is_empty(),
        reasons,
    }
}

fn fmt_khz(hz: u32) -> String {
    let k = hz as f64 / 1000.0;
    if (k - k.round()).abs() < 1e-9 { format!("{}", k as u64) } else { format!("{:.1}", k) }
}

fn all_channels_unity(volume: &Value) -> bool {
    volume
        .as_object()
        .map(|chs| {
            !chs.is_empty()
                && chs.values().all(|c| {
                    c["value"]
                        .as_u64()
                        .is_some_and(|v| v.abs_diff(PA_VOLUME_NORM) <= PA_VOLUME_TOLERANCE)
                })
        })
        .unwrap_or(false)
}

fn json_cmd(cmd: &str, args: &[&str]) -> Option<Value> {
    let out = Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

/// ALSA card and device number behind the sound server's default sink; `None` when it isn't a
/// sound card (Bluetooth, network) or no sound server answers.
#[cfg(target_os = "linux")]
pub fn default_alsa_device() -> Option<(i32, u32)> {
    let info = json_cmd("pactl", &["-f", "json", "info"])?;
    let sinks = json_cmd("pactl", &["-f", "json", "list", "sinks"])?;
    alsa_device_of(&sinks, info["default_sink_name"].as_str()?)
}

#[cfg(target_os = "linux")]
fn alsa_device_of(sinks: &Value, name: &str) -> Option<(i32, u32)> {
    let sink = sinks.as_array()?.iter().find(|s| s["name"] == name)?;
    let number = |key: &str| sink["properties"][key].as_str()?.parse::<u32>().ok();
    Some((number("alsa.card")? as i32, number("alsa.device")?))
}

fn matches_pid(prop: &Value, pid_str: &str, pid: u32) -> bool {
    prop.as_str() == Some(pid_str) || prop.as_u64() == Some(u64::from(pid))
}

pub fn parse_stream(sink_inputs: &Value, pid: u32) -> Option<StreamState> {
    let pid_str = pid.to_string();
    let mut fallback = None;
    for s in sink_inputs.as_array()? {
        if !matches_pid(&s["properties"]["application.process.id"], &pid_str, pid) {
            continue;
        }
        let state = StreamState {
            sink_index: s["sink"].as_u64().unwrap_or(u64::MAX),
            unity_volume: all_channels_unity(&s["volume"]),
            muted: s["mute"].as_bool().unwrap_or(false),
        };
        // Prefer an uncorked (actively playing) stream over a corked leftover.
        if !s["corked"].as_bool().unwrap_or(false) {
            return Some(state);
        }
        if fallback.is_none() {
            fallback = Some(state);
        }
    }
    fallback
}

/// Sink volume/flags from `pactl list sinks`, plus its live graph format from `pw-dump`.
pub fn parse_sink(sinks: &Value, index: u64, pw_node: Option<&Value>) -> Option<SinkState> {
    let s = sinks.as_array()?.iter().find(|s| s["index"].as_u64() == Some(index))?;
    let flags = s["flags"].as_array().cloned().unwrap_or_default();
    let spec = s["sample_specification"].as_str().unwrap_or("");
    let spec_rate = spec.split_whitespace().find_map(|w| w.strip_suffix("Hz")?.parse().ok()).unwrap_or(0);
    let spec_format = spec.split_whitespace().next().unwrap_or("").to_string();
    let pw_entry = pw_node.and_then(|n| {
        let arr = n.as_array()?;
        arr.iter()
            .find(|item| item["type"].as_str() == Some("PipeWire:Interface:Node"))
            .or_else(|| arr.first())
    });
    let formats = pw_entry.and_then(|n| n.pointer("/info/params/Format")?.as_array());
    let live = formats.and_then(|fs| {
        fs.iter()
            .find(|f| f["rate"].as_u64().unwrap_or(0) > 0)
            .or_else(|| fs.first())
    });
    let graph_rate = live
        .and_then(|f| f["rate"].as_u64())
        .filter(|&r| r > 0)
        .map(|r| r as u32)
        .unwrap_or(spec_rate);
    let format = live
        .and_then(|f| f["format"].as_str())
        .filter(|f| !f.is_empty() && !f.eq_ignore_ascii_case("UNKNOWN"))
        .map(str::to_string)
        .unwrap_or(spec_format);
    Some(SinkState {
        name: s["name"].as_str().unwrap_or("").to_string(),
        description: s["description"].as_str().unwrap_or("").to_string(),
        unity_volume: all_channels_unity(&s["volume"]) && !s["mute"].as_bool().unwrap_or(false),
        hardware_volume: flags.iter().any(|f| f.as_str() == Some("HW_VOLUME_CTRL")),
        graph_rate,
        format,
    })
}

/// Probes the sound server for this process's stream. `None` if it can't be found (no
/// PulseAudio-compatible server, `pactl` missing, or nothing playing).
pub fn probe(source_rate: u32, source_bits: u32, engine_unity_gain: bool) -> Option<OutputInfo> {
    let inputs = json_cmd("pactl", &["-f", "json", "list", "sink-inputs"])?;
    let stream = parse_stream(&inputs, std::process::id())?;
    let sinks = json_cmd("pactl", &["-f", "json", "list", "sinks"])?;
    let name = sinks
        .as_array()?
        .iter()
        .find(|s| s["index"].as_u64() == Some(stream.sink_index))?["name"]
        .as_str()?
        .to_string();
    let node = json_cmd("pw-dump", &[name.as_str()]);
    let sink = parse_sink(&sinks, stream.sink_index, node.as_ref())?;
    Some(evaluate(&stream, &sink, source_rate, source_bits, engine_unity_gain))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn vol(v: u64) -> Value {
        json!({ "front-left": { "value": v }, "front-right": { "value": v } })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn finds_the_card_behind_a_sink() {
        let sinks = json!([
            { "name": "alsa_output.dac", "properties": { "alsa.card": "1", "alsa.device": "0" } },
            { "name": "bluez_output.phones", "properties": {} },
        ]);
        assert_eq!(alsa_device_of(&sinks, "alsa_output.dac"), Some((1, 0)));
        assert_eq!(alsa_device_of(&sinks, "bluez_output.phones"), None);
        assert_eq!(alsa_device_of(&sinks, "gone"), None);
    }

    #[test]
    fn parses_and_evaluates_pipewire_state() {
        let inputs = json!([
            { "sink": 7, "properties": { "application.process.id": "1" }, "volume": vol(1), "mute": false },
            { "sink": 3433, "properties": { "application.process.id": "42" }, "volume": vol(65536), "mute": false }
        ]);
        let stream = parse_stream(&inputs, 42).unwrap();
        assert_eq!(stream.sink_index, 3433);
        assert!(stream.unity_volume);

        let sinks = json!([{ "index": 3433, "name": "alsa_output.analog", "description": "Speakers",
            "sample_specification": "s32le 2ch 48000Hz", "volume": vol(36000), "mute": false,
            "flags": ["HARDWARE", "HW_VOLUME_CTRL"] }]);
        let node = json!([{ "info": { "params": { "Format": [{ "format": "S32LE", "rate": 44100 }] } } }]);
        let sink = parse_sink(&sinks, 3433, Some(&node)).unwrap();
        assert_eq!(sink.graph_rate, 44100);
        assert!(sink.hardware_volume);

        let ok = evaluate(&stream, &sink, 44100, 24, true);
        assert!(ok.bit_perfect, "{:?}", ok.reasons);
        assert_eq!(ok.device, "Speakers");

        let resampled = evaluate(&stream, &sink, 96000, 24, true);
        assert_eq!(resampled.reasons, vec!["Resampled from 96 to 44.1 kHz"]);
        assert!(!evaluate(&stream, &sink, 44100, 24, false).bit_perfect);

        let soft = SinkState { hardware_volume: false, ..sink.clone() };
        assert_eq!(evaluate(&stream, &soft, 44100, 24, true).reasons, vec!["System volume is applied in software"]);
        let s16 = SinkState { format: "S16LE".into(), ..sink };
        assert_eq!(evaluate(&stream, &s16, 44100, 24, true).reasons, vec!["Output is 16-bit"]);
    }

    #[test]
    fn prefers_uncorked_stream_and_tolerates_volume_rounding() {
        let inputs = json!([
            { "sink": 7, "corked": true, "properties": { "application.process.id": "42" }, "volume": vol(10000), "mute": false },
            { "sink": 9, "corked": false, "properties": { "application.process.id": "42" }, "volume": vol(65535), "mute": false }
        ]);
        let stream = parse_stream(&inputs, 42).unwrap();
        assert_eq!(stream.sink_index, 9);
        assert!(stream.unity_volume);

        let sinks = json!([{ "index": 9, "name": "alsa_output.dac", "description": "DAC",
            "sample_specification": "s32le 2ch 96000Hz", "volume": vol(65537), "mute": false,
            "flags": ["HARDWARE"] }]);
        let node = json!([
            { "type": "PipeWire:Interface:Port", "info": {} },
            { "type": "PipeWire:Interface:Node", "info": { "params": { "Format": [{ "format": "UNKNOWN", "rate": 0 }] } } }
        ]);
        let sink = parse_sink(&sinks, 9, Some(&node)).unwrap();
        assert_eq!(sink.graph_rate, 96000);
        assert_eq!(sink.format, "s32le");
        assert!(sink.unity_volume);
        assert!(evaluate(&stream, &sink, 96000, 24, true).bit_perfect);
    }
}
