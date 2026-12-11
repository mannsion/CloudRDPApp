//! Analyzing FreeRDP session logs for performance and protocol telemetry.
//!
//! Works with `INFO` logs for basic session metadata and shines with `DEBUG` /
//! `TRACE` logs, extracting negotiated GFX capsets, codecs, frame pacing gaps,
//! audio codecs, UDP multitransport offers, and unhandled DVC channel requests
//! (such as Microsoft Teams optimization channels).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Summary extracted from a FreeRDP session log file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionProfile {
    pub resolution: Option<String>,
    pub renderers: Vec<String>,
    pub transport: Option<String>,
    pub multitransport_events: Vec<String>,
    pub gfx_caps: Option<String>,
    pub gfx_caps_flags: Option<u32>,
    pub teams_webrtc_requested: bool,
    pub codec_counts: BTreeMap<String, usize>,
    pub audio_backends: Vec<String>,
    pub audio_formats: Vec<String>,
    pub dvcs_loaded: Vec<String>,
    pub dvcs_requested_unhandled: Vec<String>,
    pub frame_count: usize,
    pub active_fps_x10: Option<u32>,
    pub median_gap_ms: Option<u64>,
    pub p95_gap_ms: Option<u64>,
    pub max_gap_ms: Option<u64>,
    pub stalls_over_100ms: usize,
    pub stalls_over_250ms: usize,
    pub warning_counts: BTreeMap<String, usize>,
    pub error_counts: BTreeMap<String, usize>,
    pub log_lines: usize,
    pub has_debug_lines: bool,
}

/// Find the most recently modified non-empty `.log` file in `dir`.
pub fn latest_log_in(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("log") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(best_t, _)| mtime > *best_t) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, p)| p)
}

