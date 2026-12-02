//! Text read straight from the program under a capture through UI
//! Automation's TextPattern (browsers, Notepad, Word and most native edit
//! controls), so 提取文本 and 翻译 need no recognition where it is there.
//! Every line comes with its place on screen, turned into the same `Line`s
//! recognition gives; text that only exists as pixels (images, canvases) is
//! not there, and the pin's menu can recognize again.

use std::time::{Duration, Instant};

use windows::{
    core::Interface,
    Win32::{
        Foundation::{HWND as AutomationHwnd, POINT as AutomationPoint},
        System::{
            Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED},
            Ole::{SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetUBound, SafeArrayUnaccessData},
        },
        UI::Accessibility::{
            CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest, IUIAutomationCondition,
            IUIAutomationElement, IUIAutomationTextPattern, IUIAutomationTextRange, TextPatternRangeEndpoint_End,
            TextPatternRangeEndpoint_Start, TextUnit_Line, TextUnit_Word, TreeScope_Children,
            UIA_BoundingRectanglePropertyId, UIA_IsOffscreenPropertyId, UIA_IsTextPatternAvailablePropertyId,
            UIA_TextPatternId,
        },
    },
};
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::ScreenToClient,
    UI::WindowsAndMessaging::{ChildWindowFromPointEx, GetWindowRect, CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT},
};

use crate::ocr::{Line, Word};

/// Where a capture came from: the top-level window under its middle and the
/// captured area, both on screen.
#[derive(Clone, Copy)]
pub struct Source {
    pub window: usize,
    pub screen: RECT,
}

/// Past this the read gives up and recognition takes over.
const BUDGET: Duration = Duration::from_millis(1500);
const MAX_LINES: usize = 400;
const MAX_WORDS: usize = 4000;
/// A line this far over the capture's sides is read word by word instead.
const SLACK: f64 = 3.0;

/// The text inside `source.screen`, in image pixels, or `None` when the
/// program does not offer it (then recognition reads the picture). Blocks;
/// call it off the UI thread.
pub fn read(source: Source) -> Option<Vec<Line>> {
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return None;
        }
        let lines = Reader::new(source).and_then(|reader| reader.read());
        CoUninitialize();
        lines.filter(|lines| !lines.is_empty())
    }
}

struct Reader {
    automation: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    children: IUIAutomationCondition,
    source: Source,
    deadline: Instant,
    words: usize,
}

impl Reader {
    unsafe fn new(source: Source) -> Option<Self> {
        let automation: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
        if let Ok(timeouts) = automation.cast::<IUIAutomation2>() {
            let _ = timeouts.SetConnectionTimeout(400);
            let _ = timeouts.SetTransactionTimeout(400);
        }
        let cache = automation.CreateCacheRequest().ok()?;
        cache.AddProperty(UIA_BoundingRectanglePropertyId).ok()?;
        cache.AddProperty(UIA_IsOffscreenPropertyId).ok()?;
        cache.AddProperty(UIA_IsTextPatternAvailablePropertyId).ok()?;
        let children = automation.CreateTrueCondition().ok()?;
        Some(Self { automation, cache, children, source, deadline: Instant::now() + BUDGET, words: 0 })
    }

    fn center(&self) -> POINT {
        let screen = self.source.screen;
        POINT { x: (screen.left + screen.right) / 2, y: (screen.top + screen.bottom) / 2 }
    }

    fn late(&self) -> bool {
        Instant::now() >= self.deadline
    }

    unsafe fn read(mut self) -> Option<Vec<Line>> {
        let top = self.source.window as HWND;
        let child = deepest_child(top, self.center());
        for window in [child, top] {
            let Ok(root) = self.automation.ElementFromHandle(AutomationHwnd(window as _)) else {
                continue;
            };
            if let Some(pattern) = self.pattern_on_path(root) {
                return self.lines(&pattern);
            }
            if window == top || self.late() {
                break;
            }
        }
        None
    }

