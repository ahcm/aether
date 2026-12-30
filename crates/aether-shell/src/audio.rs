//! Audio sink/source volume and mute control via PipeWire (`wpctl`) with PulseAudio (`pactl`) fallback.

use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeAction {
    Up(u32),
    Down(u32),
    ToggleMute,
    ToggleMicMute,
}

/// Queries the current default audio sink volume/mute state for permanent status-bar display.
pub fn query_volume_status() -> Option<String> {
    if let Ok(out) = Command::new("wpctl")
        .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            return Some(format_wpctl_status(&text, false));
        }
    }
    if let Ok(vol_out) = Command::new("pactl")
        .args(["get-sink-volume", "@DEFAULT_SINK@"])
        .output()
    {
        if vol_out.status.success() {
            let mute_out = Command::new("pactl")
                .args(["get-sink-mute", "@DEFAULT_SINK@"])
                .output()
                .ok();
            let muted = mute_out
                .as_ref()
                .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("yes"));
            let text = String::from_utf8_lossy(&vol_out.stdout);
            return Some(format_pactl_status(&text, muted));
        }
    }
    None
}

/// Applies `action` to the default audio sink/source and returns a concise uppercase OSD label
/// (e.g. `VOL 65%`, `VOL 65% MUTE`, `MIC MUTE`, `MIC ON`).
pub fn apply_volume_action(action: VolumeAction) -> Result<String, String> {
    if let Some(res) = try_wpctl(action) {
        return res;
    }
    if let Some(res) = try_pactl(action) {
        return res;
    }
    Err("NO AUDIO CTL".to_owned())
}

fn try_wpctl(action: VolumeAction) -> Option<Result<String, String>> {
    let args: Vec<String> = match action {
        VolumeAction::Up(pct) => vec![
            "set-volume".to_owned(),
            "-l".to_owned(),
            "1.5".to_owned(),
            "@DEFAULT_AUDIO_SINK@".to_owned(),
            format!("{pct}%+"),
        ],
        VolumeAction::Down(pct) => vec![
            "set-volume".to_owned(),
            "@DEFAULT_AUDIO_SINK@".to_owned(),
            format!("{pct}%-"),
        ],
        VolumeAction::ToggleMute => vec![
            "set-mute".to_owned(),
            "@DEFAULT_AUDIO_SINK@".to_owned(),
            "toggle".to_owned(),
        ],
        VolumeAction::ToggleMicMute => vec![
            "set-mute".to_owned(),
            "@DEFAULT_AUDIO_SOURCE@".to_owned(),
            "toggle".to_owned(),
        ],
    };
    let status = Command::new("wpctl").args(&args).status().ok()?;
    if !status.success() {
        return Some(Err("WPCTL ERR".to_owned()));
    }
    let target = if matches!(action, VolumeAction::ToggleMicMute) {
        "@DEFAULT_AUDIO_SOURCE@"
    } else {
        "@DEFAULT_AUDIO_SINK@"
    };
    let out = Command::new("wpctl")
        .args(["get-volume", target])
        .output()
        .ok()?;
    if !out.status.success() {
        return Some(Ok(if matches!(action, VolumeAction::ToggleMicMute) {
            "MIC TOGGLE".to_owned()
        } else {
            "VOL OK".to_owned()
        }));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Some(Ok(format_wpctl_status(
        &text,
        matches!(action, VolumeAction::ToggleMicMute),
    )))
}

fn try_pactl(action: VolumeAction) -> Option<Result<String, String>> {
    let args: Vec<String> = match action {
        VolumeAction::Up(pct) => vec![
            "set-sink-volume".to_owned(),
            "@DEFAULT_SINK@".to_owned(),
            format!("+{pct}%"),
        ],
        VolumeAction::Down(pct) => vec![
            "set-sink-volume".to_owned(),
            "@DEFAULT_SINK@".to_owned(),
            format!("-{pct}%"),
        ],
        VolumeAction::ToggleMute => vec![
            "set-sink-mute".to_owned(),
            "@DEFAULT_SINK@".to_owned(),
            "toggle".to_owned(),
        ],
        VolumeAction::ToggleMicMute => vec![
            "set-source-mute".to_owned(),
            "@DEFAULT_SOURCE@".to_owned(),
            "toggle".to_owned(),
        ],
    };
    let status = Command::new("pactl").args(&args).status().ok()?;
    if !status.success() {
        return Some(Err("PACTL ERR".to_owned()));
    }
    if matches!(action, VolumeAction::ToggleMicMute) {
        let mute_out = Command::new("pactl")
            .args(["get-source-mute", "@DEFAULT_SOURCE@"])
            .output()
            .ok();
        let muted = mute_out
            .as_ref()
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("yes"));
        return Some(Ok(if muted { "MIC MUTE" } else { "MIC ON" }.to_owned()));
    }
    let vol_out = Command::new("pactl")
        .args(["get-sink-volume", "@DEFAULT_SINK@"])
        .output()
        .ok();
    let mute_out = Command::new("pactl")
        .args(["get-sink-mute", "@DEFAULT_SINK@"])
        .output()
        .ok();
    let vol_txt = vol_out
        .as_ref()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let muted = mute_out
        .as_ref()
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("yes"));
    Some(Ok(format_pactl_status(&vol_txt, muted)))
}

/// Parses `wpctl get-volume` output (`"Volume: 0.65 [MUTED]"`) into a status-bar label.
pub fn format_wpctl_status(output: &str, is_mic: bool) -> String {
    let muted = output.contains("[MUTED]");
    if is_mic {
        return if muted { "MIC MUTE" } else { "MIC ON" }.to_owned();
    }
    let pct = output
        .split_whitespace()
        .find_map(|tok| tok.parse::<f32>().ok())
        .map(|v| (v * 100.0).round().clamp(0.0, 200.0) as u32);
    match (pct, muted) {
        (Some(p), true) => format!("VOL {p}% MUTE"),
        (Some(p), false) => format!("VOL {p}%"),
        (None, true) => "VOL MUTE".to_owned(),
        (None, false) => "VOL OK".to_owned(),
    }
}

/// Parses `pactl get-sink-volume` output into a status-bar label.
pub fn format_pactl_status(output: &str, muted: bool) -> String {
    let pct = output.split_whitespace().find_map(|tok| {
        tok.strip_suffix('%')
            .and_then(|n| n.parse::<u32>().ok())
    });
    match (pct, muted) {
        (Some(p), true) => format!("VOL {p}% MUTE"),
        (Some(p), false) => format!("VOL {p}%"),
        (None, true) => "VOL MUTE".to_owned(),
        (None, false) => "VOL OK".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_wpctl_and_pactl_volume_outputs() {
        assert_eq!(format_wpctl_status("Volume: 0.65\n", false), "VOL 65%");
        assert_eq!(
            format_wpctl_status("Volume: 0.40 [MUTED]\n", false),
            "VOL 40% MUTE"
        );
        assert_eq!(format_wpctl_status("Volume: 1.00 [MUTED]\n", true), "MIC MUTE");
        assert_eq!(format_wpctl_status("Volume: 1.00\n", true), "MIC ON");
        assert_eq!(
            format_pactl_status("Volume: front-left: 49152 /  75% / -7.50 dB", false),
            "VOL 75%"
        );
        assert_eq!(
            format_pactl_status("Volume: front-left: 49152 /  75% / -7.50 dB", true),
            "VOL 75% MUTE"
        );
    }
}
