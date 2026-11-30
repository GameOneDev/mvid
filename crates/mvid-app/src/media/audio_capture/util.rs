//! Pure helpers shared by the capture backends (no OS calls, unit-tested on
//! every platform): channel layout conversion to interleaved stereo, mixing,
//! process-tree walks and `/proc/<pid>/stat` parsing.

// Each backend uses a different subset (macOS: layout/zero checks/tree walk;
// Linux: mixing, /proc parsing and names; Windows: tree walk).
#![cfg_attr(not(test), allow(dead_code))]

/// Converts one block of captured audio to interleaved stereo and hands it to
/// `out` in pieces of at most `scratch.len() / 2` frames. Never allocates
/// (real-time safe when `out` is).
///
/// * `a` with `a_channels == 2` and no `b`: passed through as is.
/// * `a` interleaved with `a_channels > 2`: the first two channels.
/// * `a` mono and `b` mono (planar stereo, e.g. a non-interleaved Core Audio
///   buffer list): `a` left, `b` right.
/// * `a` mono alone: duplicated to both channels.
pub(crate) fn stereo_chunks(
    a: &[f32],
    a_channels: usize,
    b: Option<&[f32]>,
    scratch: &mut [f32],
    mut out: impl FnMut(&[f32]),
) {
    let a_channels = a_channels.max(1);
    let planar = a_channels == 1 && b.is_some();
    if a_channels == 2 {
        let n = a.len() / 2 * 2;
        if n > 0 {
            out(&a[..n]);
        }
        return;
    }
    let frames = match b {
        Some(b) if planar => a.len().min(b.len()),
        _ => a.len() / a_channels,
    };
    let per = scratch.len() / 2;
    if per == 0 {
        return;
    }
    let mut done = 0;
    while done < frames {
        let n = per.min(frames - done);
        let dst = &mut scratch[..n * 2];
        for (i, f) in dst.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let src = done + i;
            let (l, r) = if planar {
                // `b` is Some here (planar implies it).
                (a[src], b.map_or(a[src], |b| b[src]))
            } else if a_channels == 1 {
                (a[src], a[src])
            } else {
                (a[src * a_channels], a[src * a_channels + 1])
            };
            f[0] = l;
            f[1] = r;
        }
        out(dst);
        done += n;
    }
}

/// `acc[i] += src[i]` over the common length.
pub(crate) fn mix_add(acc: &mut [f32], src: &[f32]) {
    for (a, s) in acc.iter_mut().zip(src) {
        *a += *s;
    }
}

/// Clamps every sample to [-1, 1] (after summing several streams).
pub(crate) fn clamp_unit(buf: &mut [f32]) {
    for s in buf {
        *s = s.clamp(-1.0, 1.0);
    }
}

/// Whether any sample is not exactly zero (macOS permission heuristic: a
/// denied process tap delivers exact zeros).
#[inline]
pub(crate) fn any_nonzero(buf: &[f32]) -> bool {
    buf.iter().any(|s| *s != 0.0)
}

/// Longest parent chain walked before giving up (cycles, PID reuse).
const MAX_DEPTH: usize = 64;

/// Whether `pid` is one of `roots` or descends from one of them.
///
/// `parent_of(pid)` returns the parent PID (`None` if the process is gone).
/// `created(pid)` returns a monotonic creation stamp if known; a parent that
/// was created *after* its child is a reused PID, and the walk stops there
/// (the real parent is gone). PIDs 0 and 1 end the walk.
pub(crate) fn descends_from(
    pid: u32,
    roots: &[u32],
    parent_of: impl Fn(u32) -> Option<u32>,
    created: impl Fn(u32) -> Option<u64>,
) -> bool {
    if pid == 0 {
        return false;
    }
    if roots.contains(&pid) {
        return true;
    }
    let mut cur = pid;
    for _ in 0..MAX_DEPTH {
        let Some(parent) = parent_of(cur) else {
            return false;
        };
        if parent <= 1 || parent == cur {
            return false;
        }
        if let (Some(pc), Some(cc)) = (created(parent), created(cur))
            && pc > cc
        {
            return false;
        }
        if roots.contains(&parent) {
            return true;
        }
        cur = parent;
    }
    false
}

/// Parent PID from the contents of Linux `/proc/<pid>/stat`
/// (`pid (comm) state ppid ...`; `comm` may contain spaces and parentheses).
pub(crate) fn parse_proc_stat_ppid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut it = rest.split_ascii_whitespace();
    let _state = it.next()?;
    it.next()?.parse().ok()
}

