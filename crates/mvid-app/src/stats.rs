//! Video statistics for the overlay: a compact summary of libwebrtc's
//! `getStats()` report for one video stream, sent or received.

use std::time::Instant;

use livekit::webrtc::stats::{
    CandidatePairStats, IceCandidatePairState, IceCandidateType, IceServerTransportProtocol,
    InboundRtpStats, OutboundRtpStats, QualityLimitationReason, RtcStats,
};

use crate::media::TileKey;

/// How a stream travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Via {
    /// Through the video bridge (LiveKit SFU).
    Sfu,
    /// Directly to/from this Mumble session.
    P2p { peer: u32 },
}

/// A raw report for one tile, from one connection.
#[derive(Clone, Debug)]
pub struct StatsReport {
    pub tile: TileKey,
    pub via: Via,
    pub stats: Vec<RtcStats>,
}

/// Summary shown in the overlay. `None` = not known (yet).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoStats {
    /// "P2P", "P2P → alice", "SFU".
    pub label: String,
    /// We send this stream (local preview) rather than receive it.
    pub outbound: bool,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub bitrate_kbps: Option<f64>,
    /// Encoder's target (outbound).
    pub target_kbps: Option<f64>,
    pub codec: String,
    pub loss_pct: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub rtt_ms: Option<f64>,
    /// Frames dropped by the receiver (inbound).
    pub frames_dropped: Option<u64>,
    /// Network path of the selected candidate pair: "host udp",
    /// "relay tcp (via tls)".
    pub path: String,
    /// What limits the encoder: "none", "bandwidth", "cpu", "other".
    pub limited_by: String,
    /// Encoder or decoder implementation (e.g. "libvpx").
    pub implementation: String,
    /// Captured size and rate (outbound).
    pub source: Option<(u32, u32, f64)>,
    /// Active simulcast layers (outbound, > 1 only with simulcast).
    pub layers: usize,
    /// The screen share's computer audio on the same connection, if any.
    pub audio: Option<AudioStats>,
}

/// Summary of a stream's audio ("opus 2ch · 128 kbps · −18 dB").
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioStats {
    pub codec: String,
    /// Channels negotiated for the codec (2 = stereo); 0 = not known.
    pub channels: u32,
    pub kbps: Option<f64>,
    /// Level in dBFS (RTC `audioLevel`, else the local meter).
    pub level_dbfs: Option<f64>,
}

impl AudioStats {
    /// The overlay line.
    pub fn line(&self) -> String {
        let codec = if self.codec.is_empty() {
            "–"
        } else {
            &self.codec
        };
        let mut l = format!("audio {codec}");
        if self.channels > 0 {
            l.push_str(&format!(" {}ch", self.channels));
        }
        l.push_str(&format!(" · {}", opt(self.kbps, " kbps", 0)));
        if let Some(db) = self.level_dbfs {
            if db <= -119.0 {
                l.push_str(" · silent");
            } else {
                l.push_str(&format!(" · {db:.0} dB"));
            }
        }
        l
    }
}

/// Counters remembered between polls to turn totals into rates.
#[derive(Clone, Debug, Default)]
pub struct Counters {
    bytes: u64,
    audio_bytes: u64,
    packets_received: u64,
    packets_lost: i64,
    at: Option<Instant>,
}

