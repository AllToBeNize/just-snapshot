//! Motion on the overlay: the selection gliding between snapped targets and
//! the bars fading out while the hide key is held. One timer drives both and
//! stops as soon as they settle.

use super::*;

pub(super) const MOTION_TIMER: usize = 4;
const FRAME_MS: u32 = 15;
/// How long the selection takes to move to the next snapped target.
const GLIDE: Duration = Duration::from_millis(130);
/// How long the bars take to fade out or back in.
const FADE: Duration = Duration::from_millis(100);
/// Held down, the toolbar, option bars, tooltip and size badge fade out.
pub(super) const HIDE_KEY: u32 = VK_SPACE as u32;

/// The selection on its way from one snapped target to the next.
#[derive(Clone, Copy)]
pub(super) struct Glide {
    from: RECT,
    start: Instant,
}

/// The toolbar and everything stacked against it: shown, hidden, or fading between.
#[derive(Clone, Copy)]
pub(super) struct Chrome {
    pub hidden: bool,
    /// Opacity when the fade started (0 hidden, 1 shown).
    from: f32,
    start: Option<Instant>,
}

impl Default for Chrome {
    fn default() -> Self {
        Self { hidden: false, from: 1.0, start: None }
    }
}

impl Chrome {
    /// 0 hidden, 1 shown.
    pub fn opacity(&self) -> f32 {
        let target = if self.hidden { 0.0 } else { 1.0 };
        let Some(start) = self.start else {
            return target;
        };
        let t = (start.elapsed().as_secs_f32() / FADE.as_secs_f32()).min(1.0);
        self.from + (target - self.from) * ease_out(t)
    }

    fn settled(&self) -> bool {
        self.start.is_none_or(|start| start.elapsed() >= FADE)
    }
}

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(3)
}

fn lerp(from: RECT, to: RECT, t: f32) -> RECT {
    let at = |a: i32, b: i32| a + ((b - a) as f32 * t).round() as i32;
    RECT {
        left: at(from.left, to.left),
        top: at(from.top, to.top),
        right: at(from.right, to.right),
        bottom: at(from.bottom, to.bottom),
    }
}

impl Selection {
    /// Where the selection is drawn: the last frame of a glide toward `rect`.
    pub(super) fn shown_rect(&self) -> RECT {
        match (self.glide, self.last_shown) {
            (Some(_), Some(drawn)) if self.automatic && self.drag.is_none() => drawn,
            _ => self.rect,
        }
    }

    /// Where a glide has got to by now.
    fn glide_position(&self) -> RECT {
        match self.glide {
            Some(glide) => {
                let t = (glide.start.elapsed().as_secs_f32() / GLIDE.as_secs_f32()).min(1.0);
                lerp(glide.from, self.rect, ease_out(t))
            }
            None => self.rect,
        }
    }
}

/// Automatic snapping moved the selection from `previous` (drawn at `old`)
/// to its new `rect`: it glides there instead of jumping. From nothing, it
/// just appears.
pub(super) unsafe fn glide_from(window: HWND, old: RECT, previous: RECT) {
    let change = SESSION.with_borrow_mut(|session| {
        let selection = session.as_mut()?;
        let new = selection.rect;
        if EqualRect(&previous, &new) != 0 {
            return None;
        }
        let instant = outline_empty(old) || outline_empty(new) || !selection.automatic;
        selection.glide = (!instant).then(|| Glide { from: old, start: Instant::now() });
        selection.last_shown = (!instant).then_some(old);
        Some((instant, new, selection.canvas))
    });
    match change {
        Some((true, new, canvas)) => invalidate_change(window, old, new, canvas),
        Some((false, ..)) => {
            SetTimer(window, MOTION_TIMER, FRAME_MS, None);
            step(window, old);
        }
        None => {}
    }
}

/// Ends a glide on the spot, for anything that works on the real `rect`.
pub(super) unsafe fn settle_glide(window: HWND) {
    let change = SESSION.with_borrow_mut(|session| {
        let selection = session.as_mut()?;
        selection.glide.take()?;
        let drawn = selection.last_shown.take().unwrap_or(selection.rect);
        Some((drawn, selection.rect, selection.canvas))
    });
    if let Some((old, new, canvas)) = change {
        invalidate_change(window, old, new, canvas);
    }
}