/// Process start time (clock ticks since boot, field 22) from Linux
/// `/proc/<pid>/stat`.
pub(crate) fn parse_proc_stat_start(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    // Fields after comm start at field 3 (state); starttime is field 22.
    rest.split_ascii_whitespace().nth(22 - 3)?.parse().ok()
}

/// Whether an application name/id/binary reported by the sound server names
/// Mumble or mvid (Linux: Flatpak PIDs live in another namespace, so names
/// are matched too).
pub(crate) fn is_mumble_or_mvid_name(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    let base = n.rsplit('/').next().unwrap_or(&n);
    base == "mumble"
        || base.starts_with("mumble ")
        || base == "info.mumble.mumble"
        || base == "mumble-client"
        || base == "mvid"
        || base == "mvid-app"
        || base.starts_with("mvid ")
        || base == "io.github.gameonedev.mvid"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn collect(a: &[f32], ch: usize, b: Option<&[f32]>, scratch: usize) -> Vec<f32> {
        let mut s = vec![0.0; scratch];
        let mut out = Vec::new();
        stereo_chunks(a, ch, b, &mut s, |c| out.extend_from_slice(c));
        out
    }

    #[test]
    fn stereo_passthrough() {
        let a = [0.1, 0.2, 0.3, 0.4, 0.5];
        assert_eq!(collect(&a, 2, None, 4), vec![0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn mono_duplicates_in_chunks() {
        let a = [1.0, 2.0, 3.0];
        assert_eq!(collect(&a, 1, None, 4), vec![1.0, 1.0, 2.0, 2.0, 3.0, 3.0]);
    }

    #[test]
    fn planar_interleaves() {
        let l = [1.0, 2.0, 3.0];
        let r = [-1.0, -2.0];
        assert_eq!(collect(&l, 1, Some(&r), 2), vec![1.0, -1.0, 2.0, -2.0]);
    }

    #[test]
    fn multichannel_takes_first_two() {
        let a = [1.0, 2.0, 9.0, 3.0, 4.0, 9.0];
        assert_eq!(collect(&a, 3, None, 64), vec![1.0, 2.0, 3.0, 4.0]);
        // A stereo-or-more buffer ignores a second buffer.
        assert_eq!(collect(&a, 3, Some(&[7.0]), 64), vec![1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn mixing_and_clamp() {
        let mut acc = [0.5, -0.5, 0.9];
        mix_add(&mut acc, &[0.7, -0.7]);
        clamp_unit(&mut acc);
        assert_eq!(acc, [1.0, -1.0, 0.9]);
        assert!(!any_nonzero(&[0.0, -0.0]));
        assert!(any_nonzero(&[0.0, 1e-9]));
    }

    #[test]
    fn process_tree() {
        // 1 <- 100 (mumble) <- 200 (mvid) <- 300 ; 1 <- 400
        let parents: HashMap<u32, u32> = [(100, 1), (200, 100), (300, 200), (400, 1)].into();
        let created: HashMap<u32, u64> = [(100, 10), (200, 20), (300, 30), (400, 5)].into();
        let p = |pid| parents.get(&pid).copied();
        let c = |pid| created.get(&pid).copied();
        assert!(descends_from(300, &[100], p, c));
        assert!(descends_from(100, &[100], p, c));
        assert!(!descends_from(400, &[100], p, c));
        assert!(!descends_from(0, &[0], p, c));
        assert!(!descends_from(999, &[100], p, c));
        // PID reuse: 100's slot now holds a process created after 200.
        let late: HashMap<u32, u64> = [(100, 25), (200, 20), (300, 30)].into();
        assert!(!descends_from(300, &[100], p, |pid| late
            .get(&pid)
            .copied()));
        // Cycles terminate.
        let cyc: HashMap<u32, u32> = [(5, 6), (6, 5)].into();
        assert!(!descends_from(
            5,
            &[7],
            |pid| cyc.get(&pid).copied(),
            |_| None
        ));
    }

    #[test]
    fn proc_stat() {
        let s = "1234 (my (weird) app) S 777 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 3 0 98765 1000 10";
        assert_eq!(parse_proc_stat_ppid(s), Some(777));
        assert_eq!(parse_proc_stat_start(s), Some(98765));
        assert_eq!(parse_proc_stat_ppid("garbage"), None);
    }

    #[test]
    fn names() {
        for n in [
            "Mumble",
            "mumble",
            "/usr/bin/mumble",
            "info.mumble.Mumble",
            "mvid-app",
            "mvid",
        ] {
            assert!(is_mumble_or_mvid_name(n), "{n}");
        }
        for n in ["Firefox", "spotify", "mumbler-pro", "vlc", "mvideo-player"] {
            assert!(!is_mumble_or_mvid_name(n), "{n}");
        }
    }
}