/// Summarize `stats` (one connection's report for one video stream).
/// `prev` are the counters of the last poll of the same stream.
pub fn summarize(
    stats: &[RtcStats],
    prev: Option<&Counters>,
    now: Instant,
) -> (VideoStats, Counters) {
    let mut s = VideoStats::default();
    let inbound: Vec<&InboundRtpStats> = stats
        .iter()
        .filter_map(|r| match r {
            RtcStats::InboundRtp(i) if i.stream.kind != "audio" => Some(i),
            _ => None,
        })
        .collect();
    let outbound: Vec<&OutboundRtpStats> = stats
        .iter()
        .filter_map(|r| match r {
            RtcStats::OutboundRtp(o) if o.stream.kind != "audio" => Some(o),
            _ => None,
        })
        .collect();
    let mut counters = Counters {
        at: Some(now),
        ..Default::default()
    };
    let dt = prev
        .and_then(|p| p.at)
        .map(|t| now.saturating_duration_since(t).as_secs_f64())
        .filter(|d| *d > 0.05);
    let rate = |bytes: u64, prev_bytes: Option<u64>| -> Option<f64> {
        let d = dt?;
        let pb = prev_bytes?;
        Some(bytes.saturating_sub(pb) as f64 * 8.0 / d / 1000.0)
    };

    let codec_id;
    let transport_id;
    if let Some(i) = inbound
        .iter()
        .max_by_key(|i| i.inbound.bytes_received)
        .copied()
    {
        s.width = i.inbound.frame_width;
        s.height = i.inbound.frame_height;
        s.fps = i.inbound.frames_per_second;
        s.frames_dropped = Some(u64::from(i.inbound.frames_dropped));
        s.implementation = i.inbound.decoder_implementation.clone();
        s.jitter_ms = Some(i.received.jitter * 1000.0);
        counters.bytes = i.inbound.bytes_received;
        counters.packets_received = i.received.packets_received;
        counters.packets_lost = i.received.packets_lost;
        // Counters that went down belong to a new connection (re-watch,
        // renegotiation): start over instead of showing 0 kbps.
        let prev = prev.filter(|p| {
            counters.bytes >= p.bytes && counters.packets_received >= p.packets_received
        });
        s.bitrate_kbps = rate(counters.bytes, prev.map(|p| p.bytes));
        let (recv, lost) = match prev.filter(|_| dt.is_some()) {
            Some(p) => (
                counters.packets_received.saturating_sub(p.packets_received) as f64,
                (counters.packets_lost - p.packets_lost).max(0) as f64,
            ),
            None => (
                counters.packets_received as f64,
                counters.packets_lost.max(0) as f64,
            ),
        };
        s.loss_pct = (recv + lost > 0.0).then(|| lost / (recv + lost) * 100.0);
        codec_id = i.stream.codec_id.clone();
        transport_id = i.stream.transport_id.clone();
    } else if !outbound.is_empty() {
        s.outbound = true;
        let active: Vec<&OutboundRtpStats> = outbound
            .iter()
            .copied()
            .filter(|o| o.outbound.active)
            .collect();
        s.layers = active.len();
        let pool = if active.is_empty() {
            &outbound
        } else {
            &active
        };
        let top = pool
            .iter()
            .max_by_key(|o| u64::from(o.outbound.frame_width) * u64::from(o.outbound.frame_height))
            .copied();
        counters.bytes = outbound.iter().map(|o| o.sent.bytes_sent).sum();
        let prev = prev.filter(|p| counters.bytes >= p.bytes);
        s.bitrate_kbps = rate(counters.bytes, prev.map(|p| p.bytes));
        let target: f64 = active.iter().map(|o| o.outbound.target_bitrate).sum();
        s.target_kbps = (target > 0.0).then_some(target / 1000.0);
        if let Some(o) = top {
            s.width = o.outbound.frame_width;
            s.height = o.outbound.frame_height;
            s.fps = o.outbound.frames_per_second;
            s.implementation = o.outbound.encoder_implementation.clone();
            s.limited_by = match o.outbound.quality_limitation_reason {
                QualityLimitationReason::None => "none",
                QualityLimitationReason::Cpu => "cpu",
                QualityLimitationReason::Bandwidth => "bandwidth",
                QualityLimitationReason::Other => "other",
            }
            .into();
            codec_id = o.stream.codec_id.clone();
            transport_id = o.stream.transport_id.clone();
        } else {
            codec_id = String::new();
            transport_id = String::new();
        }
        // What the receiver(s) report back: worst loss, its jitter and RTT.
        for r in stats {
            if let RtcStats::RemoteInboundRtp(ri) = r
                && ri.stream.kind != "audio"
            {
                let loss = ri.remote_inbound.fraction_lost * 100.0;
                if s.loss_pct.is_none_or(|l| loss > l) {
                    s.loss_pct = Some(loss);
                    s.jitter_ms = Some(ri.received.jitter * 1000.0);
                }
                // 0 ms is a real value on a LAN/localhost: trust it once
                // at least one RTT measurement exists.
                let rtt = ri.remote_inbound.round_trip_time * 1000.0;
                if ri.remote_inbound.round_trip_time_measurements > 0
                    && s.rtt_ms.is_none_or(|r| rtt > r)
                {
                    s.rtt_ms = Some(rtt);
                }
            }
            if let RtcStats::MediaSource(m) = r
                && m.source.kind != "audio"
                && m.video.width > 0
            {
                s.source = Some((m.video.width, m.video.height, m.video.frames_per_second));
            }
        }
    } else {
        return (s, counters);
    }

    s.codec = stats
        .iter()
        .find_map(|r| match r {
            RtcStats::Codec(c) if !codec_id.is_empty() && c.rtc.id == codec_id => Some(
                c.codec
                    .mime_type
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .to_string(),
            ),
            _ => None,
        })
        .unwrap_or_default();

    if let Some(pair) = selected_pair(stats, &transport_id) {
        // STUN ping round trip on the media path (to the peer in P2P, to
        // the SFU otherwise). Accept 0 ms once responses arrived; fall back
        // to the average when the current value is not reported yet.
        let cp = &pair.candidate_pair;
        if cp.responses_received > 0 {
            let rtt = if cp.current_round_trip_time > 0.0 {
                cp.current_round_trip_time
            } else {
                cp.total_round_trip_time / cp.responses_received as f64
            };
            s.rtt_ms = Some(rtt * 1000.0);
        }
        s.path = candidate_path(stats, &pair.candidate_pair.local_candidate_id);
    }
    s.audio = summarize_audio(stats, prev, &mut counters, dt);
    (s, counters)
}

