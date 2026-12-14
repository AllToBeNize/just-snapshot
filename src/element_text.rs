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
            AccessibleObjectFromWindow, CUIAutomation8, IAccessible, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest, IUIAutomationCondition,
            IUIAutomationElement, IUIAutomationTextPattern, IUIAutomationTextRange, TextPatternRangeEndpoint_End,
            TextPatternRangeEndpoint_Start, TextUnit, TextUnit_Character, TextUnit_Line, TextUnit_Word, TreeScope_Children,
            UIA_BoundingRectanglePropertyId, UIA_IsOffscreenPropertyId, UIA_IsTextPatternAvailablePropertyId,
            UIA_TextPatternId,
        },
    },
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, POINT, RECT},
    UI::WindowsAndMessaging::{EnumChildWindows, GetClassNameW, GetWindowRect, IsWindowVisible, OBJID_CLIENT},
};

use crate::{
    capture::Image,
    ocr::{Line, Word},
};

/// `SNAPSHOT_ELEMENT_TRACE=1`: each step of a read goes to stderr.
fn trace(step: impl FnOnce() -> String) {
    if std::env::var_os("SNAPSHOT_ELEMENT_TRACE").is_some() {
        eprintln!("element_text: {}", step());
    }
}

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
const MAX_WORDS: usize = 8000;
/// Characters are read one by one (exact carets) for this long; the rest
/// of the lines go word by word.
const EXACT: Duration = Duration::from_millis(900);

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

/// Some providers give a whole panel as one line. Don't let it cover the
/// real rows underneath. With no usable rows, recognize the image instead.
pub fn fit_to_image(mut lines: Vec<Line>, image: &Image) -> Option<Vec<Line>> {
    lines.retain_mut(|line| {
        let [left, top, right, bottom] = line.bounds();
        let height = bottom - top;
        if height >= 64.0 && height >= image.height as f32 * 0.75 && right - left >= image.width as f32 * 0.75 {
            return false;
        }
        if let Some(dx) = horizontal_shift(image, [left, top, right, bottom]) {
            for word in &mut line.words {
                word.rect[0] += dx;
                word.rect[2] += dx;
                for caret in &mut word.carets {
                    *caret += dx;
                }
            }
        }
        true
    });
    (!lines.is_empty()).then_some(lines)
}

/// An edit control can report every caret a few pixels to one side of
/// the glyphs. Look for vertical contrast near both ends of the line.
/// Move only when both edges agree, allowing for glyph side bearings.
fn horizontal_shift(image: &Image, [left, top, right, bottom]: [f32; 4]) -> Option<f32> {
    let height = bottom - top;
    if height < 6.0 || right - left < 2.0 * height {
        return None;
    }
    let radius = (height * 0.5).ceil().min(16.0) as i32;
    let ink = |&x: &i32| {
        let mut low = [255u8; 3];
        let mut high = [0u8; 3];
        for y in top.floor() as i32..bottom.ceil() as i32 {
            let start = (y as usize * image.width as usize + x as usize) * 4;
            for (i, &value) in image.pixels[start..start + 3].iter().enumerate() {
                low[i] = low[i].min(value);
                high[i] = high[i].max(value);
                if high[i] - low[i] >= 32 {
                    return true;
                }
            }
        }
        false
    };
    let near = |x: f32| (x as i32 - radius).max(0)..(x as i32 + radius).min(image.width);
    let from = near(left).find(ink)? as f32 - left;
    let to = (near(right).rfind(ink)? + 1) as f32 - right;
    let dx = ((from + to) * 0.5).round();
    (from * to > 0.0 && (from - to).abs() <= 3.0 && dx.abs() >= 2.0
        && dx.abs() < radius as f32 && left + dx >= 0.0 && right + dx <= image.width as f32).then_some(dx)
}