/// Parse the text of a FreeRDP session log.
pub fn analyze(text: &str) -> SessionProfile {
    let mut p = SessionProfile::default();
    let mut frame_timestamps_ms: Vec<u64> = Vec::new();
    let mut day_offset_ms: u64 = 0;
    let mut prev_raw_ts_ms: Option<u64> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        p.log_lines += 1;

        if line.contains("[DEBUG]") || line.contains("[TRACE]") {
            p.has_debug_lines = true;
        }

        // Resolution
        if let Some(rest) = after(line, "Update size to ") {
            let size: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == 'x').collect();
            if size.contains('x') {
                p.resolution = Some(size);
            }
        }

        // SDL3 renderer
        if let Some(rest) = after(line, "Created renderer: ") {
            let name = rest.trim().to_owned();
            if !name.is_empty() && !p.renderers.contains(&name) {
                p.renderers.push(name);
            }
        }

        // Transport (AVD WebSocket TCP vs UDP multitransport)
        if line.contains("com.freerdp.core.gateway.wst") && p.transport.is_none() {
            p.transport = Some("TCP WebSocket (AVD ARM gateway)".to_owned());
        }
        if line.contains("rdpemt") || line.contains("TUNNELTYPE_UDP") {
            p.transport = Some("UDP Multitransport (MS-RDPEMT)".to_owned());
        }
        if line.contains("Initiate Multitransport Request")
            || line.contains("declining UDP")
            || line.contains("declining lossy UDP")
            || line.contains("reliable UDP tunnel")
            || line.contains("AVD Managed Shortpath")
            || line.contains("UDP multitransport tunnel failed")
        {
            push_unique(&mut p.multitransport_events, strip_prefix(line));
        }

        // GFX negotiated capabilities
        if let Some(rest) = after(line, "RecvCapsConfirmPdu: ") {
            let trimmed = rest.trim();
            p.gfx_caps = Some(trimmed.to_owned());
            if let Some(flag_str) = after(trimmed, "flags: ") {
                let hex = flag_str.split_whitespace().next().unwrap_or("");
                if let Some(digits) = hex.strip_prefix("0x").or_else(|| hex.strip_prefix("0X"))
                    && let Ok(val) = u32::from_str_radix(digits, 16)
                {
                    p.gfx_caps_flags = Some(val);
                }
            }
        }

        // GFX codecs (Debug/Trace)
        for (needle, label) in [
            ("RDPGFX_CODECID_AVC444v2", "AVC444v2"),
            ("RDPGFX_CODECID_AVC444", "AVC444"),
            ("RDPGFX_CODECID_AVC420", "AVC420"),
            ("RDPGFX_CODECID_CLEARCODEC", "ClearCodec"),
            ("RDPGFX_CODECID_PLANAR", "Planar"),
            ("RDPGFX_CODECID_CAPROGRESSIVE", "Progressive"),
            ("RDPGFX_CODECID_CAVIDEO", "RemoteFX"),
            ("RDPGFX_CODECID_UNCOMPRESSED", "Uncompressed"),
            ("avc444_decompress", "AVC444"),
            ("avc420_decompress", "AVC420"),
        ] {
            if line.contains(needle) {
                *p.codec_counts.entry(label.to_owned()).or_insert(0) += 1;
                break;
            }
        }

        // Frame timestamps (Trace/Debug EndFrame or FrameAck)
        if line.contains("RecvEndFramePdu:") || line.contains("SendFrameAcknowledgePdu:") {
            if let Some(raw_ms) = parse_wlog_timestamp_ms(line) {
                if let Some(prev) = prev_raw_ts_ms
                    && raw_ms + 3_600_000 < prev
                {
                    day_offset_ms += 86_400_000;
                }
                prev_raw_ts_ms = Some(raw_ms);
                frame_timestamps_ms.push(raw_ms + day_offset_ms);
            } else {
                p.frame_count += 1;
            }
        }

        // Audio backends and negotiated formats
        if let Some(rest) = after(line, "Loaded ")
            && (line.contains("rdpsnd") || line.contains("audin"))
        {
            push_unique(&mut p.audio_backends, rest.trim().to_owned());
        }
        if (line.contains("rdpsnd") || line.contains("audin"))
            && (line.contains("WAVE_FORMAT_") || line.contains("formatTag=") || line.contains("Format["))
        {
            push_unique(&mut p.audio_formats, strip_prefix(line));
        }

        // Loaded DVCs
        if let Some(rest) = after(line, "Loading Dynamic Virtual Channel ") {
            let name = rest.split_whitespace().next().unwrap_or("").trim().to_owned();
            if !name.is_empty() && !p.dvcs_loaded.contains(&name) {
                p.dvcs_loaded.push(name);
            }
        }

        // Unhandled / rejected DVC creation requests (useful for spotting Teams DVCs!)
        if line.contains("com.microsoft.rdc.dvc.webrtc") || line.contains("MSTEAMS") {
            p.teams_webrtc_requested = true;
        }
        if line.contains("drdynvc")
            && (line.contains("no listener")
                || line.contains("listener not found")
                || line.contains("CreateRequest")
                || line.contains("MSTEAMS")
                || line.contains("WebRTC")
                || line.contains("webrtc"))
        {
            push_unique(&mut p.dvcs_requested_unhandled, strip_prefix(line));
        }

        // Warnings & errors
        if line.contains("[WARN]") {
            *p.warning_counts.entry(strip_prefix(line)).or_insert(0) += 1;
        } else if line.contains("[ERROR]") {
            *p.error_counts.entry(strip_prefix(line)).or_insert(0) += 1;
        }
    }

    if !frame_timestamps_ms.is_empty() {
        p.frame_count = frame_timestamps_ms.len();
        let mut active_gaps: Vec<u64> = Vec::new();
        for pair in frame_timestamps_ms.windows(2) {
            let gap = pair[1].saturating_sub(pair[0]);
            // Ignore idle periods > 2 s when computing active-burst frame pacing.
            if gap <= 2_000 {
                active_gaps.push(gap);
                if gap > 100 {
                    p.stalls_over_100ms += 1;
                }
                if gap > 250 {
                    p.stalls_over_250ms += 1;
                }
            }
        }
        if !active_gaps.is_empty() {
            active_gaps.sort_unstable();
            let n = active_gaps.len();
            let median = active_gaps[n / 2];
            let p95 = active_gaps[(n.saturating_sub(1) * 95) / 100];
            let max = *active_gaps.last().unwrap();
            let total_active_ms: u64 = active_gaps.iter().sum();
            p.median_gap_ms = Some(median);
            p.p95_gap_ms = Some(p95);
            p.max_gap_ms = Some(max);
            p.active_fps_x10 = (n as u64 * 10_000).checked_div(total_active_ms).map(|v| v as u32);
        }
    }

    p
}