    /// The outermost element offering text on the way down to the capture's
    /// middle: a web page's document rather than one paragraph of it.
    unsafe fn pattern_on_path(&self, root: IUIAutomationElement) -> Option<IUIAutomationTextPattern> {
        let center = self.center();
        let mut element = root.BuildUpdatedCache(&self.cache).ok()?;
        for _ in 0..40 {
            if self.late() {
                return None;
            }
            let offers_text = element
                .GetCachedPropertyValue(UIA_IsTextPatternAvailablePropertyId)
                .ok()
                .and_then(|value| bool::try_from(&value).ok())
                .unwrap_or(false);
            if offers_text {
                if let Ok(pattern) = element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
                    return Some(pattern);
                }
            }
            let children = element.FindAllBuildCache(TreeScope_Children, &self.children, &self.cache).ok()?;
            let count = children.Length().ok()?.min(512);
            let mut next = None;
            for index in 0..count {
                let Ok(child) = children.GetElement(index) else { continue };
                if child.CachedIsOffscreen().is_ok_and(|offscreen| offscreen.as_bool()) {
                    continue;
                }
                let Ok(bounds) = child.CachedBoundingRectangle() else { continue };
                let inside = bounds.left <= center.x
                    && center.x < bounds.right
                    && bounds.top <= center.y
                    && center.y < bounds.bottom;
                if inside {
                    next = Some(child);
                    break;
                }
            }
            element = next?;
        }
        None
    }

    /// The lines from the capture's top left to its bottom right, kept where
    /// they lie inside it.
    unsafe fn lines(&mut self, pattern: &IUIAutomationTextPattern) -> Option<Vec<Line>> {
        let screen = self.source.screen;
        let at = |x, y| pattern.RangeFromPoint(AutomationPoint { x, y });
        let range = match (at(screen.left + 1, screen.top + 1), at(screen.right - 2, screen.bottom - 2)) {
            (Ok(start), Ok(end)) => {
                let (start, end) = if start.CompareEndpoints(TextPatternRangeEndpoint_Start, &end, TextPatternRangeEndpoint_Start).ok()? > 0 {
                    (end, start)
                } else {
                    (start, end)
                };
                start.MoveEndpointByRange(TextPatternRangeEndpoint_End, &end, TextPatternRangeEndpoint_End).ok()?;
                start
            }
            // Some programs place no points: what is on screen of the whole text.
            _ => pattern.DocumentRange().ok()?,
        };
        let mut lines = Vec::new();
        let cursor = range.Clone().ok()?;
        cursor.MoveEndpointByRange(TextPatternRangeEndpoint_End, &cursor, TextPatternRangeEndpoint_Start).ok()?;
        cursor.ExpandToEnclosingUnit(TextUnit_Line).ok()?;
        for _ in 0..MAX_LINES {
            if self.late() {
                return None;
            }
            self.line(&cursor, &mut lines)?;
            if cursor.Move(TextUnit_Line, 1).ok()? == 0 {
                break;
            }
            let past = cursor.CompareEndpoints(TextPatternRangeEndpoint_Start, &range, TextPatternRangeEndpoint_End).ok()?;
            if past >= 0 {
                break;
            }
        }
        lines.sort_by(|a: &Line, b: &Line| {
            let (a, b) = (a.bounds(), b.bounds());
            (a[1], a[0]).partial_cmp(&(b[1], b[0])).unwrap_or(std::cmp::Ordering::Equal)
        });
        Some(lines)
    }

    /// One line of the program's text: whole when it sits on one row inside
    /// the capture, else word by word, keeping the words inside.
    unsafe fn line(&mut self, range: &IUIAutomationTextRange, lines: &mut Vec<Line>) -> Option<()> {
        let rects = bounding_rects(range);
        if rects.is_empty() {
            return Some(());
        }
        let screen = self.source.screen;
        let union = union(&rects);
        let one_row = rects.iter().all(|rect| rect[1] < union[3] && rect[3] > union[1] && rect[3] - rect[1] > (union[3] - union[1]) * 0.6);
        let inside = union[0] >= f64::from(screen.left) - SLACK
            && union[2] <= f64::from(screen.right) + SLACK
            && union[1] >= f64::from(screen.top) - SLACK
            && union[3] <= f64::from(screen.bottom) + SLACK;
        if one_row && rects.len() == 1 && inside {
            let text = range_text(range);
            if let Some(word) = self.word(text.trim_end(), union, false) {
                lines.push(Line { words: vec![word] });
            }
            return Some(());
        }
        // Several pieces (wrapped, cells side by side) or cut by the capture's sides.
        let words = range.Clone().ok()?;
        words.MoveEndpointByRange(TextPatternRangeEndpoint_End, &words, TextPatternRangeEndpoint_Start).ok()?;
        words.ExpandToEnclosingUnit(TextUnit_Word).ok()?;
        let mut row: Vec<Word> = Vec::new();
        let mut spaced = false;
        loop {
            if self.late() || self.words >= MAX_WORDS {
                return None;
            }
            let raw = range_text(&words);
            let text = raw.trim();
            let pieces = bounding_rects(&words);
            if !text.is_empty() && !pieces.is_empty() {
                if let Some(word) = self.word(text, union_of_first_row(&pieces), spaced || raw.starts_with(char::is_whitespace)) {
                    let breaks = row.last().is_some_and(|last| word.rect[1] >= last.rect[3] - 1.0);
                    if breaks {
                        lines.push(Line { words: std::mem::take(&mut row) });
                    }
                    match row.last_mut() {
                        // No space in the source: one word, so nothing is
                        // spaced apart that was written together (`user_name`).
                        Some(last) if !word.spaced => {
                            last.text.push_str(&word.text);
                            last.rect = [
                                last.rect[0].min(word.rect[0]),
                                last.rect[1].min(word.rect[1]),
                                last.rect[2].max(word.rect[2]),
                                last.rect[3].max(word.rect[3]),
                            ];
                        }
                        _ => row.push(word),
                    }
                }
            }
            spaced = raw.ends_with(char::is_whitespace);
            if words.Move(TextUnit_Word, 1).ok()? == 0 {
                break;
            }
            let past = words.CompareEndpoints(TextPatternRangeEndpoint_Start, range, TextPatternRangeEndpoint_End).ok()?;
            if past >= 0 {
                break;
            }
        }
        if !row.is_empty() {
            lines.push(Line { words: row });
        }
        Some(())
    }

    /// A word in image pixels, if its middle is inside the capture.
    fn word(&mut self, text: &str, rect: [f64; 4], spaced: bool) -> Option<Word> {
        let screen = self.source.screen;
        let middle = ((rect[0] + rect[2]) / 2.0, (rect[1] + rect[3]) / 2.0);
        let inside = middle.0 >= f64::from(screen.left)
            && middle.0 < f64::from(screen.right)
            && middle.1 >= f64::from(screen.top)
            && middle.1 < f64::from(screen.bottom);
        if text.is_empty() || !inside {
            return None;
        }
        self.words += 1;
        let (width, height) = (f64::from(screen.right - screen.left), f64::from(screen.bottom - screen.top));
        let x = |value: f64| (value - f64::from(screen.left)).clamp(0.0, width) as f32;
        let y = |value: f64| (value - f64::from(screen.top)).clamp(0.0, height) as f32;
        Some(Word {
            text: text.replace(['\r', '\n'], " "),
            rect: [x(rect[0]), y(rect[1]), x(rect[2]), y(rect[3])],
            spaced,
            carets: Vec::new(),
        })
    }
}

