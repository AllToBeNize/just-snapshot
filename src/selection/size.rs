//! Exact sizes: typing a width and height into the size badge, and nudging
//! the selection or the selected shape with the arrow keys.

use super::*;
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::{
    System::{
        DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard},
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
    },
    UI::{
        Controls::{EM_REPLACESEL, EM_SETLIMITTEXT},
        Input::{
            Ime::ImmAssociateContext,
            KeyboardAndMouse::{VK_INSERT, VK_SHIFT, VK_TAB},
        },
    },
};

/// Posted by either size field: `wparam` is 1 to apply, 0 to cancel.
pub(super) const SIZE_DONE: u32 = WM_APP + 9;
const MAX_DIGITS: usize = 10;
const SIZE_SUBCLASS: usize = 2;

#[derive(Clone, Copy)]
pub(super) struct SizeInput {
    pub bounds: RECT,
    pub fields: [HWND; 2],
    pub field_bounds: [RECT; 2],
    separator: RECT,
    unit: RECT,
}

impl SizeInput {
    unsafe fn layout(bounds: RECT, canvas: RECT) -> Self {
        let digits = (canvas.right - canvas.left).max(canvas.bottom - canvas.top).to_string().len().max(4);
        let separator = size_badge_width(&crate::wide(" × "));
        let unit = size_badge_width(&crate::wide(" px"));
        let field = (size_badge_width(&crate::wide(&"0".repeat(digits))) + 6)
            .min((bounds.right - bounds.left - separator - unit) / 2);
        let left = bounds.left + (bounds.right - bounds.left - (2 * field + separator + unit)) / 2;
        let span = |left, width| RECT { left, right: left + width, ..bounds };
        Self {
            bounds,
            fields: [null_mut(); 2],
            field_bounds: [span(left, field), span(left + field + separator, field)],
            separator: span(left + field, separator),
            unit: span(left + 2 * field + separator, unit),
        }
    }

    pub unsafe fn paint(self, dc: HDC) {
        let (background, _) = crate::theme::palette().size_badge;
        SetDCBrushColor(dc, background);
        FillRect(dc, &self.bounds, GetStockObject(DC_BRUSH));
        paint_size_badge(dc, self.separator, w!("×"));
        paint_size_badge(dc, self.unit, w!(" px"));
    }
}

pub(super) fn parse_dimension(text: &str) -> Option<i32> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value = text.parse::<i32>().ok()?;
    (value > 0).then_some(value)
}

/// `rect` resized to `width`×`height` from its top-left corner, shifted back
/// inside `canvas` when it would hang over the edge.
pub(super) fn sized(rect: RECT, width: i32, height: i32, canvas: RECT) -> RECT {
    let width = width.min(canvas.right - canvas.left);
    let height = height.min(canvas.bottom - canvas.top);
    let left = rect.left.min(canvas.right - width).max(canvas.left);
    let top = rect.top.min(canvas.bottom - height).max(canvas.top);
    RECT { left, top, right: left + width, bottom: top + height }
}

pub(super) unsafe fn editable_size_badge(selection: &Selection) -> Option<RECT> {
    if selection.automatic || selection.chrome.hidden || selection.drag.is_some() || selection.editor.is_some() {
        return None;
    }
    size_badge(selection.rect, selection.desktop.bounds, selection.canvas)
}

/// A click on the size badge edits its label in place.
pub(super) unsafe fn begin_size_input(window: HWND, point: POINT) -> bool {
    let target = SESSION.with_borrow(|session| {
        let selection = session.as_ref()?;
        let badge = editable_size_badge(selection)?;
        contains(badge, point).then_some((badge, selection.rect, selection.canvas))
    });
    let Some((badge, rect, canvas)) = target else {
        return false;
    };
    let mut input = SizeInput::layout(badge, canvas);
    let dimensions = [rect.right - rect.left, rect.bottom - rect.top];
    for (index, value) in dimensions.into_iter().enumerate() {
        let Some(field) = create_size_field(window, input.field_bounds[index], value) else {
            for field in input.fields.into_iter().filter(|field| !field.is_null()) {
                destroy_size_field(field);
            }
            return false;
        };
        input.fields[index] = field;
    }
    SESSION.with_borrow_mut(|session| session.as_mut().unwrap().size_input = Some(input));
    for field in input.fields {
        ShowWindow(field, SW_SHOW);
    }
    let divider = (input.separator.left + input.separator.right) / 2;
    focus_size_field(input.fields[usize::from(point.x >= divider)]);
    SetCursor(LoadCursorW(null_mut(), IDC_IBEAM));
    hide_loupe(window);
    invalidate(window, &badge, 0);
    true
}