/// The audio part of a report (inbound or outbound RTP of kind `audio`).
fn summarize_audio(
    stats: &[RtcStats],
    prev: Option<&Counters>,
    counters: &mut Counters,
    dt: Option<f64>,
) -> Option<AudioStats> {
    let inbound = stats
        .iter()
        .filter_map(|r| match r {
            RtcStats::InboundRtp(i) if i.stream.kind == "audio" => Some(i),
            _ => None,
        })
        .max_by_key(|i| i.inbound.bytes_received);
    let outbound = stats
        .iter()
        .filter_map(|r| match r {
            RtcStats::OutboundRtp(o) if o.stream.kind == "audio" => Some(o),
            _ => None,
        })
        .max_by_key(|o| o.sent.bytes_sent);
    let (bytes, codec_id, level) = if let Some(i) = inbound {
        (
            i.inbound.bytes_received,
            i.stream.codec_id.clone(),
            Some(i.inbound.audio_level).filter(|_| i.inbound.total_samples_received > 0),
        )
    } else if let Some(o) = outbound {
        let level = stats.iter().find_map(|r| match r {
            RtcStats::MediaSource(m)
                if m.source.kind == "audio" && m.audio.total_samples_duration > 0.0 =>
            {
                Some(m.audio.audio_level)
            }
            _ => None,
        });
        (o.sent.bytes_sent, o.stream.codec_id.clone(), level)
    } else {
        return None;
    };
    counters.audio_bytes = bytes;
    let kbps = match (dt, prev) {
        (Some(d), Some(p)) if bytes >= p.audio_bytes && p.audio_bytes > 0 => {
            Some((bytes - p.audio_bytes) as f64 * 8.0 / d / 1000.0)
        }
        _ => None,
    };
    let (codec, channels) = stats
        .iter()
        .find_map(|r| match r {
            RtcStats::Codec(c) if !codec_id.is_empty() && c.rtc.id == codec_id => Some((
                c.codec
                    .mime_type
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase(),
                c.codec.channels,
            )),
            _ => None,
        })
        .unwrap_or_default();
    Some(AudioStats {
        codec,
        channels,
        kbps,
        level_dbfs: level.map(|l| f64::from(crate::media::audio::to_dbfs(l as f32))),
    })
}

/// The transport's selected candidate pair (or a nominated, succeeded one).
fn selected_pair<'a>(stats: &'a [RtcStats], transport_id: &str) -> Option<&'a CandidatePairStats> {
    let selected: Vec<&str> = stats
        .iter()
        .filter_map(|r| match r {
            RtcStats::Transport(t)
                if !t.transport.selected_candidate_pair_id.is_empty()
                    && (transport_id.is_empty() || t.rtc.id == transport_id) =>
            {
                Some(t.transport.selected_candidate_pair_id.as_str())
            }
            _ => None,
        })
        .collect();
    let pairs = || {
        stats.iter().filter_map(|r| match r {
            RtcStats::CandidatePair(p) => Some(p),
            _ => None,
        })
    };
    pairs()
        .find(|p| selected.contains(&p.rtc.id.as_str()))
        .or_else(|| {
            pairs().find(|p| {
                p.candidate_pair.nominated
                    && p.candidate_pair.state == Some(IceCandidatePairState::Succeeded)
            })
        })
}