/// Format a human-readable report for terminal output.
pub fn format_report(path: &Path, p: &SessionProfile) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Session log: {}", path.display());
    let _ = writeln!(
        out,
        "Lines:       {} ({})",
        p.log_lines,
        if p.has_debug_lines { "DEBUG/TRACE" } else { "INFO only" }
    );
    let _ = writeln!(out, "Resolution:  {}", p.resolution.as_deref().unwrap_or("unknown"));
    let _ = writeln!(
        out,
        "Renderer:    {}",
        if p.renderers.is_empty() { "unknown".to_owned() } else { p.renderers.join(", ") }
    );
    let _ = writeln!(out, "Transport:   {}", p.transport.as_deref().unwrap_or("unknown"));
    let gfx_display = match (p.gfx_caps.as_deref(), p.gfx_caps_flags) {
        (Some(raw), Some(flags)) => {
            let decoded = decode_gfx_caps_flags(flags);
            if decoded.is_empty() { raw.to_owned() } else { format!("{raw} [{}]", decoded.join(", ")) }
        }
        (Some(raw), None) => raw.to_owned(),
        (None, _) => "not logged (use Log detail = Debug)".to_owned(),
    };
    let _ = writeln!(out, "GFX caps:    {gfx_display}");

    if !p.codec_counts.is_empty() {
        let summary: Vec<String> = p.codec_counts.iter().map(|(k, v)| format!("{k} ({v})")).collect();
        let _ = writeln!(out, "GFX codecs:  {}", summary.join(", "));
    }

    if p.frame_count > 0 {
        let fps = p
            .active_fps_x10
            .map(|x| format!("{}.{} fps", x / 10, x % 10))
            .unwrap_or_else(|| "n/a".to_owned());
        let _ = writeln!(
            out,
            "Frames:      {} total, active burst ~{fps}, gap median/p95/max = {:?}/{:?}/{:?} ms, stalls >100ms={} >250ms={}",
            p.frame_count, p.median_gap_ms, p.p95_gap_ms, p.max_gap_ms, p.stalls_over_100ms, p.stalls_over_250ms
        );
    }

    if !p.dvcs_loaded.is_empty() {
        let _ = writeln!(out, "DVCs loaded: {}", p.dvcs_loaded.join(", "));
    }
    if !p.audio_backends.is_empty() {
        let _ = writeln!(out, "Audio:       {}", p.audio_backends.join("; "));
    }
    if !p.audio_formats.is_empty() {
        let _ = writeln!(out, "Audio fmts:");
        for fmt in p.audio_formats.iter().take(6) {
            let _ = writeln!(out, "  - {fmt}");
        }
    }
    if !p.multitransport_events.is_empty() {
        let _ = writeln!(out, "UDP / Multitransport:");
        for ev in &p.multitransport_events {
            let _ = writeln!(out, "  - {ev}");
        }
    }
    if !p.dvcs_requested_unhandled.is_empty() {
        let _ = writeln!(out, "DVC requests / Teams signals ({}):", p.dvcs_requested_unhandled.len());
        for ev in &p.dvcs_requested_unhandled {
            let _ = writeln!(out, "  - {ev}");
        }
    }
    if !p.warning_counts.is_empty() {
        let _ = writeln!(out, "Warnings ({}):", p.warning_counts.values().sum::<usize>());
        for (msg, count) in p.warning_counts.iter().take(8) {
            let _ = writeln!(out, "  - [{count}x] {msg}");
        }
    }
    if !p.error_counts.is_empty() {
        let _ = writeln!(out, "Errors ({}):", p.error_counts.values().sum::<usize>());
        for (msg, count) in p.error_counts.iter().take(8) {
            let _ = writeln!(out, "  - [{count}x] {msg}");
        }
    }

    let recs = recommendations(p);
    if !recs.is_empty() {
        let _ = writeln!(out, "\nObservations:");
        for rec in recs {
            let _ = writeln!(out, "  * {rec}");
        }
    }
    out
}

