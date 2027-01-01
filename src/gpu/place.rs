//! Where a device's window opens when other zeroemus have theirs on the screen: each
//! zeroemu runs one device, and a window in the middle would cover the last one's.

use std::io::{Read, Seek, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A window or a screen: its left and top (or bottom) edge, width and height, in
/// whichever units and direction the host has.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    fn meets(&self, o: &Rect) -> bool {
        self.x < o.x + o.w && o.x < self.x + self.w && self.y < o.y + o.h && o.y < self.y + self.h
    }
}

/// The left edge of a window that would open at `own`, in the middle of `room`, so that
/// it covers none of `others`: there if it can be, else beside one of them, as near the
/// middle as there is room. With no such place, over them, but a `step` to the right of
/// any that has the same left edge, whose own then still shows.
pub fn left_edge(room: Rect, own: Rect, others: &[Rect], gap: f64, step: f64) -> f64 {
    let others: Vec<Rect> = others.iter().copied().filter(|o| o.meets(&room)).collect();
    let fits = |x: f64| x >= room.x && x + own.w <= room.x + room.w;
    let free = |x: f64| others.iter().all(|o| !o.meets(&Rect { x, ..own }));
    let beside = others.iter().flat_map(|o| [o.x + o.w + gap, o.x - gap - own.w]).filter(|x| fits(*x));
    let far = |x: &f64| (x - own.x).abs();
    if let Some(x) = std::iter::once(own.x).chain(beside).filter(|x| free(*x)).min_by(|a, b| far(a).total_cmp(&far(b))) {
        return x;
    }
    let taken = |x: f64| others.iter().any(|o| (o.x - x).abs() < step / 2.0);
    (0..).map(|n| own.x + step * n as f64).take_while(|x| fits(*x)).find(|x| !taken(*x)).unwrap_or(own.x)
}

/// How long a place written down counts, by when its window shows or never will.
const COUNTS: Duration = Duration::from_secs(10);

/// The left edge that `pick` gives this zeroemu's (`pid`'s) window `own`, told of the other
/// zeroemus' windows: those `shown`, and the places taken in the last moments by others.
/// Two started together would each look before the other's window is on the screen, and
/// take the same place: so each writes its own in the file at `path`, which is locked from
/// the one's look to its writing. Should the file be of no use, or locked for three
/// seconds, `pick` does with the windows there are.
pub fn claim(path: Option<&Path>, pid: u32, own: Rect, shown: impl FnOnce() -> Vec<(u32, Rect)>, pick: impl FnOnce(&[Rect]) -> f64) -> f64 {
    let file = path.and_then(|p| crate::app::open_lock(p).ok()).and_then(|f| {
        for _ in 0..300 {
            match crate::hostfile::try_lock(&f) {
                Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
                got => return got.ok().map(|()| f),
            }
        }
        None
    });
    let shown = shown();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as f64;
    let mut text = String::new();
    if let Some(mut f) = file.as_ref() {
        let _ = f.read_to_string(&mut text);
    }
    // A line each: when, in milliseconds, whose, then the window. Of one whose window is
    // on the screen by now, that is where it is.
    let taken: Vec<(f64, u32, Rect)> = text
        .lines()
        .filter_map(|l| {
            let n: Vec<f64> = l.split(' ').map(|n| n.parse().ok()).collect::<Option<_>>()?;
            let [at, pid, x, y, w, h] = n[..] else { return None };
            let counts = (now - at).abs() < COUNTS.as_millis() as f64 && shown.iter().all(|s| s.0 != pid as u32);
            counts.then_some((at, pid as u32, Rect { x, y, w, h }))
        })
        .collect();
    let others: Vec<Rect> = shown.iter().map(|s| s.1).chain(taken.iter().map(|t| t.2)).collect();
    let x = pick(&others);
    if let Some(mut f) = file.as_ref() {
        let lines: String = taken.iter().chain([&(now, pid, Rect { x, ..own })]).map(|(at, p, r)| format!("{at} {p} {} {} {} {}\n", r.x, r.y, r.w, r.h)).collect();
        let _ = f.set_len(0).and_then(|()| f.rewind()).and_then(|()| f.write_all(lines.as_bytes()));
    }
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: Rect = Rect { x: 0.0, y: 0.0, w: 1500.0, h: 900.0 };

    /// Opens phones of this width one after another, and returns their left edges.
    fn open(w: f64, n: usize, mut there: Vec<Rect>) -> Vec<f64> {
        let own = Rect { x: (ROOM.w - w) / 2.0, y: 20.0, w, h: 860.0 };
        (0..n)
            .map(|_| {
                let x = left_edge(ROOM, own, &there, 10.0, 30.0);
                there.push(Rect { x, ..own });
                x
            })
            .collect()
    }

    #[test]
    fn devices_open_side_by_side_from_the_middle() {
        assert_eq!(open(400.0, 3, vec![]), [550.0, 960.0, 140.0]);
    }

    /// As when none of their windows is on the screen yet.
    #[test]
    fn devices_started_together_take_places_of_their_own() {
        let path = std::env::temp_dir().join(format!("zeroemu-places-{}", std::process::id()));
        let own = Rect { x: 550.0, y: 20.0, w: 400.0, h: 860.0 };
        let pick = |others: &[Rect]| left_edge(ROOM, own, others, 10.0, 30.0);
        let at_once = || {
            let open = |pid| claim(Some(&path), pid, own, Vec::new, pick);
            let mut got: Vec<f64> = std::thread::scope(|s| [1, 2, 3].map(|pid| s.spawn(move || open(pid))).map(|t| t.join().unwrap()).to_vec());
            got.sort_by(f64::total_cmp);
            got
        };
        assert_eq!(at_once(), [140.0, 550.0, 960.0]);
        // Long ago, or nothing that can be read: as if nobody had.
        std::fs::write(&path, "1000 1 550 20 400 860\nnot a place\n").unwrap();
        assert_eq!(at_once(), [140.0, 550.0, 960.0]);
        let _ = std::fs::remove_file(&path);
        // Moved as soon as it was on the screen: only where it is now is taken.
        assert_eq!(claim(Some(&path), 1, own, Vec::new, pick), 550.0);
        assert_eq!(claim(Some(&path), 2, own, || vec![(1, Rect { x: 0.0, ..own })], pick), 550.0);
        let _ = std::fs::remove_file(&path);
        assert_eq!(claim(None, 3, own, || vec![(1, own)], |others| others.len() as f64), 1.0);
    }

    #[test]
    fn with_no_room_left_each_still_shows_an_edge() {
        assert_eq!(open(400.0, 6, vec![]), [550.0, 960.0, 140.0, 580.0, 610.0, 640.0]);
        // Wider than the screen: where it would have been.
        assert_eq!(open(1600.0, 2, vec![]), [-50.0, -50.0]);
    }

    #[test]
    fn a_device_opens_beside_the_list_and_ignores_another_screen() {
        let list = Rect { x: 470.0, y: 240.0, w: 560.0, h: 420.0 };
        assert_eq!(open(400.0, 2, vec![list]), [1040.0, 60.0]);
        let elsewhere = Rect { x: 1900.0, ..list };
        assert_eq!(open(400.0, 1, vec![elsewhere]), [550.0]);
    }
}
