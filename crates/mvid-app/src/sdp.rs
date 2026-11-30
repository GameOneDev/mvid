//! SDP helpers for non-trickle ICE.
//!
//! Signalling over Mumble plugin data is slow and rate-limited, so we do not
//! trickle ICE candidates. Instead we gather (for at most ~1.5 s) and embed all
//! candidates into the SDP before sending it. The Rust libwebrtc bindings only
//! expose `current_local_description`, which is unset for a pending offer, so
//! we collect candidates via `on_ice_candidate` and insert them ourselves.

/// A gathered candidate: m-line index plus the `candidate:...` attribute value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub mline_index: usize,
    pub candidate: String,
}

/// Insert `a=candidate:` lines (and `a=end-of-candidates`) into each media
/// section of `sdp`. Candidates already present are not duplicated. Line
/// endings are normalized to CRLF as required by RFC 4566.
pub fn embed_candidates(sdp: &str, candidates: &[Candidate]) -> String {
    // Split into session part and media sections.
    let mut session: Vec<&str> = Vec::new();
    let mut sections: Vec<Vec<&str>> = Vec::new();
    for line in sdp.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if line.starts_with("m=") {
            sections.push(vec![line]);
        } else if let Some(cur) = sections.last_mut() {
            cur.push(line);
        } else {
            session.push(line);
        }
    }

    let mut out = String::with_capacity(sdp.len() + candidates.len() * 96);
    for l in &session {
        out.push_str(l);
        out.push_str("\r\n");
    }
    for (idx, sec) in sections.iter().enumerate() {
        for l in sec {
            if *l == "a=end-of-candidates" {
                continue; // re-added after our candidates
            }
            out.push_str(l);
            out.push_str("\r\n");
        }
        for c in candidates.iter().filter(|c| c.mline_index == idx) {
            let cand = c.candidate.trim();
            let cand = cand.strip_prefix("a=").unwrap_or(cand);
            let line = format!("a={cand}");
            if sec.iter().any(|l| *l == line) {
                continue;
            }
            out.push_str(&line);
            out.push_str("\r\n");
        }
        out.push_str("a=end-of-candidates\r\n");
    }
    out
}

/// Count `a=candidate:` lines (diagnostics).
pub fn candidate_count(sdp: &str) -> usize {
    sdp.lines()
        .filter(|l| l.trim_start().starts_with("a=candidate:"))
        .count()
}

/// Opus parameters for screen-share audio: stereo music mode at 128 kbps,
/// no DTX (docs/design/audio-streaming.md §6.1).
pub const OPUS_SCREEN_FMTP: &str = "stereo=1;sprop-stereo=1;maxaveragebitrate=128000;usedtx=0";