unsafe fn range_text(range: &IUIAutomationTextRange) -> String {
    range.GetText(8192).map(|text| text.to_string()).unwrap_or_default()
}

/// The range's rectangles on screen as left, top, right, bottom.
unsafe fn bounding_rects(range: &IUIAutomationTextRange) -> Vec<[f64; 4]> {
    let Ok(array) = range.GetBoundingRectangles() else {
        return Vec::new();
    };
    if array.is_null() {
        return Vec::new();
    }
    let mut rects = Vec::new();
    if let Ok(upper) = SafeArrayGetUBound(array, 1) {
        let mut data = std::ptr::null_mut();
        if SafeArrayAccessData(array, &mut data).is_ok() && !data.is_null() {
            let values = std::slice::from_raw_parts(data as *const f64, (upper + 1).max(0) as usize);
            for value in values.chunks_exact(4) {
                if value[2] > 0.0 && value[3] > 0.0 {
                    rects.push([value[0], value[1], value[0] + value[2], value[1] + value[3]]);
                }
            }
            let _ = SafeArrayUnaccessData(array);
        }
    }
    let _ = SafeArrayDestroy(array);
    rects
}

fn union(rects: &[[f64; 4]]) -> [f64; 4] {
    rects.iter().fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |a, b| {
        [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
    })
}