/// Holding the hide key (or letting it go) fades the bars out (or back in).
pub(super) unsafe fn hide_chrome(window: HWND, hidden: bool) {
    let changed = SESSION.with_borrow_mut(|session| {
        let selection = session.as_mut()?;
        if selection.chrome.hidden == hidden {
            return None;
        }
        let from = selection.chrome.opacity();
        selection.chrome = Chrome { hidden, from, start: Some(Instant::now()) };
        Some(())
    });
    if changed.is_some() {
        invalidate_chrome(window);
        SetTimer(window, MOTION_TIMER, FRAME_MS, None);
    }
}

pub(super) unsafe fn tick(window: HWND) {
    let previous = SESSION.with_borrow(|session| {
        let selection = session.as_ref()?;
        selection.glide?;
        selection.last_shown
    });
    if let Some(previous) = previous {
        step(window, previous);
    }
    let fading = SESSION.with_borrow(|session| session.as_ref().is_some_and(|s| s.chrome.start.is_some()));
    if fading {
        invalidate_chrome(window);
    }
    let settled = SESSION.with_borrow_mut(|session| {
        let Some(selection) = session.as_mut() else {
            return true;
        };
        if selection.glide.is_some_and(|glide| glide.start.elapsed() >= GLIDE) {
            selection.glide = None;
            selection.last_shown = None;
        }
        if selection.chrome.settled() {
            selection.chrome.start = None;
        }
        selection.glide.is_none() && selection.chrome.start.is_none()
    });
    if settled {
        KillTimer(window, MOTION_TIMER);
    }
}

/// Repaints the selection from `previous` (the last drawn frame) to where it is now.
unsafe fn step(window: HWND, previous: RECT) {
    let change = SESSION.with_borrow_mut(|session| {
        let selection = session.as_mut()?;
        let now = selection.glide_position();
        selection.last_shown = Some(now);
        Some((now, selection.canvas))
    });
    if let Some((now, canvas)) = change {
        invalidate_change(window, previous, now, canvas);
    }
}

/// Every bar that fades with the hide key.
pub(super) unsafe fn chrome_bounds(selection: &Selection) -> Vec<RECT> {
    let shown = selection.shown_rect();
    selection
        .toolbar
        .map(|toolbar| toolbar.bounds)
        .into_iter()
        .chain(selection.options.map(|options| options.bounds))
        .chain(selection.panel_bar.map(|bar| bar.bounds))
        .chain(current_tip(selection).map(|(bounds, _)| bounds))
        .chain(badge_reach(shown, selection.desktop.bounds, selection.canvas))
        .collect()
}

unsafe fn invalidate_chrome(window: HWND) {
    let bounds = SESSION.with_borrow(|session| session.as_ref().map(|s| chrome_bounds(s)).unwrap_or_default());
    for rect in bounds {
        invalidate(window, &rect, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glide_eases_from_the_old_rect_to_the_new_one() {
        let from = RECT { left: 0, top: 0, right: 100, bottom: 100 };
        let to = RECT { left: 100, top: 50, right: 300, bottom: 250 };
        let start = lerp(from, to, ease_out(0.0));
        let end = lerp(from, to, ease_out(1.0));
        assert_eq!((start.left, start.top, start.right, start.bottom), (0, 0, 100, 100));
        assert_eq!((end.left, end.top, end.right, end.bottom), (100, 50, 300, 250));
        let half = lerp(from, to, ease_out(0.5));
        assert!(half.left > 50, "ease-out covers most of the way in the first half");
    }

    #[test]
    fn chrome_fades_toward_hidden_and_back() {
        let mut chrome = Chrome::default();
        assert_eq!(chrome.opacity(), 1.0);
        chrome = Chrome { hidden: true, from: 1.0, start: Some(Instant::now() - FADE) };
        assert_eq!(chrome.opacity(), 0.0);
        assert!(chrome.settled());
        chrome = Chrome { hidden: false, from: 0.0, start: Some(Instant::now()) };
        assert!(chrome.opacity() < 0.5, "a fade starts where it was");
    }
}