/// "host udp", "srflx udp", "relay tcp (via tls)" for a local candidate.
fn candidate_path(stats: &[RtcStats], local_id: &str) -> String {
    stats
        .iter()
        .find_map(|r| match r {
            RtcStats::LocalCandidate(c) if c.rtc.id == local_id => {
                let c = &c.local_candidate;
                let kind = match c.candidate_type {
                    Some(IceCandidateType::Host) => "host",
                    Some(IceCandidateType::Srflx) => "srflx",
                    Some(IceCandidateType::Prflx) => "prflx",
                    Some(IceCandidateType::Relay) => "relay",
                    None => "?",
                };
                let mut p = format!("{kind} {}", c.protocol);
                if let Some(rp) = c.relay_protocol {
                    p.push_str(match rp {
                        IceServerTransportProtocol::Udp => " (via udp)",
                        IceServerTransportProtocol::Tcp => " (via tcp)",
                        IceServerTransportProtocol::Tls => " (via tls)",
                    });
                }
                Some(p.trim().to_string())
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// "12 ms", "<1 ms", or "–" when unknown.
fn ping(v: Option<f64>) -> String {
    match v {
        Some(ms) if ms < 1.0 => "<1 ms".into(),
        Some(ms) => format!("{ms:.0} ms"),
        None => "–".into(),
    }
}

/// Who the ping goes to, from the label ("SFU", "P2P → alice", "P2P").
fn ping_target(label: &str) -> String {
    if label.starts_with("SFU") {
        "to server".into()
    } else if let Some((_, peer)) = label.split_once('→') {
        format!("to {}", peer.trim())
    } else {
        "to peer".into()
    }
}

fn opt(v: Option<f64>, unit: &str, decimals: usize) -> String {
    match v {
        Some(v) => format!("{v:.decimals$}{unit}"),
        None => "–".into(),
    }
}

/// Overlay lines for one summary.
pub fn format_lines(s: &VideoStats) -> Vec<String> {
    let mut lines = Vec::new();
    let dir = if s.outbound { "sending" } else { "receiving" };
    lines.push(format!("{} · {dir}", s.label));
    if s.width == 0 {
        lines.push("waiting for video…".into());
    } else {
        let mut l = format!("{}x{} @ {:.1} fps", s.width, s.height, s.fps);
        if let Some(d) = s.frames_dropped {
            l.push_str(&format!(" · dropped {d}"));
        }
        lines.push(l);
    }
    if let Some((w, h, fps)) = s.source {
        lines.push(format!("capture {w}x{h} @ {fps:.0} fps"));
    }
    let codec = if s.codec.is_empty() { "–" } else { &s.codec };
    let mut l = format!("{codec} · {}", opt(s.bitrate_kbps, " kbps", 0));
    if let Some(t) = s.target_kbps {
        l.push_str(&format!(" (target {t:.0})"));
    }
    if s.layers > 1 {
        l.push_str(&format!(" · {} layers", s.layers));
    }
    lines.push(l);
    if let Some(a) = &s.audio {
        lines.push(a.line());
    }
    lines.push(format!(
        "ping {} ({})",
        ping(s.rtt_ms),
        ping_target(&s.label)
    ));
    lines.push(format!(
        "loss {} · jitter {}",
        opt(s.loss_pct, "%", 1),
        opt(s.jitter_ms, " ms", 0)
    ));
    if !s.path.is_empty() {
        lines.push(format!("path {}", s.path));
    }
    if s.outbound && !s.limited_by.is_empty() {
        lines.push(format!("limited by {}", s.limited_by));
    }
    if !s.implementation.is_empty() {
        let what = if s.outbound { "encoder" } else { "decoder" };
        lines.push(format!("{what} {}", s.implementation));
    }
    lines
}

/// Two lines per connection, for a local share with several (one block of
/// [`format_lines`] each would not fit a tile).
pub fn format_compact(s: &VideoStats) -> Vec<String> {
    let codec = if s.codec.is_empty() { "–" } else { &s.codec };
    let size = if s.width == 0 {
        "waiting".to_string()
    } else {
        format!("{}x{}@{:.0}", s.width, s.height, s.fps)
    };
    let mut second = format!(
        "  ping {} · loss {}",
        ping(s.rtt_ms),
        opt(s.loss_pct, "%", 1)
    );
    if !s.path.is_empty() {
        second.push_str(&format!(" · {}", s.path));
    }
    if s.outbound && !s.limited_by.is_empty() && s.limited_by != "none" {
        second.push_str(&format!(" · limited by {}", s.limited_by));
    }
    if let Some(au) = &s.audio {
        second.push_str(&format!(" · audio {}", opt(au.kbps, " kbps", 0)));
    }
    vec![
        format!(
            "{} · {size} · {codec} {}",
            s.label,
            opt(s.bitrate_kbps, " kbps", 0)
        ),
        second,
    ]
}

/// The overlay text of a tile, at most `max_lines` lines: the full block
/// for one connection, two lines per connection for several, and a last
/// line saying how many were left out when even that does not fit.
pub fn overlay_lines(list: &[VideoStats], max_lines: usize) -> Vec<String> {
    let mut lines: Vec<String> = match list {
        [one] => format_lines(one),
        many => many.iter().flat_map(format_compact).collect(),
    };
    let max_lines = max_lines.max(1);
    if lines.len() > max_lines {
        let hidden = lines.len() - (max_lines - 1);
        lines.truncate(max_lines - 1);
        lines.push(format!("… {hidden} more lines (enlarge the video)"));
    }
    lines
}

#[cfg(test)]
mod ping_tests {
    use super::*;

    #[test]
    fn ping_label_and_target() {
        assert_eq!(ping(None), "–");
        assert_eq!(ping(Some(0.0)), "<1 ms");
        assert_eq!(ping(Some(0.4)), "<1 ms");
        assert_eq!(ping(Some(41.6)), "42 ms");
        assert_eq!(ping_target("SFU"), "to server");
        assert_eq!(ping_target("P2P → alice"), "to alice");
        assert_eq!(ping_target("P2P"), "to peer");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use livekit::webrtc::stats::{
        CodecStats, LocalCandidateStats, MediaSourceStats, RemoteInboundRtpStats, TransportStats,
    };
    use std::time::Duration;

    fn path_stats() -> Vec<RtcStats> {
        let mut t = TransportStats::default();
        t.rtc.id = "T1".into();
        t.transport.selected_candidate_pair_id = "CP1".into();
        let mut p = CandidatePairStats::default();
        p.rtc.id = "CP1".into();
        p.candidate_pair.local_candidate_id = "L1".into();
        p.candidate_pair.current_round_trip_time = 0.042;
        p.candidate_pair.responses_received = 5;
        let mut l = LocalCandidateStats::default();
        l.rtc.id = "L1".into();
        l.local_candidate.candidate_type = Some(IceCandidateType::Relay);
        l.local_candidate.protocol = "udp".into();
        l.local_candidate.relay_protocol = Some(IceServerTransportProtocol::Tls);
        let mut c = CodecStats::default();
        c.rtc.id = "C1".into();
        c.codec.mime_type = "video/VP9".into();
        vec![
            RtcStats::Transport(t),
            RtcStats::CandidatePair(p),
            RtcStats::LocalCandidate(l),
            RtcStats::Codec(c),
        ]
    }

    fn inbound(bytes: u64, recv: u64, lost: i64) -> RtcStats {
        let mut i = InboundRtpStats::default();
        i.stream.kind = "video".into();
        i.stream.codec_id = "C1".into();
        i.stream.transport_id = "T1".into();
        i.inbound.frame_width = 1280;
        i.inbound.frame_height = 720;
        i.inbound.frames_per_second = 29.97;
        i.inbound.frames_dropped = 3;
        i.inbound.bytes_received = bytes;
        i.inbound.decoder_implementation = "libvpx".into();
        i.received.packets_received = recv;
        i.received.packets_lost = lost;
        i.received.jitter = 0.004;
        RtcStats::InboundRtp(i)
    }

    #[test]
    fn inbound_summary_rates_and_path() {
        let t0 = Instant::now();
        let mut st = path_stats();
        st.push(inbound(100_000, 1000, 0));
        let (first, c) = summarize(&st, None, t0);
        assert!(!first.outbound);
        assert_eq!((first.width, first.height), (1280, 720));
        assert_eq!(first.bitrate_kbps, None, "no rate before the second poll");
        assert_eq!(first.codec, "VP9");
        assert_eq!(first.path, "relay udp (via tls)");
        assert_eq!(first.rtt_ms.map(|r| r.round() as i64), Some(42));
        assert_eq!(first.loss_pct, Some(0.0));

        let mut st = path_stats();
        // +250 kB in 2 s = 1000 kbps; 90 received, 10 lost = 10 %.
        st.push(inbound(350_000, 1090, 10));
        let (s, _) = summarize(&st, Some(&c), t0 + Duration::from_secs(2));
        assert_eq!(s.bitrate_kbps.map(|b| b.round() as i64), Some(1000));
        assert_eq!(s.loss_pct.map(|l| l.round() as i64), Some(10));
        assert_eq!(s.jitter_ms.map(|j| j.round() as i64), Some(4));

        let lines = format_lines(&VideoStats {
            label: "SFU".into(),
            ..s
        });
        assert_eq!(lines[0], "SFU · receiving");
        assert_eq!(lines[1], "1280x720 @ 30.0 fps · dropped 3");
        assert_eq!(lines[2], "VP9 · 1000 kbps");
        assert_eq!(lines[3], "ping 42 ms (to server)");
        assert_eq!(lines[4], "loss 10.0% · jitter 4 ms");
        assert_eq!(lines[5], "path relay udp (via tls)");
        assert_eq!(lines[6], "decoder libvpx");

        // A new connection to the same peer: its counters start over, so
        // the old ones are not used (no 0 kbps, loss of this connection).
        let mut st = path_stats();
        st.push(inbound(20_000, 100, 5));
        let (r, c2) = summarize(&st, Some(&c), t0 + Duration::from_secs(3));
        assert_eq!(r.bitrate_kbps, None);
        assert_eq!(r.loss_pct.map(|l| (l * 10.0).round() as i64), Some(48));
        let mut st = path_stats();
        st.push(inbound(270_000, 200, 5));
        let (r, _) = summarize(&st, Some(&c2), t0 + Duration::from_secs(5));
        assert_eq!(r.bitrate_kbps.map(|b| b.round() as i64), Some(1000));
        assert_eq!(r.loss_pct, Some(0.0));
    }

    #[test]
    fn outbound_summary_uses_top_layer_and_receiver_reports() {
        let mut st = path_stats();
        for (w, bytes) in [(320u32, 1000u64), (1280, 9000)] {
            let mut o = OutboundRtpStats::default();
            o.stream.kind = "video".into();
            o.stream.codec_id = "C1".into();
            o.stream.transport_id = "T1".into();
            o.outbound.active = true;
            o.outbound.frame_width = w;
            o.outbound.frame_height = w * 9 / 16;
            o.outbound.frames_per_second = 15.0;
            o.outbound.target_bitrate = 500_000.0;
            o.outbound.encoder_implementation = format!("enc{w}");
            o.outbound.quality_limitation_reason = QualityLimitationReason::Bandwidth;
            o.sent.bytes_sent = bytes;
            st.push(RtcStats::OutboundRtp(o));
        }
        let mut ri = RemoteInboundRtpStats::default();
        ri.stream.kind = "video".into();
        ri.remote_inbound.fraction_lost = 0.02;
        ri.remote_inbound.round_trip_time = 0.5;
        st.push(RtcStats::RemoteInboundRtp(ri));
        let mut m = MediaSourceStats::default();
        m.source.kind = "video".into();
        m.video.width = 2880;
        m.video.height = 1800;
        m.video.frames_per_second = 15.0;
        st.push(RtcStats::MediaSource(m));

        let (s, _) = summarize(&st, None, Instant::now());
        assert!(s.outbound);
        assert_eq!((s.width, s.layers), (1280, 2));
        assert_eq!(s.implementation, "enc1280");
        assert_eq!(s.limited_by, "bandwidth");
        assert_eq!(s.target_kbps, Some(1000.0));
        assert_eq!(s.loss_pct.map(|l| l.round() as i64), Some(2));
        // The selected pair's current RTT wins over the RTCP estimate.
        assert_eq!(s.rtt_ms.map(|r| r.round() as i64), Some(42));
        assert_eq!(s.source, Some((2880, 1800, 15.0)));
        let lines = format_lines(&s);
        assert!(
            lines.iter().any(|l| l == "limited by bandwidth"),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l == "capture 2880x1800 @ 15 fps"));
        assert!(lines.iter().any(|l| l.contains("2 layers")));
        assert!(lines.iter().any(|l| l == "encoder enc1280"));
    }

    #[test]
    fn audio_line_from_rtp_and_codec() {
        let t0 = Instant::now();
        let audio = |bytes: u64| {
            let mut c = CodecStats::default();
            c.rtc.id = "CA".into();
            c.codec.mime_type = "audio/opus".into();
            c.codec.channels = 2;
            let mut i = InboundRtpStats::default();
            i.stream.kind = "audio".into();
            i.stream.codec_id = "CA".into();
            i.inbound.bytes_received = bytes;
            i.inbound.total_samples_received = 48_000;
            i.inbound.audio_level = 0.125;
            vec![RtcStats::Codec(c), RtcStats::InboundRtp(i)]
        };
        let mut st = path_stats();
        st.push(inbound(100_000, 1000, 0));
        st.extend(audio(10_000));
        let (s, c) = summarize(&st, None, t0);
        let a = s.audio.clone().expect("audio");
        assert_eq!((a.codec.as_str(), a.channels, a.kbps), ("opus", 2, None));
        assert_eq!(a.level_dbfs.map(|d| d.round() as i64), Some(-18));
        // Video numbers are not mixed with audio.
        assert_eq!(s.codec, "VP9");
        let mut st = path_stats();
        st.push(inbound(350_000, 1090, 0));
        // +32 kB in 2 s = 128 kbps.
        st.extend(audio(42_000));
        let (s, _) = summarize(&st, Some(&c), t0 + Duration::from_secs(2));
        let a = s.audio.clone().unwrap();
        assert_eq!(a.kbps.map(|k| k.round() as i64), Some(128));
        assert_eq!(a.line(), "audio opus 2ch · 128 kbps · -18 dB");
        assert!(format_lines(&s).contains(&a.line()));
        // No audio in the report: no line.
        let mut st = path_stats();
        st.push(inbound(1, 1, 0));
        assert_eq!(summarize(&st, None, t0).0.audio, None);
    }

    #[test]
    fn localhost_ping_is_shown_not_dropped() {
        let mut st = path_stats();
        for r in st.iter_mut() {
            if let RtcStats::CandidatePair(p) = r {
                p.candidate_pair.current_round_trip_time = 0.0;
                p.candidate_pair.total_round_trip_time = 0.0;
            }
        }
        st.push(inbound(1000, 10, 0));
        let (s, _) = summarize(&st, None, Instant::now());
        assert_eq!(s.rtt_ms, Some(0.0));
        let lines = format_lines(&VideoStats {
            label: "P2P → bot".into(),
            ..s
        });
        assert!(
            lines.contains(&"ping <1 ms (to bot)".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn empty_report_is_waiting() {
        let (s, _) = summarize(&[], None, Instant::now());
        assert_eq!(s, VideoStats::default());
        let lines = format_lines(&s);
        assert_eq!(lines[1], "waiting for video…");
        assert_eq!(lines[3], "ping – (to peer)");
        assert!(lines[4].contains("loss –"));
    }

    #[test]
    fn overlay_fits_the_tile() {
        let a = VideoStats {
            label: "P2P → alice".into(),
            outbound: true,
            width: 1920,
            height: 1080,
            fps: 15.0,
            bitrate_kbps: Some(1200.0),
            codec: "VP9".into(),
            loss_pct: Some(0.5),
            rtt_ms: Some(30.0),
            path: "host udp".into(),
            limited_by: "bandwidth".into(),
            implementation: "libvpx".into(),
            ..Default::default()
        };
        let one = overlay_lines(std::slice::from_ref(&a), 20);
        assert_eq!(one, format_lines(&a));
        let b = VideoStats {
            label: "P2P → bob".into(),
            ..a.clone()
        };
        let c = VideoStats {
            label: "SFU".into(),
            limited_by: "none".into(),
            ..a.clone()
        };
        let three = overlay_lines(&[a.clone(), b, c], 20);
        assert_eq!(three.len(), 6);
        assert_eq!(three[0], "P2P → alice · 1920x1080@15 · VP9 1200 kbps");
        assert_eq!(
            three[1],
            "  ping 30 ms · loss 0.5% · host udp · limited by bandwidth"
        );
        assert_eq!(three[5], "  ping 30 ms · loss 0.5% · host udp");
        let cut = overlay_lines(&[a.clone(), a.clone(), a], 4);
        assert_eq!(cut.len(), 4);
        assert_eq!(cut[3], "… 3 more lines (enlarge the video)");
        assert_eq!(overlay_lines(&[], 4), Vec::<String>::new());
    }
}