unsafe fn create_size_field(window: HWND, bounds: RECT, value: i32) -> Option<HWND> {
    let text = crate::wide(&value.to_string());
    let input = CreateWindowExW(
        0,
        w!("EDIT"),
        text.as_ptr(),
        WS_CHILD | ES_CENTER as u32 | ES_AUTOHSCROLL as u32 | ES_NUMBER as u32,
        bounds.left,
        bounds.top,
        bounds.right - bounds.left,
        bounds.bottom - bounds.top,
        window,
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    if input.is_null() {
        return None;
    }
    if SetWindowSubclass(input, Some(size_proc), SIZE_SUBCLASS, window as usize) == 0 {
        DestroyWindow(input);
        return None;
    }
    ImmAssociateContext(input, null_mut());
    SendMessageW(input, WM_SETFONT, typography::font(typography::TextStyle::Dimensions) as usize, 0);
    SendMessageW(input, EM_SETLIMITTEXT, MAX_DIGITS, 0);
    Some(input)
}

unsafe fn destroy_size_field(input: HWND) {
    RemoveWindowSubclass(input, Some(size_proc), SIZE_SUBCLASS);
    DestroyWindow(input);
}

unsafe fn focus_size_field(input: HWND) {
    SetFocus(input);
    SendMessageW(input, EM_SETSEL, 0, -1);
}

pub(super) fn valid_size_paste(text: &[u16]) -> bool {
    let Some(end) = text.iter().position(|&unit| unit == 0) else {
        return false;
    };
    (1..=MAX_DIGITS).contains(&end) && text[..end].iter().all(|&unit| matches!(unit, 0x30..=0x39))
}

unsafe fn paste_size_field(input: HWND) {
    if OpenClipboard(input) == 0 {
        return;
    }
    let handle = GetClipboardData(u32::from(CF_UNICODETEXT.0));
    let mut digits = [0u16; MAX_DIGITS + 1];
    let mut valid = false;
    if !handle.is_null() {
        let data = GlobalLock(handle).cast::<u16>();
        if !data.is_null() {
            let units = (GlobalSize(handle) / size_of::<u16>()).min(digits.len());
            for (index, digit) in digits[..units].iter_mut().enumerate() {
                *digit = data.add(index).read();
                if *digit == 0 {
                    break;
                }
            }
            valid = valid_size_paste(&digits[..units]);
            GlobalUnlock(handle);
        }
    }
    CloseClipboard();
    if valid {
        SendMessageW(input, EM_REPLACESEL, 1, digits.as_ptr() as LPARAM);
    }
}

unsafe extern "system" fn size_proc(
    input: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    parent: usize,
) -> LRESULT {
    let parent = parent as HWND;
    match message {
        WM_SETCURSOR => {
            SetCursor(LoadCursorW(null_mut(), IDC_IBEAM));
            return 1;
        }
        WM_KEYDOWN if wparam == VK_RETURN as usize => {
            PostMessageW(parent, SIZE_DONE, 1, input as LPARAM);
            return 0;
        }
        WM_KEYDOWN if wparam == VK_ESCAPE as usize => {
            PostMessageW(parent, SIZE_DONE, 0, input as LPARAM);
            return 0;
        }
        WM_KEYDOWN if wparam == VK_TAB as usize => {
            if let Some(fields) = SESSION.with_borrow(|session| Some(session.as_ref()?.size_input?.fields)) {
                focus_size_field(fields[usize::from(fields[0] == input)]);
            }
            return 0;
        }
        WM_KEYDOWN if wparam == VK_INSERT as usize && GetKeyState(VK_SHIFT as i32) < 0 => {
            paste_size_field(input);
            return 0;
        }
        WM_KEYDOWN if wparam == b'V' as usize && GetKeyState(VK_CONTROL as i32) < 0 => return 0,
        // The translated Ctrl+V character and the context menu paste through the same check.
        WM_PASTE | WM_CHAR if message == WM_PASTE || wparam == 0x16 => {
            paste_size_field(input);
            return 0;
        }
        WM_CHAR if matches!(wparam, 9 | 13 | 27) => return 0,
        WM_KILLFOCUS if !is_size_field(wparam as HWND) => {
            PostMessageW(parent, SIZE_DONE, 1, input as LPARAM);
        }
        _ => {}
    }
    DefSubclassProc(input, message, wparam, lparam)
}

pub(super) fn is_size_field(window: HWND) -> bool {
    SESSION.with_borrow(|session| {
        session.as_ref().and_then(|selection| selection.size_input).is_some_and(|input| input.fields.contains(&window))
    })
}

/// Clicks on the fixed text leave the fields open; clicks outside apply both dimensions.
pub(super) unsafe fn size_input_click(window: HWND, point: POINT) -> bool {
    let input = SESSION.with_borrow(|session| session.as_ref()?.size_input);
    if let Some(input) = input {
        if !contains(input.bounds, point) {
            finish_size_input(window, input.fields[0], true);
        }
    }
    input.is_some()
}

/// Closes the size box, applying what was typed when `apply` is set.
pub(super) unsafe fn finish_size_input(window: HWND, field: HWND, apply: bool) {
    let current = SESSION.with_borrow_mut(|session| {
        let selection = session.as_mut()?;
        if !selection.size_input?.fields.contains(&field) {
            return None;
        }
        selection.size_input.take()
    });
    let Some(input) = current else {
        return;
    };
    let typed = apply.then(|| input.fields.map(|field| String::from_utf16_lossy(&read_editor_text(field))));
    let focused = input.fields.contains(&GetFocus());
    for field in input.fields {
        destroy_size_field(field);
    }
    if focused {
        SetFocus(window);
    }
    invalidate(window, &input.bounds, 0);
    let Some([width, height]) = typed else {
        return;
    };
    let (Some(width), Some(height)) = (parse_dimension(&width), parse_dimension(&height)) else {
        show_error(window, "宽度和高度都必须是大于 0 的整数。");
        return;
    };
    set_region(window, |rect, canvas| sized(rect, width, height, canvas), true);
    update_cursor_at_pointer(window);
}

/// Changes the locked selection; `record` makes it an undo step.
unsafe fn set_region(window: HWND, change: impl FnOnce(RECT, RECT) -> RECT, record: bool) {
    let changed = SESSION.with_borrow_mut(|session| {
        let selection = session.as_mut()?;
        if selection.automatic || selection.drag.is_some() {
            return None;
        }
        let previous = selection.rect;
        let next = change(previous, selection.canvas);
        if EqualRect(&previous, &next) != 0 || outline_empty(next) {
            return None;
        }
        if record {
            selection.annotations.record_region(previous);
        }
        selection.rect = next;
        Some((previous, next, selection.canvas))
    });
    if let Some((old, new, canvas)) = changed {
        invalidate_change(window, old, new, canvas);
        invalidate(window, &old, 0);
        invalidate(window, &new, 0);
        refresh_toolbar(window);
        refresh_hint(window);
        invalidate_toolbar(window);
    }
}

/// Arrow keys: move the selected shape, or the selection; Shift moves 10
/// pixels; Ctrl resizes the selection from its bottom-right corner.
pub(super) unsafe fn nudge(window: HWND, key: u32, modifiers: u32, repeat: bool) -> bool {
    let (dx, dy) = match key {
        k if k == u32::from(VK_LEFT) => (-1, 0),
        k if k == u32::from(VK_RIGHT) => (1, 0),
        k if k == u32::from(VK_UP) => (0, -1),
        k if k == u32::from(VK_DOWN) => (0, 1),
        _ => return false,
    };
    let busy = SESSION.with_borrow(|session| {
        session.as_ref().is_none_or(|selection| {
            selection.automatic
                || selection.editor.is_some()
                || selection.drag.is_some()
                || selection.mark_drag.is_some()
                || selection.text_drag.is_some()
                || selection.annotations.draft.is_some()
        })
    });
    if busy || modifiers & !(MOD_SHIFT | MOD_CONTROL) != 0 {
        return false;
    }
    let step = if modifiers & MOD_SHIFT != 0 { 10 } else { 1 };
    let (dx, dy) = (dx * step, dy * step);
    if nudge_picks(window, dx, dy) {
        return true;
    }
    let moved_mark = SESSION.with_borrow_mut(|session| {
        let selection = session.as_mut()?;
        let index = selection.selected_mark?;
        let mark = selection.annotations.mark(index)?;
        let anchor = POINT::default();
        let next = mark.dragged(Grip::Move, anchor, POINT { x: dx, y: dy }, selection.rect, &selection.desktop);
        let dirty = [mark.bounds(), next.bounds()];
        selection.annotations.replace(index, next);
        Some(dirty)
    });
    if let Some(dirty) = moved_mark {
        for rect in dirty {
            invalidate(window, &rect, 0);
        }
        invalidate_toolbar(window);
        return true;
    }
    // Holding the key repeats; only the first press starts an undo step.
    if modifiers & MOD_CONTROL != 0 {
        set_region(
            window,
            |rect, canvas| RECT {
                right: (rect.right + dx).clamp(rect.left + 1, canvas.right),
                bottom: (rect.bottom + dy).clamp(rect.top + 1, canvas.bottom),
                ..rect
            },
            !repeat,
        );
    } else {
        set_region(
            window,
            |rect, canvas| {
                let dx = dx.clamp(canvas.left - rect.left, canvas.right - rect.right);
                let dy = dy.clamp(canvas.top - rect.top, canvas.bottom - rect.bottom);
                RECT { left: rect.left + dx, top: rect.top + dy, right: rect.right + dx, bottom: rect.bottom + dy }
            },
            !repeat,
        );
    }
    true
}