/// Adds or replaces the `key=value` pairs of `params` (`;`-separated) on
/// the `a=fmtp` line of every Opus payload type in `sdp` (inserting one
/// after its `a=rtpmap` when there is none). Other payload types and lines
/// are untouched; line endings become CRLF.
pub fn munge_opus_fmtp(sdp: &str, params: &str) -> String {
    let want: Vec<(&str, &str)> = params
        .split(';')
        .filter_map(|kv| {
            let kv = kv.trim();
            let (k, v) = kv.split_once('=')?;
            Some((k.trim(), v.trim()))
        })
        .collect();
    let lines: Vec<&str> = sdp
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
        .collect();
    let opus: Vec<&str> = lines
        .iter()
        .filter_map(|l| {
            let rest = l.strip_prefix("a=rtpmap:")?;
            let (pt, codec) = rest.split_once(' ')?;
            codec
                .to_ascii_lowercase()
                .starts_with("opus/")
                .then_some(pt.trim())
        })
        .collect();
    let merge = |existing: &str| -> String {
        let mut pairs: Vec<(String, String)> = existing
            .split(';')
            .filter(|kv| !kv.trim().is_empty())
            .map(|kv| match kv.split_once('=') {
                Some((k, v)) => (k.trim().to_string(), v.trim().to_string()),
                None => (kv.trim().to_string(), String::new()),
            })
            .collect();
        for (k, v) in &want {
            match pairs.iter_mut().find(|(pk, _)| pk.eq_ignore_ascii_case(k)) {
                Some(p) => p.1 = (*v).to_string(),
                None => pairs.push(((*k).to_string(), (*v).to_string())),
            }
        }
        pairs
            .iter()
            .map(|(k, v)| {
                if v.is_empty() {
                    k.clone()
                } else {
                    format!("{k}={v}")
                }
            })
            .collect::<Vec<_>>()
            .join(";")
    };
    let has_fmtp = |pt: &str| {
        let prefix = format!("a=fmtp:{pt} ");
        lines.iter().any(|l| l.starts_with(&prefix))
    };
    let mut out = String::with_capacity(sdp.len() + 128);
    for l in &lines {
        let mut line = (*l).to_string();
        if let Some(rest) = l.strip_prefix("a=fmtp:")
            && let Some((pt, existing)) = rest.split_once(' ')
            && opus.contains(&pt)
        {
            line = format!("a=fmtp:{pt} {}", merge(existing));
        }
        out.push_str(&line);
        out.push_str("\r\n");
        if let Some(rest) = l.strip_prefix("a=rtpmap:")
            && let Some((pt, _)) = rest.split_once(' ')
            && opus.contains(&pt)
            && !has_fmtp(pt)
        {
            out.push_str(&format!("a=fmtp:{pt} {}\r\n", merge("")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDP: &str = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0 1\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\n\
m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:1\r\na=candidate:9 1 udp 1 10.0.0.1 1 typ host\r\n";

    #[test]
    fn embeds_into_right_section_without_duplicates() {
        let c = vec![
            Candidate {
                mline_index: 0,
                candidate: "candidate:1 1 udp 2122260223 192.168.1.2 50000 typ host".into(),
            },
            Candidate {
                mline_index: 1,
                candidate: "candidate:9 1 udp 1 10.0.0.1 1 typ host".into(),
            },
            Candidate {
                mline_index: 5,
                candidate: "candidate:bogus".into(),
            },
        ];
        let out = embed_candidates(SDP, &c);
        assert_eq!(candidate_count(&out), 2);
        let video_end = out.find("m=application").unwrap();
        let video = &out[..video_end];
        assert!(video.contains("a=candidate:1 1 udp"));
        assert!(video.contains("a=end-of-candidates"));
        assert_eq!(out.matches("a=end-of-candidates").count(), 2);
        assert!(!out.contains("bogus"));
        assert!(out.lines().all(|l| !l.is_empty()));
        assert!(out.ends_with("\r\n"));
        // Idempotent.
        assert_eq!(embed_candidates(&out, &c), out);
    }

    #[test]
    fn opus_fmtp_is_merged_only_for_opus() {
        let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\na=rtpmap:111 opus/48000/2\r\n\
a=fmtp:111 minptime=10;useinbandfec=1;stereo=0\r\na=rtpmap:63 red/48000/2\r\na=fmtp:63 111/111\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 VP8/90000\r\n";
        let out = munge_opus_fmtp(sdp, OPUS_SCREEN_FMTP);
        assert!(out.contains(
            "a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1;\
             maxaveragebitrate=128000;usedtx=0\r\n"
        ));
        assert!(out.contains("a=fmtp:63 111/111\r\n"));
        assert!(out.contains("a=rtpmap:96 VP8/90000\r\n"));
        // Idempotent.
        assert_eq!(munge_opus_fmtp(&out, OPUS_SCREEN_FMTP), out);
        // No fmtp line: one is added after the rtpmap.
        let bare = "m=audio 9 RTP/AVP 109\na=rtpmap:109 OPUS/48000/2\na=mid:1\n";
        let out = munge_opus_fmtp(bare, "stereo=1");
        assert_eq!(
            out,
            "m=audio 9 RTP/AVP 109\r\na=rtpmap:109 OPUS/48000/2\r\na=fmtp:109 stereo=1\r\na=mid:1\r\n"
        );
        // No audio at all: unchanged apart from line endings.
        let v = "m=video 9 RTP/AVP 96\r\na=rtpmap:96 VP8/90000\r\n";
        assert_eq!(munge_opus_fmtp(v, OPUS_SCREEN_FMTP), v);
    }
}