/// A word that wraps keeps the part on its first row.
fn union_of_first_row(rects: &[[f64; 4]]) -> [f64; 4] {
    let first = rects[0];
    let row: Vec<_> = rects.iter().copied().filter(|rect| rect[1] < first[3] && rect[3] > first[1]).collect();
    union(&row)
}

/// The innermost child window at `point` (screen), or `window` itself.
unsafe fn deepest_child(window: HWND, point: POINT) -> HWND {
    let mut parent = window;
    for _ in 0..32 {
        let mut local = point;
        if ScreenToClient(parent, &mut local) == 0 {
            break;
        }
        let child = ChildWindowFromPointEx(parent, local, CWP_SKIPINVISIBLE | CWP_SKIPTRANSPARENT);
        let mut rect = RECT::default();
        if child.is_null() || child == parent || GetWindowRect(child, &mut rect) == 0 {
            break;
        }
        parent = child;
    }
    parent
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrapped_word_keeps_its_first_row() {
        let rects = [[100.0, 10.0, 180.0, 30.0], [0.0, 32.0, 40.0, 52.0]];
        assert_eq!(union_of_first_row(&rects), [100.0, 10.0, 180.0, 30.0]);
        assert_eq!(union(&rects), [0.0, 10.0, 180.0, 52.0]);
    }

    #[test]
    fn words_outside_the_capture_are_left_out() {
        let source = Source { window: 0, screen: RECT { left: 100, top: 100, right: 300, bottom: 200 } };
        let mut reader = Reader::for_tests(source);
        let word = reader.word("user_name", [120.0, 110.0, 200.0, 130.0], false).unwrap();
        assert_eq!(word.rect, [20.0, 10.0, 100.0, 30.0]);
        assert!(reader.word("MAX_RETRY_COUNT", [310.0, 110.0, 400.0, 130.0], false).is_none());
        assert!(reader.word("", [120.0, 110.0, 200.0, 130.0], false).is_none());
    }

    impl Reader {
        fn for_tests(source: Source) -> Self {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let automation: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).unwrap();
                let cache = automation.CreateCacheRequest().unwrap();
                let children = automation.CreateTrueCondition().unwrap();
                Self { automation, cache, children, source, deadline: Instant::now() + BUDGET, words: 0 }
            }
        }
    }

    /// Reads what is under the middle of the primary screen's top half (a
    /// browser or editor put there first): `<test binary> element_text_live --ignored --nocapture`.
    #[test]
    #[ignore]
    fn element_text_live() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetAncestor, GetSystemMetrics, WindowFromPoint, GA_ROOT, SM_CXSCREEN, SM_CYSCREEN};
        unsafe {
            let (width, height) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            let screen = RECT { left: width / 4, top: height / 6, right: width * 3 / 4, bottom: height / 2 };
            let point = POINT { x: width / 2, y: height / 3 };
            let window = GetAncestor(WindowFromPoint(point), GA_ROOT);
            let started = Instant::now();
            let lines = read(Source { window: window as usize, screen });
            println!("{:?}", started.elapsed());
            for line in lines.unwrap_or_default() {
                println!("{:?} {}", line.bounds(), crate::ocr::text(std::slice::from_ref(&line)));
            }
        }
    }
}