fn recommendations(p: &SessionProfile) -> Vec<String> {
    let mut out = Vec::new();
    if !p.has_debug_lines {
        out.push(
            "Log was captured at INFO detail. Set Advanced -> Log detail to Debug (or Trace for per-frame gaps) to see negotiated GFX caps, audio codecs, UDP Shortpath offers, and Teams DVC requests."
                .to_owned(),
        );
    }
    if p.renderers.iter().any(|r| r.eq_ignore_ascii_case("opengl")) {
        out.push(
            "SDL3 used the OpenGL renderer. Try Advanced -> SDL renderer = Vulkan to reduce texture-upload and compositor overhead."
                .to_owned(),
        );
    }
    if p.transport.as_deref().is_some_and(|t| t.starts_with("TCP WebSocket")) {
        out.push(
            "Session ran over TCP WebSocket (AVD ARM gateway). Packet loss or jitter will cause brief head-of-line stalls until UDP Shortpath is active."
                .to_owned(),
        );
    }
    if p.resolution
        .as_deref()
        .and_then(|r| r.split_once('x'))
        .and_then(|(w, h)| Some(w.parse::<u64>().ok()? * h.parse::<u64>().ok()?))
        .is_some_and(|px| px >= 8_000_000)
    {
        out.push(
            "Very high remote resolution (>= 8 MP). Try Graphics -> Frame pacing = Low latency and compare AVC 4:2:0 vs AVC 4:4:4 if scrolling or video stutters."
                .to_owned(),
        );
    }
    if p.gfx_caps_flags.is_some_and(|f| (f & 0x20) != 0) {
        let wide_hint = p
            .resolution
            .as_deref()
            .and_then(|r| r.split_once('x'))
            .and_then(|(w, _)| w.parse::<u32>().ok())
            .is_some_and(|w| w > 4096);
        if wide_hint {
            out.push(
                "Server confirmed RDPGFX_CAPS_FLAG_AVC_DISABLED (0x20), falling back to ClearCodec/RemoteFX instead of H.264/AVC. Because this monitor is wider than 4096 px, try Display -> Split ultrawide monitor = Automatic (> 4096 px) to keep each virtual monitor within Windows' H.264 encoder limit (or check host AVC Group Policy)."
                    .to_owned(),
            );
        } else {
            out.push(
                "Server confirmed RDPGFX_CAPS_FLAG_AVC_DISABLED (0x20), falling back to ClearCodec/RemoteFX instead of H.264/AVC. Check whether H.264/AVC encoding is disabled by host Group Policy."
                    .to_owned(),
            );
        }
    }
    if p.teams_webrtc_requested {
        out.push(
            "Remote VM requested Microsoft Teams VDI optimization DVC (WebRTC/Teams redirector), which has no Linux FreeRDP plugin yet."
                .to_owned(),
        );
    }
    if p.stalls_over_250ms > 0 {
        out.push(format!(
            "Observed {} frame stalls over 250 ms during active updates (p95 gap: {:?} ms).",
            p.stalls_over_250ms, p.p95_gap_ms
        ));
    }
    out
}

fn decode_gfx_caps_flags(flags: u32) -> Vec<&'static str> {
    let mut out = Vec::new();
    if flags & 0x01 != 0 {
        out.push("THINCLIENT");
    }
    if flags & 0x02 != 0 {
        out.push("SMALL_CACHE");
    }
    if flags & 0x10 != 0 {
        out.push("AVC420_ENABLED");
    }
    if flags & 0x20 != 0 {
        out.push("AVC_DISABLED");
    }
    if flags & 0x40 != 0 {
        out.push("AVC_THINCLIENT");
    }
    if flags & 0x100 != 0 {
        out.push("SCALEDMAP_DISABLE");
    }
    out
}

fn after<'a>(line: &'a str, needle: &str) -> Option<&'a str> {
    let idx = line.find(needle)?;
    Some(&line[idx + needle.len()..])
}

/// Strip leading `[HH:MM:SS:mmm] [pid:tid] [LEVEL][cat] - ` prefix if present.
fn strip_prefix(line: &str) -> String {
    after(line, "] - ").unwrap_or(line).trim().to_owned()
}

fn push_unique(vec: &mut Vec<String>, item: String) {
    if !item.is_empty() && !vec.contains(&item) {
        vec.push(item);
    }
}