struct Reader {
    automation: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    children: IUIAutomationCondition,
    source: Source,
    deadline: Instant,
    exact_until: Instant,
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
        let now = Instant::now();
        Some(Self { automation, cache, children, source, deadline: now + BUDGET, exact_until: now + EXACT, words: 0 })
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
        let windows = windows_at(top, self.center());
        trace(|| {
            let names: Vec<String> = windows.iter().map(|&window| format!("{window:?} {}", class_name(window))).collect();
            format!("windows under the middle, smallest first: {}", names.join(", "))
        });
        // Chromium builds a page's accessibility tree once an MSAA client
        // asks the window about a point, as the hover probe does in `targets`.
        wake_page_tree(top, self.center());
        // A browser builds its page's tree once something asks for it; the
        // second look finds the page.
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(250));
            }
            if let Some(lines) = self.read_from(&windows).filter(|lines| !lines.is_empty()) {
                return Some(lines);
            }
            if self.late() {
                break;
            }
        }
        None
    }

    unsafe fn read_from(&mut self, windows: &[HWND]) -> Option<Vec<Line>> {
        for &window in windows {
            let root = match self.automation.ElementFromHandle(AutomationHwnd(window as _)) {
                Ok(root) => root,
                Err(error) => {
                    trace(|| format!("window {window:?}: no element ({error})"));
                    continue;
                }
            };
            if let Some(pattern) = self.pattern_on_path(root) {
                let lines = self.lines(&pattern);
                trace(|| format!("window {window:?}: {:?} lines", lines.as_ref().map(Vec::len)));
                return lines;
            }
            trace(|| format!("window {window:?}: no text pattern on the way to {},{}", self.center().x, self.center().y));
            if self.late() {
                break;
            }
        }
        None
    }

    /// The outermost element offering text on the way down to the capture's
    /// middle: a web page's document rather than one paragraph of it. Goes
    /// into groups with no rectangle of their own too (browsers have them),
    /// like the hover probe in `targets`.
    unsafe fn pattern_on_path(&self, root: IUIAutomationElement) -> Option<IUIAutomationTextPattern> {
        let center = self.center();
        let mut stack = vec![(root.BuildUpdatedCache(&self.cache).ok()?, 0)];
        for _ in 0..400 {
            if self.late() {
                return None;
            }
            let (element, depth) = stack.pop()?;
            let offers_text = element
                .GetCachedPropertyValue(UIA_IsTextPatternAvailablePropertyId)
                .ok()
                .and_then(|value| bool::try_from(&value).ok())
                .unwrap_or(false);
            trace(|| {
                let bounds = element.CachedBoundingRectangle().unwrap_or_default();
                let name = element.CurrentLocalizedControlType().map(|kind| kind.to_string()).unwrap_or_default();
                format!("depth {depth}: {name} [{},{} {},{}] text {offers_text}", bounds.left, bounds.top, bounds.right, bounds.bottom)
            });
            // Only what covers the middle: a browser keeps hidden edit boxes
            // with no rectangle that offer text too.
            let covers = element.CachedBoundingRectangle().is_ok_and(|bounds| {
                bounds.left <= center.x && center.x < bounds.right && bounds.top <= center.y && center.y < bounds.bottom
            });
            if offers_text && covers {
                if let Ok(pattern) = element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
                    return Some(pattern);
                }
            }
            let Ok(children) = element.FindAllBuildCache(TreeScope_Children, &self.children, &self.cache) else {
                continue;
            };
            let count = children.Length().unwrap_or(0).min(512);
            // Pushed last to first, so the first child is looked at first.
            for index in (0..count).rev() {
                let Ok(child) = children.GetElement(index) else { continue };
                if child.CachedIsOffscreen().is_ok_and(|offscreen| offscreen.as_bool()) {
                    continue;
                }
                let Ok(bounds) = child.CachedBoundingRectangle() else { continue };
                let empty = bounds.left >= bounds.right || bounds.top >= bounds.bottom;
                let inside = bounds.left <= center.x
                    && center.x < bounds.right
                    && bounds.top <= center.y
                    && center.y < bounds.bottom;
                if empty || inside {
                    stack.push((child, depth + 1));
                }
            }
        }
        None
    }

    /// The lines from the capture's top left to its bottom right, kept where
    /// they lie inside it.
    unsafe fn lines(&mut self, pattern: &IUIAutomationTextPattern) -> Option<Vec<Line>> {
        let screen = self.source.screen;
        let at = |x, y| pattern.RangeFromPoint(AutomationPoint { x, y });
        let corners = (at(screen.left + 1, screen.top + 1), at(screen.right - 2, screen.bottom - 2));
        trace(|| format!("range from points: {} / {}", corners.0.is_ok(), corners.1.is_ok()));
        let range = match corners {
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

    /// One line of the program's text, character by character so every
    /// caret sits where the program drew it; word by word (carets then
    /// estimated inside each word) once that has taken too long.
    unsafe fn line(&mut self, range: &IUIAutomationTextRange, lines: &mut Vec<Line>) -> Option<()> {
        if Instant::now() < self.exact_until {
            let mut exact = Vec::new();
            if self.walk(range, TextUnit_Character, &mut exact)? {
                lines.append(&mut exact);
                return Some(());
            }
        }
        self.walk(range, TextUnit_Word, lines).map(drop)
    }

    /// Steps through `range` by `unit`, joining pieces with no whitespace
    /// between them into one word (nothing written together is spaced
    /// apart, `user_name`) and starting a new line where a piece wraps.
    /// `Some(false)`: stepping by characters ran out of time.
    unsafe fn walk(&mut self, range: &IUIAutomationTextRange, unit: TextUnit, lines: &mut Vec<Line>) -> Option<bool> {
        let exact = unit == TextUnit_Character;
        let piece = range.Clone().ok()?;
        piece.MoveEndpointByRange(TextPatternRangeEndpoint_End, &piece, TextPatternRangeEndpoint_Start).ok()?;
        piece.ExpandToEnclosingUnit(unit).ok()?;
        let mut row: Vec<Word> = Vec::new();
        let mut spaced = false;
        loop {
            if exact && Instant::now() >= self.exact_until {
                return Some(false);
            }
            if self.late() || self.words >= MAX_WORDS {
                return None;
            }
            let raw = range_text(&piece);
            let text = raw.trim();
            let rects = bounding_rects(&piece);
            if !text.is_empty() && !rects.is_empty() {
                let leading = raw.starts_with(char::is_whitespace);
                if let Some(word) = self.word(text, union_of_first_row(&rects), spaced || leading, exact) {
                    let breaks = row.last().is_some_and(|last| starts_new_line(last, &word));
                    if breaks {
                        lines.push(Line { words: std::mem::take(&mut row) });
                    }
                    match row.last_mut() {
                        Some(last) if !word.spaced => join(last, word),
                        _ => row.push(word),
                    }
                }
            }
            spaced = raw.ends_with(char::is_whitespace) || (text.is_empty() && !raw.is_empty());
            if piece.Move(unit, 1).ok()? == 0 {
                break;
            }
            let past = piece.CompareEndpoints(TextPatternRangeEndpoint_Start, range, TextPatternRangeEndpoint_End).ok()?;
            if past >= 0 {
                break;
            }
        }
        if !row.is_empty() {
            lines.push(Line { words: row });
        }
        Some(true)
    }

    /// A word in image pixels, if its middle is inside the capture. With
    /// `exact`, `rect` is the program's own box for exactly these characters,
    /// so their carets are known.
    fn word(&mut self, text: &str, rect: [f64; 4], spaced: bool, exact: bool) -> Option<Word> {
        let screen = self.source.screen;
        let middle = ((rect[0] + rect[2]) / 2.0, (rect[1] + rect[3]) / 2.0);
        let inside = middle.0 >= f64::from(screen.left)
            && middle.0 < f64::from(screen.right)
            && middle.1 >= f64::from(screen.top)
            && middle.1 < f64::from(screen.bottom);
        if text.is_empty() || text == "\u{fffc}" || !inside {
            return None;
        }
        self.words += 1;
        let (width, height) = (f64::from(screen.right - screen.left), f64::from(screen.bottom - screen.top));
        let x = |value: f64| (value - f64::from(screen.left)).clamp(0.0, width) as f32;
        let y = |value: f64| (value - f64::from(screen.top)).clamp(0.0, height) as f32;
        let text = text.replace(['\r', '\n'], " ");
        let rect = [x(rect[0]), y(rect[1]), x(rect[2]), y(rect[3])];
        let carets = if exact {
            // One unit is usually one character; a cluster shares its box evenly.
            let count = text.chars().count().max(1);
            (0..=count).map(|index| rect[0] + (rect[2] - rect[0]) * index as f32 / count as f32).collect()
        } else {
            Vec::new()
        };
        Some(Word { text, rect, spaced, carets })
    }
}

/// `word` is on the next line: below `last`, or back left of where `last`
/// starts (a wrapped line). Narrow letters right after a short word are not.
fn starts_new_line(last: &Word, word: &Word) -> bool {
    let height = last.rect[3] - last.rect[1];
    word.rect[1] >= last.rect[3] - 1.0
        || word.rect[3] <= last.rect[1] + 1.0
        || word.rect[0] < last.rect[0] - height * 0.5
        || last.column_gap(word)
}

/// `word` written right after `last`: one word.
fn join(last: &mut Word, word: Word) {
    let exact = last.carets.len() == last.text.chars().count() + 1 && !word.carets.is_empty();
    last.text.push_str(&word.text);
    last.rect = [
        last.rect[0].min(word.rect[0]),
        last.rect[1].min(word.rect[1]),
        last.rect[2].max(word.rect[2]),
        last.rect[3].max(word.rect[3]),
    ];
    if exact {
        last.carets.pop();
        last.carets.extend(word.carets);
    } else {
        last.carets.clear();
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

/// `window` and every visible window inside it at `point` (screen),
/// smallest first, ending with `window`. Transparent ones count: a browser's
/// page window can be one.
unsafe fn windows_at(window: HWND, point: POINT) -> Vec<HWND> {
    unsafe extern "system" fn collect(child: HWND, context: LPARAM) -> i32 {
        let (point, found) = &mut *(context as *mut (POINT, Vec<(i64, HWND)>));
        let mut rect = RECT::default();
        if IsWindowVisible(child) != 0
            && GetWindowRect(child, &mut rect) != 0
            && rect.left <= point.x
            && point.x < rect.right
            && rect.top <= point.y
            && point.y < rect.bottom
        {
            found.push((i64::from(rect.right - rect.left) * i64::from(rect.bottom - rect.top), child));
        }
        i32::from(found.len() < 64)
    }
    let mut search: (POINT, Vec<(i64, HWND)>) = (point, Vec::new());
    EnumChildWindows(window, Some(collect), &mut search as *mut _ as LPARAM);
    let mut found = search.1;
    found.sort_by_key(|&(area, _)| area);
    found.into_iter().map(|(_, child)| child).chain(std::iter::once(window)).collect()
}

/// An MSAA hit test at `point`: what makes Chromium expose the page.
unsafe fn wake_page_tree(window: HWND, point: POINT) {
    let mut raw = std::ptr::null_mut();
    if AccessibleObjectFromWindow(AutomationHwnd(window as _), OBJID_CLIENT as u32, &IAccessible::IID, &mut raw).is_err() || raw.is_null() {
        return;
    }
    let object = IAccessible::from_raw(raw);
    let hit = object.accHitTest(point.x, point.y);
    trace(|| format!("woke the page tree: hit test {}", hit.is_ok()));
}

unsafe fn class_name(window: HWND) -> String {
    let mut class = [0u16; 64];
    let length = GetClassNameW(window, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
    String::from_utf16_lossy(&class[..length])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_line(left: f32, top: f32, width: f32, height: f32) -> Line {
        let word = Word {
            text: "Sample".into(),
            rect: [left, top, left + width, top + height],
            carets: (0..=6).map(|i| left + width * i as f32 / 6.0).collect(),
            spaced: false,
        };
        Line { words: vec![word] }
    }

    #[test]
    fn shifted_text_moves_its_box_and_every_caret_together() {
        let mut image = Image { width: 90, height: 26, pixels: vec![64; 90 * 26 * 4] };
        for y in 6..20 {
            for x in 13..73 {
                if (x - 13) % 10 < 8 {
                    image.pixels[(y * 90 + x) * 4] = 200;
                }
            }
        }
        let expected = sample_line(12.0, 3.0, 60.0, 20.0);
        for left in [17.0, 7.0, 12.0] {
            let lines = fit_to_image(vec![sample_line(left, 3.0, 60.0, 20.0)], &image).unwrap();
            assert_eq!(lines[0], expected);
        }
        // A nearby graphic on just one side is not evidence for moving the line.
        image.pixels[(10 * 90 + 7) * 4] = 240;
        let lines = fit_to_image(vec![expected.clone()], &image).unwrap();
        assert_eq!(lines[0], expected);
    }

    #[test]
    fn a_page_container_is_not_a_line_of_text() {
        let image = Image { width: 480, height: 160, pixels: vec![64; 480 * 160 * 4] };
        let block = sample_line(0.0, 0.0, 480.0, 160.0);
        let label = sample_line(12.0, 3.0, 60.0, 20.0);
        assert!(fit_to_image(vec![block.clone()], &image).is_none(), "fall back to OCR");
        assert_eq!(fit_to_image(vec![block, label.clone()], &image).unwrap(), vec![label]);
    }

    #[test]
    fn narrow_letters_stay_on_their_line() {
        let word = |text: &str, left: f32, right: f32, top: f32| Word { text: text.into(), rect: [left, top, right, top + 22.0], spaced: false, carets: Vec::new() };
        // "Will it": the 't' after the short word 'i' ends before 'i' starts + half a line.
        assert!(!starts_new_line(&word("i", 30.0, 34.0, 126.0), &word("t", 34.0, 39.0, 126.0)));
        assert!(starts_new_line(&word("Will", 0.0, 30.0, 126.0), &word("it", 0.0, 9.0, 148.0)), "the next row");
        assert!(starts_new_line(&word("window", 400.0, 460.0, 126.0), &word("here", 2.0, 30.0, 127.0)), "wrapped back to the left");
        assert!(starts_new_line(&word("left", 10.0, 40.0, 5.0), &word("right", 210.0, 250.0, 5.0)), "separate columns");
    }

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
        let word = reader.word("user_name", [120.0, 110.0, 200.0, 130.0], false, false).unwrap();
        assert_eq!(word.rect, [20.0, 10.0, 100.0, 30.0]);
        assert!(reader.word("MAX_RETRY_COUNT", [310.0, 110.0, 400.0, 130.0], false, false).is_none());
        assert!(reader.word("", [120.0, 110.0, 200.0, 130.0], false, false).is_none());
        assert!(reader.word("\u{fffc}", [120.0, 110.0, 200.0, 130.0], false, true).is_none());
    }

    impl Reader {
        fn for_tests(source: Source) -> Self {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let automation: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).unwrap();
                let cache = automation.CreateCacheRequest().unwrap();
                let children = automation.CreateTrueCondition().unwrap();
                Self { automation, cache, children, source, deadline: Instant::now() + BUDGET, exact_until: Instant::now() + EXACT, words: 0 }
            }
        }
    }

    /// Reads the middle of a window whose title contains
    /// `SNAPSHOT_ELEMENT_TITLE`, in the desktop session, and checks every
    /// word's carets: `<test binary> element_text_live --ignored --nocapture`.
    #[test]
    #[ignore]
    fn element_text_live() {
        use windows_sys::Win32::{Foundation::LPARAM, UI::WindowsAndMessaging::{EnumWindows, GetWindowTextW, IsWindowVisible}};
        let wanted = std::env::var("SNAPSHOT_ELEMENT_TITLE").expect("SNAPSHOT_ELEMENT_TITLE");
        unsafe extern "system" fn find(window: HWND, context: LPARAM) -> i32 {
            let (wanted, found) = &mut *(context as *mut (String, HWND));
            let mut text = [0u16; 256];
            let length = GetWindowTextW(window, text.as_mut_ptr(), 256).max(0) as usize;
            if IsWindowVisible(window) != 0 && String::from_utf16_lossy(&text[..length]).contains(wanted.as_str()) {
                *found = window;
                return 0;
            }
            1
        }
        unsafe {
            // As the app does at start, so window and element rectangles agree.
            windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
                windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
            let mut search: (String, HWND) = (wanted, std::ptr::null_mut());
            EnumWindows(Some(find), &mut search as *mut _ as LPARAM);
            assert!(!search.1.is_null(), "no window titled {:?}", search.0);
            let mut bounds = RECT::default();
            GetWindowRect(search.1, &mut bounds);
            let (width, height) = (bounds.right - bounds.left, bounds.bottom - bounds.top);
            // Most of the window below its title and tool bars; the test text sits at the top.
            let screen = RECT {
                left: bounds.left + width * 3 / 100,
                top: bounds.top + height * 12 / 100,
                right: bounds.right - width * 3 / 100,
                bottom: bounds.bottom - height * 3 / 100,
            };
            let started = Instant::now();
            let lines = read(Source { window: search.1 as usize, screen }).expect("the program offered no text");
            println!("{} lines in {:?}", lines.len(), started.elapsed());
            let mut exact = 0;
            for line in &lines {
                for word in &line.words {
                    if word.carets.is_empty() {
                        continue;
                    }
                    exact += 1;
                    assert_eq!(word.carets.len(), word.text.chars().count() + 1, "a caret around every character of {:?}", word.text);
                    assert!(word.carets.windows(2).all(|pair| pair[1] >= pair[0] - 0.5), "carets run left to right in {:?}: {:?}", word.text, word.carets);
                    assert!((word.carets[0] - word.rect[0]).abs() <= 1.0, "the first caret is the word's left edge");
                }
                let [left, top, right, bottom] = line.bounds();
                println!("[{left:.0},{top:.0} {right:.0},{bottom:.0}] {}", line.text());
            }
            // One row cut into pieces end to end would select and copy as separate lines.
            for pair in lines.windows(2) {
                let ([_, top, right, _], [left, next_top, _, _]) = (pair[0].bounds(), pair[1].bounds());
                assert!(
                    (top - next_top).abs() > 2.0 || (left - right).abs() > 2.0,
                    "one row split: {:?} | {:?}",
                    pair[0].text(),
                    pair[1].text()
                );
            }
            let words: usize = lines.iter().map(|line| line.words.len()).sum();
            println!("{exact} of {words} words with exact carets");
            if let Some(word) = lines.iter().flat_map(|line| &line.words).find(|word| !word.carets.is_empty()) {
                println!("carets of {:?}: {:?}", word.text, word.carets);
            }
        }
    }
}