/// Parse FreeRDP WLog timestamp `[HH:MM:SS:mmm]` at the start of a line into ms since midnight.
fn parse_wlog_timestamp_ms(line: &str) -> Option<u64> {
    let rest = line.strip_prefix('[')?;
    let end = rest.find(']')?;
    let mut parts = rest[..end].split(':');
    let h: u64 = parts.next()?.parse().ok()?;
    let m: u64 = parts.next()?.parse().ok()?;
    let s: u64 = parts.next()?.parse().ok()?;
    let ms: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || h >= 24 || m >= 60 || s >= 60 || ms >= 1000 {
        return None;
    }
    Some(((h * 3600) + (m * 60) + s) * 1000 + ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzes_debug_and_trace_session_log() {
        let sample = "\
[10:44:28:503] [1:2] [INFO][com.freerdp.client.SDL] - [preConnect]: Update size to 7680x2160
[10:44:28:560] [1:2] [INFO][com.freerdp.client.SDL] - [winpr_LogOutputFunction]: [SDL_LOG_CATEGORY_RENDER] Created renderer: vulkan
[10:44:31:001] [1:2] [INFO][com.freerdp.core.gateway.wst] - [wst_handle_ok_or_forbidden]: Got ARRAffinity cookie abc
[10:44:31:958] [1:2] [INFO][com.freerdp.channels.drdynvc.client] - [dvcman_load_addin]: Loading Dynamic Virtual Channel rdpgfx
[10:44:31:965] [1:2] [INFO][com.freerdp.channels.drdynvc.client] - [dvcman_load_addin]: Loading Dynamic Virtual Channel rdpsnd
[10:44:31:970] [1:2] [DEBUG][com.freerdp.channels.rdpgfx.client] - [rdpgfx_recv_caps_confirm_pdu]: RecvCapsConfirmPdu: version: RDPGFX_CAPVERSION_107 [0x000A0700] flags: 0x00000000
[10:44:32:000] [1:2] [TRACE][com.freerdp.channels.rdpgfx.client] - [rdpgfx_recv_end_frame_pdu]: RecvEndFramePdu: frameId: 1
[10:44:32:033] [1:2] [TRACE][com.freerdp.channels.rdpgfx.client] - [rdpgfx_recv_end_frame_pdu]: RecvEndFramePdu: frameId: 2
[10:44:32:066] [1:2] [TRACE][com.freerdp.channels.rdpgfx.client] - [rdpgfx_recv_end_frame_pdu]: RecvEndFramePdu: frameId: 3
[10:44:32:366] [1:2] [TRACE][com.freerdp.channels.rdpgfx.client] - [rdpgfx_recv_end_frame_pdu]: RecvEndFramePdu: frameId: 4
[10:44:32:400] [1:2] [DEBUG][com.freerdp.channels.drdynvc.client] - [drdynvc_process_create_request]: no listener for MSTEAMS
[10:44:32:410] [1:2] [DEBUG][com.freerdp.core.multitransport] - [multitransport_recv_request]: declining UDP, built without -DWITH_RDPEUDP=ON
";
        let p = analyze(sample);
        assert!(p.has_debug_lines);
        assert_eq!(p.resolution.as_deref(), Some("7680x2160"));
        assert_eq!(p.renderers, vec!["vulkan"]);
        assert_eq!(p.transport.as_deref(), Some("TCP WebSocket (AVD ARM gateway)"));
        assert_eq!(p.dvcs_loaded, vec!["rdpgfx", "rdpsnd"]);
        assert!(p.gfx_caps.as_deref().unwrap().contains("RDPGFX_CAPVERSION_107"));
        assert_eq!(p.frame_count, 4);
        assert_eq!(p.stalls_over_100ms, 1);
        assert_eq!(p.stalls_over_250ms, 1);
        assert_eq!(p.max_gap_ms, Some(300));
        assert_eq!(p.dvcs_requested_unhandled.len(), 1);
        assert_eq!(p.multitransport_events.len(), 1);

        let report = format_report(Path::new("/tmp/test.log"), &p);
        assert!(report.contains("7680x2160"));
        assert!(report.contains("MSTEAMS"));
        assert!(report.contains("300"));
    }

    #[test]
    fn parses_wlog_timestamps() {
        assert_eq!(parse_wlog_timestamp_ms("[00:00:01:250] rest"), Some(1250));
        assert_eq!(parse_wlog_timestamp_ms("[23:59:59:999] rest"), Some(86_399_999));
        assert_eq!(parse_wlog_timestamp_ms("no timestamp"), None);
    }

    #[test]
    fn decodes_avc_disabled_and_avd_webrtc_dvc() {
        let sample = "\
[17:39:34:313] [1:2] [INFO][com.freerdp.client.SDL] - [preConnect]: Update size to 7680x2160
[17:39:35:612] [1:2] [DEBUG][com.freerdp.channels.rdpgfx.client] - [rdpgfx_recv_caps_confirm_pdu]: RecvCapsConfirmPdu: version: RDPGFX_CAPVERSION_115 [0x000B0500] flags: 0x00000020
[17:39:36:100] [1:2] [DEBUG][com.freerdp.channels.drdynvc.client] - [dvcman_create_channel]: no listener for 'com.microsoft.rdc.dvc.webrtc.1'
";
        let p = analyze(sample);
        assert_eq!(p.gfx_caps_flags, Some(0x20));
        assert!(p.teams_webrtc_requested);
        let report = format_report(Path::new("/tmp/avd.log"), &p);
        assert!(report.contains("AVC_DISABLED"));
        assert!(report.contains("Split ultrawide monitor"));
        assert!(report.contains("Teams VDI optimization"));
    }
}
