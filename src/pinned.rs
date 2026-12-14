use crate::{
    capture::{Image, Surface},
    hotkey::DEFAULT_OPACITY_STEP,
    codes, element_text, ocr,
    icons::{self, Icon},
    output::copy_text,
    pin_text::{Status, TextLayer, View},
    pin_translate::{self, Phase, Target as PaneTarget, TranslatePane},
    selection_geometry::{contains, mouse_point},
    show_error,
    theme::{self, argb, mix},
    toolbar::paint_size_badge,
    translate::{self, Service, LANGUAGES},
    translate_settings,
    ui::{self, Fonts},
};
use std::{
    cell::{Cell, RefCell},
    io,
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::WM_MOUSELEAVE,
            HiDpi::GetDpiForWindow,
            Shell::ShellExecuteW,
            Input::KeyboardAndMouse::{
                GetDoubleClickTime, GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE,
                TME_NONCLIENT, TRACKMOUSEEVENT, VK_CONTROL, VK_ESCAPE, VK_SHIFT,
            },
            WindowsAndMessaging::*,
        },
    },
};

const CLASS: *const u16 = w!("Snapshot.Pinned");
const TOGGLE_ORIGINAL: &str = "显示原文";
const TOGGLE_TRANSLATION: &str = "显示译文";
const POPUP_CLASS: *const u16 = w!("Snapshot.Translation");
/// Gap between a pin and its translation popup.
const POPUP_GAP: i32 = 8;
/// Room around the image for its shadow and rings.
const GLOW: i32 = 8;
/// The pushpin's size, 96-DPI pixels; it sits above the image's top-right
/// corner, in see-through room the window keeps above the glow.
const PUSHPIN: i32 = 20;
const PUSHPIN_GAP: i32 = 3;
/// The red mixed into the hover ring (COLORREF, 0x00BBGGRR): Snipaste's soft red.
const HOVER_RED: u32 = 0x006f_6ff2;
const BADGE_TIMER: usize = 1;
const BADGE_DURATION_MS: u32 = 1200;
const MIN_OPACITY: i32 = 15;
const WHEEL_NOTCH: i32 = 120;
const TOAST_TIMER: usize = 2;
const TOAST_MS: u32 = 2400;
/// Posted by the recognition thread; `lparam` owns a `Box<Recognized>`.
const OCR_DONE: u32 = WM_APP + 1;
/// Posted by the translation thread; `wparam` is the request id and `lparam`
/// owns a `Box<Outcome>`.
const TRANSLATE_DONE: u32 = WM_APP + 2;
/// The translation settings changed; pins waiting for them try again.
const RETRANSLATE: u32 = WM_APP + 3;
/// Posted by the image search thread; `lparam` owns a `Box<image_search::Outcome>`.
const SEARCH_DONE: u32 = WM_APP + 4;
const SHIMMER_TIMER: usize = 3;
const SHIMMER_FRAME_MS: u32 = 33;
const WHEEL_SCROLL: i32 = 48;
const WM_NCMOUSELEAVE: u32 = 0x02a2;

thread_local! {
    static OPACITY_STEP: Cell<u8> = const { Cell::new(DEFAULT_OPACITY_STEP) };
    /// The group new pins join: the one last picked in a pin's menu.
    static CURRENT_GROUP: Cell<u32> = const { Cell::new(1) };
    /// Groups hidden from the tray or a pin's menu.
    static HIDDEN_GROUPS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    /// Recently closed pins, newest first, for 找回关闭的贴图.
    static CLOSED: RefCell<Vec<Closed>> = const { RefCell::new(Vec::new()) };
    /// Pins to draw again once the current message is handled.
    static DIRTY: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
}

/// How many closed pins can be brought back.
pub const CLOSED_KEPT: usize = 10;

/// A closed pin as it was: the picture squeezed into a PNG in the
/// background, where it sat, how it looked.
struct Closed {
    picture: std::thread::JoinHandle<Result<Vec<u8>, String>>,
    /// The window's bounds, glow included.
    window: RECT,
    /// The see-through room above the glow (the pushpin's).
    room: i32,
    width: i32,
    height: i32,
    zoom: f64,
    opacity: i32,
    group: u32,
    above: bool,
    mode: Mode,
    /// "14:05 关闭", for the tray menu.
    closed_at: String,
}

const MENU_COPY: usize = 1;
const MENU_SAVE: usize = 2;
const MENU_NEW_GROUP: usize = 4;
const MENU_HIDE_GROUP: usize = 5;
const MENU_CLOSE: usize = 6;
const MENU_ABOVE: usize = 7;
const MENU_HIDE: usize = 8;
const MENU_DESELECT: usize = 9;
const MENU_EXTRACT: usize = 10;
const MENU_TRANSLATE: usize = 11;
const MENU_RECOGNIZE: usize = 12;
/// "Move to group N" items start here.
const MENU_GROUP: usize = 100;
/// The image search engines, past any group number.
const MENU_SEARCH: usize = 0x8000;

pub fn opacity_step() -> u8 {
    OPACITY_STEP.get()
}

pub fn set_opacity_step(step: u8) {
    OPACITY_STEP.set(step);
}

/// What a pin does with its image besides showing it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Plain,
    /// Recognize the text so it can be selected and copied.
    Text,
    /// Recognize the text and translate it in a panel beside the image.
    Translate,
}

/// Text lines and QR codes / barcodes found in a pin.
type Recognized = Result<(Vec<ocr::Line>, Vec<codes::Code>), String>;

enum Outcome {
    Done(String),
    Unconfigured,
    Failed(String),
}

#[derive(Clone, Copy)]
enum Badge {
    Zoom,
    Opacity,
    /// A short confirmation such as "已复制图片", for pins without a text layer.
    Note,
}

struct Pin {
    surface: Surface,
    width: i32,
    height: i32,
    zoom: f64,
    opacity: i32,
    opacity_wheel_remainder: i32,
    badge: Option<Badge>,
    /// Present on pins made with "extract text" or "translate".
    text: Option<TextLayer>,
    /// Present on pins made with "translate".
    translate: Option<TranslatePane>,
    /// The small window beside the pin that shows the translation.
    popup: HWND,
    /// Kept for recognizing again after a failure.
    source: Option<Image>,
    /// The text came from that program, not from recognition.
    read_from_element: bool,
    /// Whether the current text drag has moved past its first word.
    dragged: bool,
    scale: f32,
    fonts: Fonts,
    /// Pins are shown and hidden by group from the tray.
    group: u32,
    /// Kept above the other pins even when they are clicked.
    above: bool,
    /// Picked with Ctrl+click; dragging, the wheel, Esc and the menu act on
    /// every selected pin together.
    selected: bool,
    /// Hidden on its own (not with its group) until the tray shows pins again.
    hidden: bool,
    /// When and where the last double-click was, so a third click selects the line.
    double_click: Option<(u32, POINT)>,
    /// The pointer is over the pin.
    hovering: bool,
    /// The pointer is near the top-right corner, where the pushpin shows;
    /// elsewhere it would cover what is pinned.
    near_pushpin: bool,
    note: String,
    /// The image with the translation drawn over the original lines.
    translated: Option<Surface>,
    /// Showing the original even though a translation is ready.
    show_original: bool,
}

impl Pin {
    fn s(&self, value: i32) -> i32 {
        (value as f32 * self.scale).round() as i32
    }

    /// The image size at the current zoom.
    fn display_size(&self) -> (i32, i32) {
        let size = |value: i32| (f64::from(value) * self.zoom).round().max(1.0) as i32;
        (size(self.width), size(self.height))
    }

    /// The whole window: the image, the glow, and the room above for the pushpin.
    fn window_size(&self) -> (i32, i32) {
        let (width, height) = self.display_size();
        (width + GLOW * 2, height + GLOW * 2 + self.room())
    }

    /// See-through room above the glow, where the pushpin goes.
    fn room(&self) -> i32 {
        pushpin_room(self.scale)
    }

    /// The image area inside the glow, in client pixels.
    fn image_rect(&self) -> RECT {
        let (width, height) = self.display_size();
        let top = GLOW + self.room();
        RECT {
            left: GLOW,
            top,
            right: GLOW + width,
            bottom: top + height,
        }
    }

    /// The translation popup's layout, in its client pixels.
    unsafe fn pane_layout(&self) -> Option<pin_translate::Layout> {
        let pane = self.translate.as_ref()?;
        if self.popup.is_null() {
            return None;
        }
        let mut client = RECT::default();
        GetClientRect(self.popup, &mut client);
        let dc = GetDC(self.popup);
        let layout = pane.layout(client, self.scale, dc, &self.fonts);
        ReleaseDC(self.popup, dc);
        Some(layout)
    }

    unsafe fn pane_hit(&self, point: POINT) -> Option<PaneTarget> {
        let layout = self.pane_layout()?;
        self.translate.as_ref()?.hit(&layout, point)
    }

    unsafe fn view(&self, _window: HWND) -> View {
        let image = self.image_rect();
        View {
            origin: POINT {
                x: image.left,
                y: image.top,
            },
            zoom: (image.right - image.left) as f32 / self.width as f32,
            scale: self.scale,
        }
    }

    /// Whether the translation covers the original right now.
    fn showing_translation(&self) -> bool {
        self.translated.is_some() && !self.show_original
    }

    /// The 显示原文 / 显示译文 switch in the top-left corner of the image.
    unsafe fn toggle_button(&self, dc: HDC) -> Option<RECT> {
        self.translated.as_ref()?;
        let image = self.image_rect();
        let width = ui::measure(dc, TOGGLE_ORIGINAL, self.fonts.small) + self.s(20);
        let (height, margin) = (self.s(26), self.s(6));
        let rect = RECT {
            left: image.left + margin,
            top: image.top + margin,
            right: image.left + margin + width,
            bottom: image.top + margin + height,
        };
        (rect.right <= image.right && rect.bottom <= image.bottom).then_some(rect)
    }

    unsafe fn over_toggle(&self, window: HWND, point: POINT) -> bool {
        let dc = GetDC(window);
        let button = self.toggle_button(dc);
        ReleaseDC(window, dc);
        button.is_some_and(|button| contains(button, point))
    }

    /// The pushpin in the top-right corner, shown (and clickable) while the
    /// pointer is near that corner: pressed down when kept above the other
    /// pins, raised otherwise.
    fn pushpin(&self) -> Option<RECT> {
        if !self.hovering {
            return None;
        }
        self.pushpin_place()
    }

    /// Where the pushpin goes, whether it shows or not: above the image,
    /// flush with its right edge, so it never covers the picture.
    fn pushpin_place(&self) -> Option<RECT> {
        let image = self.image_rect();
        let size = self.s(PUSHPIN);
        let bottom = image.top - self.s(PUSHPIN_GAP);
        let rect = RECT { left: image.right - size, top: bottom - size, right: image.right, bottom };
        (rect.left >= image.left && rect.top >= 0).then_some(rect)
    }

    /// The corner the pointer brings the pushpin out in: the image's top
    /// right and the pushpin above it.
    fn near_corner(&self, point: POINT) -> bool {
        let image = self.image_rect();
        let reach = self.s(48);
        point.x >= image.right - reach && point.x < image.right + GLOW && point.y >= 0 && point.y < image.top + reach
    }

    fn over_pushpin(&self, point: POINT) -> bool {
        self.pushpin().is_some_and(|rect| contains(rect, point))
    }
}

pub unsafe fn register(instance: HINSTANCE) -> io::Result<()> {
    let class = WNDCLASSW {
        style: CS_DBLCLKS,
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        hCursor: LoadCursorW(null_mut(), IDC_SIZEALL),
        lpszClassName: CLASS,
        ..Default::default()
    };
    if RegisterClassW(&class) == 0 {
        return Err(io::Error::last_os_error());
    }
    let popup = WNDCLASSW {
        style: CS_DROPSHADOW,
        lpfnWndProc: Some(popup_proc),
        hInstance: instance,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        lpszClassName: POPUP_CLASS,
        ..Default::default()
    };
    if RegisterClassW(&popup) == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Pins `image` at `bounds`. Text and translate pins recognize the text in
/// the background; translate pins then show the translation in a popup beside it.
pub unsafe fn open(image: Image, bounds: RECT, mode: Mode, element: Option<element_text::Source>) -> io::Result<()> {
    let source = (mode != Mode::Plain).then(|| image.clone());
    let (surface, width, height) = image.into_surface()?;
    let window = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
        CLASS,
        w!("just-snapshot 贴图"),
        WS_POPUP,
        bounds.left - GLOW,
        bounds.top - GLOW - pushpin_room(1.0),
        width + GLOW * 2,
        height + GLOW * 2 + pushpin_room(1.0),
        null_mut(),
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    if window.is_null() {
        return Err(io::Error::last_os_error());
    }
    let scale = match GetDpiForWindow(window) {
        0 => 1.0,
        dpi => dpi as f32 / 96.0,
    };
    // The room above grows with the screen's scale, known only now; the window is not shown yet.
    let room = pushpin_room(scale);
    SetWindowPos(window, null_mut(), bounds.left - GLOW, bounds.top - GLOW - room, width + GLOW * 2, height + GLOW * 2 + room, SWP_NOZORDER | SWP_NOACTIVATE);
    let pin = Box::new(Pin {
        surface,
        width,
        height,
        zoom: 1.0,
        opacity: 100,
        opacity_wheel_remainder: 0,
        badge: None,
        text: source.is_some().then(TextLayer::new),
        translate: (mode == Mode::Translate).then(TranslatePane::new),
        popup: null_mut(),
        source,
        read_from_element: false,
        dragged: false,
        scale,
        fonts: Fonts::new(scale),
        group: CURRENT_GROUP.get(),
        above: false,
        selected: false,
        hidden: false,
        double_click: None,
        hovering: false,
        near_pushpin: false,
        note: String::new(),
        translated: None,
        show_original: false,
    });
    // A new pin in a hidden group brings the group back.
    let group = pin.group;
    let regrouped = HIDDEN_GROUPS.with_borrow_mut(|hidden| {
        let before = hidden.len();
        hidden.retain(|&other| other != group);
        hidden.len() != before
    });
    let recognize = pin.source.is_some();
    let pin = Box::into_raw(pin);
    SetWindowLongPtrW(window, GWLP_USERDATA, pin as isize);
    // Per-pixel alpha: the shadow and the selection ring are see-through.
    present(window, &*pin);
    ShowWindow(window, SW_SHOW);
    SetForegroundWindow(window);
    if regrouped {
        // The rest of the group comes back with it.
        apply_visibility();
    }
    if (*pin).translate.is_some() {
        open_popup(window, &mut *pin);
    }
    if recognize {
        start_recognition(window, &mut *pin, element);
    }
    // A new pin starts on top and selected; pins kept above the others go back over it.
    select_only(window);
    raise_above_pins();
    flush();
    Ok(())
}

/// Keeps a closing pin for 找回关闭的贴图; the oldest beyond `CLOSED_KEPT` goes.
unsafe fn remember_closed(window: HWND, pin: &Pin) {
    let Ok(image) = pin_image(pin) else { return };
    let mut bounds = RECT::default();
    GetWindowRect(window, &mut bounds);
    let picture = std::thread::spawn(move || {
        let mut png = Vec::new();
        image.write_png(&mut png).map(|()| png).map_err(|error| error.to_string())
    });
    let mut time = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut time);
    let mode = if pin.translate.is_some() {
        Mode::Translate
    } else if pin.text.is_some() {
        Mode::Text
    } else {
        Mode::Plain
    };
    let closed = Closed {
        picture,
        window: bounds,
        room: pin.room(),
        width: pin.width,
        height: pin.height,
        zoom: pin.zoom,
        opacity: pin.opacity,
        group: pin.group,
        above: pin.above,
        mode,
        closed_at: format!("{:02}:{:02} 关闭", time.wHour, time.wMinute),
    };
    CLOSED.with_borrow_mut(|closed_pins| {
        closed_pins.insert(0, closed);
        closed_pins.truncate(CLOSED_KEPT);
    });
}

/// The closed pins for the tray menu, newest first: "14:05 关闭 · 640×360 · 文字".
pub fn closed_pins() -> Vec<String> {
    CLOSED.with_borrow(|closed| {
        closed
            .iter()
            .map(|pin| {
                let kind = match pin.mode {
                    Mode::Plain => "",
                    Mode::Text => " · 文字",
                    Mode::Translate => " · 翻译",
                };
                format!("{} · {}×{}{kind}", pin.closed_at, pin.width, pin.height)
            })
            .collect()
    })
}

/// Opens closed pin `index` (0 is the newest) again where it was.
pub unsafe fn restore_closed(index: usize) -> Result<(), String> {
    let Some(closed) = CLOSED.with_borrow_mut(|closed| (index < closed.len()).then(|| closed.remove(index))) else {
        return Ok(());
    };
    let png = closed.picture.join().map_err(|_| "关闭的贴图没能保存下来。".to_string())??;
    let mut image = crate::app_icon::decode(&png).ok_or("关闭的贴图没能读回来。")?;
    // GDI captures carry no alpha; keep the picture exactly as it was.
    for pixel in image.pixels.chunks_exact_mut(4) {
        pixel[3] = 0;
    }
    // Below the pushpin's room and the glow.
    let top = closed.window.top + closed.room + GLOW;
    let image_bounds = RECT {
        left: closed.window.left + GLOW,
        top,
        right: closed.window.left + GLOW + closed.width,
        bottom: top + closed.height,
    };
    let previous_group = CURRENT_GROUP.replace(closed.group);
    let opened = open(image, image_bounds, closed.mode, None);
    CURRENT_GROUP.set(previous_group);
    opened.map_err(|error| error.to_string())?;
    // `open` selects the new pin; find it and put back how it looked.
    let Some((window, pin)) = pins().into_iter().find(|&(_, pin)| (*pin).selected) else { return Ok(()) };
    (*pin).above = closed.above;
    if closed.zoom != 1.0 {
        (*pin).zoom = closed.zoom;
        let (width, height) = (*pin).window_size();
        SetWindowPos(window, null_mut(), 0, 0, width, height, SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER);
    }
    (*pin).opacity = closed.opacity;
    raise_above_pins();
    invalidate(window);
    flush();
    Ok(())
}

/// Brings back every closed pin, oldest first so the newest ends on top.
pub unsafe fn restore_all_closed() -> Result<(), String> {
    let count = CLOSED.with_borrow(Vec::len);
    for index in (0..count).rev() {
        restore_closed(index)?;
    }
    Ok(())
}

/// A millisecond clock for animations; only differences matter.
fn now_ms() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_millis() as u32)
}

/// Every pin window with its state.
unsafe fn pins() -> Vec<(HWND, *mut Pin)> {
    let mut found = Vec::new();
    let mut window = FindWindowExW(null_mut(), null_mut(), CLASS, null());
    while !window.is_null() {
        let pin = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Pin;
        if !pin.is_null() {
            found.push((window, pin));
        }
        window = FindWindowExW(null_mut(), window, CLASS, null());
    }
    found
}

/// Each group with its pin count and whether it is shown, in order.
pub unsafe fn groups() -> Vec<(u32, usize, bool)> {
    let mut groups: Vec<(u32, usize, bool)> = Vec::new();
    for (_, pin) in pins() {
        let group = (*pin).group;
        match groups.iter_mut().find(|(other, ..)| *other == group) {
            Some(entry) => entry.1 += 1,
            None => groups.push((group, 1, !is_hidden(group))),
        }
    }
    groups.sort_by_key(|&(group, ..)| group);
    groups
}

fn is_hidden(group: u32) -> bool {
    HIDDEN_GROUPS.with_borrow(|hidden| hidden.contains(&group))
}

/// Shows or hides every pin, with its translation popup.
unsafe fn apply_visibility() {
    for (window, pin) in pins() {
        let show = if is_hidden((*pin).group) || (*pin).hidden { SW_HIDE } else { SW_SHOWNOACTIVATE };
        ShowWindow(window, show);
        if !(*pin).popup.is_null() {
            ShowWindow((*pin).popup, show);
        }
    }
}

pub unsafe fn set_all_hidden(hidden: bool) {
    let all: Vec<u32> = if hidden { groups().into_iter().map(|(group, ..)| group).collect() } else { Vec::new() };
    if !hidden {
        // "全部显示" also brings back pins hidden on their own.
        for (_, pin) in pins() {
            (*pin).hidden = false;
        }
    }
    HIDDEN_GROUPS.set(all);
    apply_visibility();
}

/// Shows a hidden group or hides a shown one. Showing a group also brings
/// back its pins that were hidden on their own.
pub unsafe fn toggle_group(group: u32) {
    let shown = HIDDEN_GROUPS.with_borrow_mut(|hidden| {
        if let Some(index) = hidden.iter().position(|&other| other == group) {
            hidden.remove(index);
            true
        } else {
            hidden.push(group);
            false
        }
    });
    if shown {
        for (_, pin) in pins().into_iter().filter(|&(_, pin)| (*pin).group == group) {
            (*pin).hidden = false;
        }
    }
    apply_visibility();
}

/// The pins an action on `window` applies to: every selected pin when it is
/// one of them, else just it.
unsafe fn targets(window: HWND) -> Vec<(HWND, *mut Pin)> {
    let all = pins();
    let in_selection = all.iter().any(|&(other, pin)| other == window && (*pin).selected);
    all.into_iter()
        .filter(|&(other, pin)| if in_selection { (*pin).selected } else { other == window })
        .collect()
}

unsafe fn set_selected(window: HWND, pin: &mut Pin, selected: bool) {
    if pin.selected != selected {
        pin.selected = selected;
        invalidate(window);
    }
}

/// Ctrl+click: adds the pin to the selection or takes it out.
unsafe fn toggle_selected(window: HWND, pin: &mut Pin) {
    set_selected(window, pin, !pin.selected);
}

/// A plain click: this pin becomes the only selected one, like in a file list.
unsafe fn select_only(window: HWND) {
    for (other, other_pin) in pins() {
        set_selected(other, &mut *other_pin, other == window);
    }
}

/// A press soon after a double-click, close to it, is the third click.
unsafe fn is_triple_click(pin: &mut Pin, point: POINT) -> bool {
    let Some((time, at)) = pin.double_click.take() else { return false };
    let soon = (GetMessageTime() as u32).wrapping_sub(time) <= GetDoubleClickTime();
    let near = (point.x - at.x).abs() <= GetSystemMetrics(SM_CXDOUBLECLK) && (point.y - at.y).abs() <= GetSystemMetrics(SM_CYDOUBLECLK);
    soon && near && pin.text.is_some()
}

fn ctrl_down() -> bool {
    unsafe { GetKeyState(i32::from(VK_CONTROL)) < 0 }
}

/// Puts the pins kept above the others back on top of the pin stack. A
/// hidden one stays hidden: the z-order changes without showing it.
unsafe fn raise_above_pins() {
    for (window, pin) in pins() {
        if (*pin).above {
            SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
}

/// Moves the other selected pins along with `window`, which is being dragged to `next`.
unsafe fn drag_selection(window: HWND, next: RECT) {
    let mut current = RECT::default();
    GetWindowRect(window, &mut current);
    let (dx, dy) = (next.left - current.left, next.top - current.top);
    if dx == 0 && dy == 0 {
        return;
    }
    for (other, _) in targets(window).into_iter().filter(|&(other, _)| other != window) {
        let mut bounds = RECT::default();
        GetWindowRect(other, &mut bounds);
        SetWindowPos(other, null_mut(), bounds.left + dx, bounds.top + dy, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Zooms the pin by `factor`, keeping its top-left corner.
unsafe fn zoom_by(window: HWND, pin: &mut Pin, factor: f64) {
    pin.zoom = (pin.zoom * factor).clamp(0.15, 4.0);
    let (width, height) = pin.window_size();
    SetWindowPos(window, null_mut(), 0, 0, width, height, SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER);
    show_badge(window, pin, Badge::Zoom);
}

unsafe fn change_opacity(window: HWND, pin: &mut Pin, notches: i32) {
    pin.opacity = (pin.opacity + notches * i32::from(opacity_step())).clamp(MIN_OPACITY, 100);
    show_badge(window, pin, Badge::Opacity);
}

unsafe fn show_badge(window: HWND, pin: &mut Pin, badge: Badge) {
    if SetTimer(window, BADGE_TIMER, BADGE_DURATION_MS, None) != 0 {
        pin.badge = Some(badge);
    }
    invalidate(window);
}

pub unsafe fn close_all() {
    for (window, _) in pins() {
        DestroyWindow(window);
    }
}

/// The pin's image as shown, at its original size.
unsafe fn pin_image(pin: &Pin) -> io::Result<Image> {
    pin.surface.image(pin.width, pin.height)
}

unsafe fn copy_image(window: HWND, pin: &mut Pin) {
    let result = pin_image(pin)
        .map_err(|error| error.to_string())
        .and_then(|image| crate::output::copy_image(window, &image));
    match result {
        Ok(()) => toast(window, pin, "已复制图片".into()),
        Err(error) => show_error(window, &format!("无法复制图片。\n{error}")),
    }
}

unsafe fn save_image(window: HWND, pin: &mut Pin) {
    let result = pin_image(pin)
        .map_err(|error| format!("无法保存图片。\n{error}"))
        .and_then(|image| crate::output::deliver(window, &image, crate::output::Target::Save));
    match result {
        Ok(true) => toast(window, pin, "已保存".into()),
        Ok(false) => {}
        Err(error) => show_error(window, &error),
    }
}

/// The right-click menu: copy, save, image search, 置顶 (above the other pins), groups and
/// close. With several pins selected, the window and group items act on all of them.
unsafe fn context_menu(window: HWND, pin: &mut Pin) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let targets = targets(window);
    let count = targets.len();
    let several = |single: &str, many: &str| crate::wide(&if count > 1 { many.replace("{n}", &count.to_string()) } else { single.to_string() });
    AppendMenuW(menu, MF_STRING, MENU_COPY, w!("复制图片\tCtrl+C"));
    AppendMenuW(menu, MF_STRING, MENU_SAVE, w!("保存…"));
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    // Turn this pin into a text or translate pin; already done shows checked.
    let done = |on: bool| if on { MF_CHECKED | MF_GRAYED } else { 0 };
    AppendMenuW(menu, MF_STRING | done(pin.text.is_some()), MENU_EXTRACT, w!("提取文字"));
    AppendMenuW(menu, MF_STRING | done(pin.translate.is_some()), MENU_TRANSLATE, w!("翻译"));
    if pin.read_from_element {
        // Text only drawn as pixels (images, canvases) is not in what the program gave.
        AppendMenuW(menu, MF_STRING, MENU_RECOGNIZE, w!("用 OCR 重新识别"));
    }
    // A settings file that cannot be read still leaves the way to fix it.
    let engines = crate::image_search::load().unwrap_or_default();
    let search_menu = CreatePopupMenu();
    if !search_menu.is_null() {
        crate::image_search::append_items(search_menu, MENU_SEARCH, &engines);
        AppendMenuW(menu, MF_POPUP, search_menu as usize, w!("识图"));
    }
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    let check = |on: bool| if on { MF_CHECKED } else { 0 };
    // Every pin stays above other windows; 置顶 keeps one above the other pins.
    let above_label = several("置顶", "置顶（选中的 {n} 张）");
    AppendMenuW(menu, MF_STRING | check(pin.above), MENU_ABOVE, above_label.as_ptr());
    let groups_menu = CreatePopupMenu();
    let groups = groups();
    let newest = groups.iter().map(|&(group, ..)| group).max().unwrap_or(1);
    if !groups_menu.is_null() {
        for (group, count, _) in &groups {
            let label = crate::wide(&format!("组 {group}（{count} 张）"));
            let flags = MF_STRING | if *group == pin.group { MF_CHECKED } else { 0 };
            AppendMenuW(groups_menu, flags, MENU_GROUP + *group as usize, label.as_ptr());
        }
        AppendMenuW(groups_menu, MF_SEPARATOR, 0, null());
        let new_group = several("移到新组", "把选中的 {n} 张放进新组");
        AppendMenuW(groups_menu, MF_STRING, MENU_NEW_GROUP, new_group.as_ptr());
        let label = crate::wide(&if count > 1 { format!("分组（选中的 {count} 张）") } else { format!("分组：组 {}", pin.group) });
        AppendMenuW(menu, MF_POPUP, groups_menu as usize, label.as_ptr());
    }
    let hide_label = several("隐藏这张", "隐藏选中的 {n} 张");
    AppendMenuW(menu, MF_STRING, MENU_HIDE, hide_label.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_HIDE_GROUP, w!("隐藏本组"));
    if count > 1 {
        AppendMenuW(menu, MF_STRING, MENU_DESELECT, w!("取消选择"));
    }
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    let close_label = several("关闭\tEsc", "关闭选中的 {n} 张\tEsc");
    AppendMenuW(menu, MF_STRING, MENU_CLOSE, close_label.as_ptr());
    let mut cursor = POINT::default();
    GetCursorPos(&mut cursor);
    let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, cursor.x, cursor.y, 0, window, null());
    DestroyMenu(menu);
    match chosen as usize {
        MENU_COPY => copy_image(window, pin),
        MENU_SAVE => save_image(window, pin),
        MENU_EXTRACT => extract_text(window, pin),
        MENU_TRANSLATE => translate_pin(window, pin),
        MENU_RECOGNIZE => {
            pin.read_from_element = false;
            start_recognition(window, pin, None);
        }
        MENU_ABOVE => {
            let above = !pin.above;
            for (other, other_pin) in &targets {
                (**other_pin).above = above;
                invalidate(*other);
            }
            raise_above_pins();
        }
        MENU_HIDE => {
            for (_, other_pin) in &targets {
                (**other_pin).hidden = true;
                (**other_pin).selected = false;
            }
            apply_visibility();
        }
        MENU_DESELECT => {
            for (other, other_pin) in &targets {
                set_selected(*other, &mut **other_pin, false);
            }
        }
        MENU_NEW_GROUP => {
            let group = newest + 1;
            for (_, other_pin) in &targets {
                (**other_pin).group = group;
            }
            CURRENT_GROUP.set(group);
            let moved = if count > 1 { format!("{count} 张已放进组 {group}") } else { format!("已移到组 {group}") };
            toast(window, pin, format!("{moved}，新贴图也会放进这一组"));
        }
        MENU_HIDE_GROUP => toggle_group(pin.group),
        id if (MENU_SEARCH..MENU_SEARCH + crate::image_search::MENU_IDS).contains(&id) => {
            match crate::image_search::picked(id, MENU_SEARCH, engines) {
                Some(crate::image_search::Pick::Engines(engines)) => match pin_image(pin) {
                    Ok(image) => {
                        toast(window, pin, crate::image_search::busy_label(&engines));
                        crate::image_search::start(window, SEARCH_DONE, engines, image);
                    }
                    Err(error) => show_error(window, &format!("无法识图。\n{error}")),
                },
                Some(crate::image_search::Pick::Settings) => {
                    if let Err(error) = crate::image_search_settings::open(window) {
                        show_error(window, &format!("无法打开识图设置。\n{error}"));
                    }
                }
                None => {}
            }
        }
        MENU_CLOSE => {
            for (other, _) in targets {
                DestroyWindow(other);
            }
        }
        id if id > MENU_GROUP => {
            let group = (id - MENU_GROUP) as u32;
            for (_, other_pin) in &targets {
                (**other_pin).group = group;
            }
            CURRENT_GROUP.set(group);
            // Joining a hidden group hides the pins with it.
            apply_visibility();
        }
        _ => {}
    }
}

/// Tells every translate pin that the translation settings changed.
pub unsafe fn translation_settings_changed() {
    let mut window = FindWindowExW(null_mut(), null_mut(), CLASS, null());
    while !window.is_null() {
        PostMessageW(window, RETRANSLATE, 0, 0);
        window = FindWindowExW(null_mut(), window, CLASS, null());
    }
}

/// Owned by the pin, so it stays above it and closes with it.
unsafe fn open_popup(window: HWND, pin: &mut Pin) {
    let popup = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        POPUP_CLASS,
        w!("just-snapshot 翻译"),
        WS_POPUP,
        0,
        0,
        0,
        0,
        window,
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    if popup.is_null() {
        show_error(window, &format!("无法打开翻译窗口。\n{}", io::Error::last_os_error()));
        return;
    }
    pin.popup = popup;
    ui::round_corners(popup);
    place_popup(window, pin);
    ShowWindow(popup, SW_SHOWNOACTIVATE);
}

/// Sizes the popup to its content and puts it beside the pin: to the right,
/// else to the left, else overlapping inside the screen, top-aligned.
unsafe fn place_popup(window: HWND, pin: &Pin) {
    let Some(pane) = &pin.translate else { return };
    if pin.popup.is_null() {
        return;
    }
    let width = pin.s(pin_translate::WIDTH);
    let dc = GetDC(pin.popup);
    let height = pane.preferred_height(width, pin.scale, dc, &pin.fonts);
    ReleaseDC(pin.popup, dc);
    let mut bounds = RECT::default();
    GetWindowRect(window, &mut bounds);
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    GetMonitorInfoW(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST), &mut monitor);
    let work = monitor.rcWork;
    let gap = pin.s(POPUP_GAP);
    let mut left = bounds.right + gap;
    if left + width > work.right {
        left = bounds.left - gap - width;
    }
    if left < work.left {
        left = (work.right - width).max(work.left);
    }
    // Level with the image, not the pushpin's room above it.
    let top = (bounds.top + pin.room()).min(work.bottom - height).max(work.top);
    SetWindowPos(pin.popup, null_mut(), left, top, width, height, SWP_NOZORDER | SWP_NOACTIVATE);
}

/// After the translation state changes: resize to fit and repaint.
unsafe fn refresh_popup(window: HWND, pin: &Pin) {
    place_popup(window, pin);
    if !pin.popup.is_null() {
        InvalidateRect(pin.popup, null(), 0);
    }
}

/// 提取文字 from the menu: recognizes the pin's text in place, so it can be
/// selected and copied like a pin made with 提取文本.
unsafe fn extract_text(window: HWND, pin: &mut Pin) {
    if pin.text.is_some() {
        return;
    }
    match pin_image(pin) {
        Ok(image) => {
            pin.source = Some(image);
            pin.text = Some(TextLayer::new());
            start_recognition(window, pin, None);
        }
        Err(error) => show_error(window, &format!("无法识别文字。\n{error}")),
    }
}

/// 翻译 from the menu: adds the translation popup; recognizes first if the
/// text is not there yet (the translation follows when it is).
unsafe fn translate_pin(window: HWND, pin: &mut Pin) {
    if pin.translate.is_some() {
        return;
    }
    pin.translate = Some(TranslatePane::new());
    open_popup(window, pin);
    match pin.text.as_ref().map(|text| &text.status) {
        None => extract_text(window, pin),
        Some(Status::Ready(_)) => start_translation(window, pin),
        Some(Status::Failed) => start_recognition(window, pin, None),
        // Still recognizing: OCR_DONE starts the translation.
        Some(Status::Recognizing) => {}
    }
}

/// Only ask the original program at capture time. A later menu command
/// must read the frozen picture even if the program has moved or changed.
unsafe fn start_recognition(window: HWND, pin: &mut Pin, element: Option<element_text::Source>) {
    let Some(source) = pin.source.clone() else { return };
    if let Some(text) = &mut pin.text {
        text.status = Status::Recognizing;
    }
    if let Some(pane) = &mut pin.translate {
        pane.phase = Phase::Recognizing;
        SetTimer(window, SHIMMER_TIMER, SHIMMER_FRAME_MS, None);
    }
    invalidate(window);
    refresh_popup(window, pin);
    let target = window as isize;
    std::thread::spawn(move || {
        // The program's own text first; recognition when it offers none.
        let read = element.and_then(element_text::read).and_then(|lines| element_text::fit_to_image(lines, &source));
        let from_element = read.is_some();
        let lines = match read {
            Some(lines) => Ok(lines),
            None => ocr::recognize(&source),
        };
        let recognized: Recognized = lines.map(|lines| (lines, codes::detect(&source)));
        let result = Box::into_raw(Box::new(recognized));
        if PostMessageW(target as HWND, OCR_DONE, usize::from(from_element), result as LPARAM) == 0 {
            // The pin was closed before recognition finished.
            drop(Box::from_raw(result));
        }
    });
}

/// Translates the recognized text into the chosen language in the background.
unsafe fn start_translation(window: HWND, pin: &mut Pin) {
    // Back to the original until the new translation arrives.
    if pin.translated.take().is_some() {
        invalidate(window);
    }
    let Some(pane) = &mut pin.translate else { return };
    let lines = pin.text.as_ref().map_or(&[][..], TextLayer::lines);
    pane.scroll = 0;
    if lines.is_empty() {
        pane.phase = Phase::NoText;
        refresh_popup(window, pin);
        return;
    }
    let text = ocr::text(lines);
    let to = pane.language.resolve(&text);
    let config = translate::Config::load();
    pane.request = pane.request.wrapping_add(1);
    pane.phase = Phase::Translating {
        to,
        provider: config.as_ref().ok().and_then(|config| config.provider),
    };
    let request = pane.request;
    SetTimer(window, SHIMMER_TIMER, SHIMMER_FRAME_MS, None);
    refresh_popup(window, pin);
    let target = window as isize;
    std::thread::spawn(move || {
        let outcome = match config.and_then(|config| Service::from_config(&config)) {
            Ok(Some(service)) => match translate::translate(&service, &text, to) {
                Ok(translation) => Outcome::Done(translation),
                Err(error) => Outcome::Failed(error),
            },
            Ok(None) => Outcome::Unconfigured,
            Err(error) => Outcome::Failed(error),
        };
        let outcome = Box::into_raw(Box::new(outcome));
        if PostMessageW(target as HWND, TRANSLATE_DONE, request as WPARAM, outcome as LPARAM) == 0 {
            drop(Box::from_raw(outcome));
        }
    });
}

unsafe fn copy_translation(window: HWND, pin: &mut Pin) {
    let Some(translation) = pin.translate.as_ref().and_then(TranslatePane::translation) else {
        return;
    };
    match copy_text(window, &translation.replace('\n', "\r\n")) {
        Ok(()) => toast(window, pin, "已复制译文".into()),
        Err(error) => show_error(window, &format!("无法复制译文。\n{error}")),
    }
}

unsafe fn open_translation_settings(window: HWND) {
    if let Err(error) = translate_settings::open(window) {
        show_error(window, &format!("无法打开翻译设置。\n{error}"));
    }
}

/// The language picker: a menu under its button.
unsafe fn pick_language(window: HWND, pin: &mut Pin) {
    let Some(layout) = pin.pane_layout() else { return };
    let Some(pane) = &pin.translate else { return };
    let menu = CreatePopupMenu();
    for (index, language) in LANGUAGES.iter().enumerate() {
        let label = match language {
            translate::Language::Auto => "自动（中文译成英文，其他译成中文）".to_string(),
            language => language.label().to_string(),
        };
        let flags = if *language == pane.language { MF_STRING | MF_CHECKED } else { MF_STRING };
        AppendMenuW(menu, flags, index + 1, crate::wide(&label).as_ptr());
    }
    let anchor = layout.language();
    let mut point = POINT {
        x: anchor.left,
        y: anchor.bottom + pin.s(4),
    };
    ClientToScreen(pin.popup, &mut point);
    let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, point.x, point.y, 0, window, null());
    DestroyMenu(menu);
    let Some(&language) = (chosen as usize).checked_sub(1).and_then(|index| LANGUAGES.get(index)) else {
        return;
    };
    if let Some(pane) = &mut pin.translate {
        pane.language = language;
    }
    start_translation(window, pin);
}

unsafe fn activate_pane(window: HWND, pin: &mut Pin, target: PaneTarget) {
    match target {
        PaneTarget::Language => pick_language(window, pin),
        PaneTarget::Copy => copy_translation(window, pin),
        PaneTarget::Settings | PaneTarget::Secondary => open_translation_settings(window),
        PaneTarget::Primary => {
            let phase = pin.translate.as_ref().map(|pane| &pane.phase);
            if matches!(phase, Some(Phase::Unconfigured)) {
                open_translation_settings(window);
            } else if pin.text.as_ref().is_some_and(|text| matches!(text.status, Status::Failed)) {
                start_recognition(window, pin, None);
            } else {
                start_translation(window, pin);
            }
        }
    }
}

/// "识别到 3 行文字、1 个二维码，…" after recognition.
fn recognized_message(lines: usize, codes: &[codes::Code]) -> String {
    let mut found = Vec::new();
    if lines > 0 {
        found.push(format!("{lines} 行文字"));
    }
    for kind in ["二维码", "条形码"] {
        let count = codes.iter().filter(|code| code.kind() == kind).count();
        if count > 0 {
            found.push(format!("{count} 个{kind}"));
        }
    }
    if found.is_empty() {
        "没有识别到文字".into()
    } else if lines > 0 {
        format!("识别到 {}，拖动选择，Ctrl+C 复制", found.join("、"))
    } else {
        format!("识别到 {}，单击复制内容", found.join("、"))
    }
}

/// Copies a code's content; with Ctrl, a link opens in the browser instead.
unsafe fn use_code(window: HWND, pin: &mut Pin, index: usize) {
    let Some(code) = pin.text.as_ref().and_then(|text| text.codes.get(index)).cloned() else { return };
    if GetKeyState(i32::from(VK_CONTROL)) < 0 {
        if let Some(link) = code.link() {
            let result = ShellExecuteW(
                window,
                w!("open"),
                crate::wide(link).as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            );
            if result as isize <= 32 {
                show_error(window, &format!("无法打开链接。\n{link}"));
            }
            return;
        }
    }
    match copy_text(window, &code.text) {
        Ok(()) => toast(window, pin, format!("已复制{}内容", code.kind())),
        Err(error) => show_error(window, &format!("无法复制{}内容。\n{error}", code.kind())),
    }
}

unsafe fn toast(window: HWND, pin: &mut Pin, message: String) {
    if let Some(text) = &mut pin.text {
        text.toast = Some(message);
        SetTimer(window, TOAST_TIMER, TOAST_MS, None);
    } else if SetTimer(window, BADGE_TIMER, TOAST_MS, None) != 0 {
        pin.note = message;
        pin.badge = Some(Badge::Note);
    }
    invalidate(window);
}

unsafe fn copy(window: HWND, pin: &mut Pin) {
    let Some(text) = &pin.text else { return };
    if text.lines().is_empty() {
        return;
    }
    let value = text.copy_text();
    match copy_text(window, &value) {
        Ok(()) => {
            let count = value.chars().filter(|c| !c.is_whitespace()).count();
            toast(window, pin, format!("已复制 {count} 个字"));
        }
        Err(error) => show_error(window, &format!("无法复制文字。\n{error}")),
    }
}

/// Starts leave tracking for the client area or the frame.
unsafe fn track_leave(window: HWND, client: bool) {
    let mut track = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: if client { TME_LEAVE } else { TME_LEAVE | TME_NONCLIENT },
        hwndTrack: window,
        dwHoverTime: 0,
    };
    TrackMouseEvent(&mut track);
}

/// Shows the pushpin while the pointer (client coordinates) is near its corner.
unsafe fn update_corner(window: HWND, pin: &mut Pin, point: Option<POINT>) {
    let near = point.is_some_and(|point| pin.near_corner(point));
    if pin.near_pushpin != near {
        pin.near_pushpin = near;
        invalidate(window);
    }
}

unsafe fn set_hover(window: HWND, pin: &mut Pin, hovering: bool) {
    if pin.hovering != hovering {
        pin.hovering = hovering;
        invalidate(window);
    }
    if let Some(text) = &mut pin.text {
        if text.hovering != hovering {
            text.hovering = hovering;
            invalidate(window);
        }
    }
}

/// Handles the message, then draws the pins that changed: layered windows
/// fed by `UpdateLayeredWindow` get no WM_PAINT.
unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let result = pin_proc(window, message, wparam, lparam);
    flush();
    result
}

/// Marks a pin to be drawn again after the current message.
unsafe fn invalidate(window: HWND) {
    DIRTY.with_borrow_mut(|dirty| {
        if !dirty.contains(&(window as isize)) {
            dirty.push(window as isize);
        }
    });
}

/// Draws every pin marked by `invalidate`.
unsafe fn flush() {
    for window in DIRTY.take() {
        let window = window as HWND;
        let pin = GetWindowLongPtrW(window, GWLP_USERDATA) as *const Pin;
        if IsWindow(window) != 0 && !pin.is_null() {
            present(window, &*pin);
        }
    }
}

/// Renders the pin with per-pixel alpha and hands it to the window.
unsafe fn present(window: HWND, pin: &Pin) {
    let (width, height) = pin.window_size();
    let Ok(surface) = Surface::new(null_mut(), width, height) else { return };
    paint_pin(window, pin, surface.dc, RECT { left: 0, top: 0, right: width, bottom: height });
    GdiFlush();
    compose(surface.bytes_mut(width, height), width, height, pin.image_rect(), pin.edge(), theme::palette().accent);
    // Outside the image: drawn with its own alpha over the see-through room.
    paint_pushpin_layer(surface.dc, pin);
    GdiFlush();
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: ((pin.opacity * 255 + 50) / 100) as u8,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let size = SIZE { cx: width, cy: height };
    let origin = POINT::default();
    let screen = GetDC(null_mut());
    UpdateLayeredWindow(window, screen, null(), &size, surface.dc, &origin, 0, &blend, ULW_ALPHA);
    ReleaseDC(null_mut(), screen);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    Plain,
    Hovered,
    Selected,
    /// Selected and under the pointer: the selection ring with the hover's
    /// red around it.
    SelectedHovered,
}

impl Pin {
    fn edge(&self) -> Edge {
        match (self.selected, self.hovering) {
            (true, true) => Edge::SelectedHovered,
            (true, false) => Edge::Selected,
            (false, true) => Edge::Hovered,
            (false, false) => Edge::Plain,
        }
    }
}

/// Turns the painted pin into premultiplied BGRA: the image opaque, around
/// it a soft see-through shadow, and a thin ring hugging the image: red-blue
/// on hover, the accent blue when selected; a selected pin under the pointer
/// gets a band from red outside to the accent inside (the color over the
/// shadow).
fn compose(pixels: &mut [u8], width: i32, height: i32, image: RECT, edge: Edge, accent: u32) {
    let glow = GLOW as f32;
    for y in 0..height {
        let cy = y as f32 + 0.5;
        let dy = (image.top as f32 - cy).max(cy - image.bottom as f32).max(0.0);
        for x in 0..width {
            let index = ((y * width + x) * 4) as usize;
            let cx = x as f32 + 0.5;
            let dx = (image.left as f32 - cx).max(cx - image.right as f32).max(0.0);
            if dx == 0.0 && dy == 0.0 {
                pixels[index + 3] = 255;
                continue;
            }
            let distance = (dx * dx + dy * dy).sqrt();
            let fade = (1.0 - distance / glow).clamp(0.0, 1.0);
            let shadow = 0.22 * fade * fade;
            // A ring `width` px wide with a soft outer pixel.
            let ring = |width: f32, alpha: f32| alpha * (1.0 - (distance - width).max(0.0) / 1.2).clamp(0.0, 1.0);
            let (color, ring_alpha) = match edge {
                Edge::Plain => (0, 0.0),
                Edge::Hovered => (mix(HOVER_RED, accent, 0.5), ring(1.5, 0.55)),
                Edge::Selected => (accent, ring(1.0, 0.85)),
                // The selection ring as it is, with the hover's red in a
                // 5 px band around it, denser towards the image.
                Edge::SelectedHovered => {
                    let blue = ring(1.0, 0.85);
                    let inward = (1.0 - distance / 5.0).clamp(0.0, 1.0);
                    let red = (0.18 + 0.37 * inward) * (5.0 - distance).clamp(0.0, 1.0);
                    if blue >= red { (accent, blue) } else { (mix(HOVER_RED, accent, inward * 0.5), red) }
                }
            };
            let alpha = ring_alpha + shadow * (1.0 - ring_alpha);
            // Premultiplied: the shadow is black, so only the ring adds color.
            let channel = |shift: u32| ((color >> shift) & 0xff) as f32 * ring_alpha;
            pixels[index] = channel(16).round() as u8;
            pixels[index + 1] = channel(8).round() as u8;
            pixels[index + 2] = channel(0).round() as u8;
            pixels[index + 3] = (alpha * 255.0).round() as u8;
        }
    }
}

unsafe extern "system" fn pin_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let pin = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Pin;
    match message {
        WM_NCHITTEST => {
            if !pin.is_null() {
                let mut point = mouse_point(lparam);
                ScreenToClient(window, &mut point);
                if (*pin).over_pushpin(point) {
                    return HTCLIENT as LRESULT;
                }
            }
            if !pin.is_null() && (*pin).translated.is_some() {
                let mut point = mouse_point(lparam);
                ScreenToClient(window, &mut point);
                if (*pin).over_toggle(window, point) {
                    return HTCLIENT as LRESULT;
                }
                // Over the translation the whole image drags; the original text is hidden.
                if (*pin).showing_translation() {
                    return HTCAPTION as LRESULT;
                }
            }
            if !pin.is_null() && (*pin).text.is_some() {
                let mut point = mouse_point(lparam);
                ScreenToClient(window, &mut point);
                let view = (*pin).view(window);
                let text = (*pin).text.as_ref().unwrap();
                // Shift can move even a pin filled edge to edge with text.
                if text.selecting || (GetKeyState(i32::from(VK_SHIFT)) >= 0 && text.over_text(view, point)) {
                    return HTCLIENT as LRESULT;
                }
            }
            return HTCAPTION as LRESULT;
        }
        WM_SETCURSOR if !pin.is_null() && (lparam & 0xffff) as u32 == HTCLIENT => {
            let mut point = POINT::default();
            GetCursorPos(&mut point);
            ScreenToClient(window, &mut point);
            let view = (*pin).view(window);
            let over_code = (*pin).text.as_ref().is_some_and(|text| text.code_at(view, point).is_some());
            let cursor = if over_code || (*pin).over_pushpin(point) || (*pin).over_toggle(window, point) {
                IDC_HAND
            } else {
                IDC_IBEAM
            };
            SetCursor(LoadCursorW(null_mut(), cursor));
            return 1;
        }
        WM_MOUSEMOVE if !pin.is_null() => {
            let point = mouse_point(lparam);
            track_leave(window, true);
            set_hover(window, &mut *pin, true);
            update_corner(window, &mut *pin, Some(point));
            let view = (*pin).view(window);
            if let Some(text) = &mut (*pin).text {
                let code = if text.selecting { None } else { text.code_at(view, point) };
                if std::mem::replace(&mut text.hovered_code, code) != code {
                    invalidate(window);
                }
            }
            let view = (*pin).view(window);
            if let Some(text) = &mut (*pin).text {
                if text.selecting && text.extend(view, point) {
                    (*pin).dragged = true;
                    invalidate(window);
                }
            }
        }
        WM_NCMOUSEMOVE if !pin.is_null() => {
            track_leave(window, false);
            set_hover(window, &mut *pin, true);
            let mut point = mouse_point(lparam);
            ScreenToClient(window, &mut point);
            update_corner(window, &mut *pin, Some(point));
        }
        WM_MOUSELEAVE | WM_NCMOUSELEAVE if !pin.is_null() => {
            // Moving between the frame and the text also "leaves"; only the
            // real exit counts. Pins overlap, so ask what is under the
            // pointer instead of whether it is inside this pin's bounds.
            let mut point = POINT::default();
            GetCursorPos(&mut point);
            if WindowFromPoint(point) != window {
                set_hover(window, &mut *pin, false);
                update_corner(window, &mut *pin, None);
                if let Some(text) = &mut (*pin).text {
                    if text.hovered_code.take().is_some() {
                        invalidate(window);
                    }
                }
            }
        }
        WM_NCLBUTTONDOWN if !pin.is_null() && wparam == HTCAPTION as usize => {
            // A click off the text clears the text selection.
            if (*pin).text.as_mut().is_some_and(TextLayer::clear) {
                invalidate(window);
            }
            if ctrl_down() {
                toggle_selected(window, &mut *pin);
                SetForegroundWindow(window);
                return 0;
            }
            // Like a file list: pressing an unselected pin selects only it;
            // pressing a selected one keeps the selection so a drag moves
            // them all, and a click without dragging then keeps only it.
            let selected = (*pin).selected;
            if !selected {
                select_only(window);
            }
            let mut before = RECT::default();
            GetWindowRect(window, &mut before);
            // Returns when the button is released, after any move.
            let result = DefWindowProcW(window, message, wparam, lparam);
            let mut after = RECT::default();
            GetWindowRect(window, &mut after);
            if selected && IsWindow(window) != 0 && before.left == after.left && before.top == after.top {
                select_only(window);
            }
            return result;
        }
        WM_LBUTTONDOWN if !pin.is_null() && (*pin).over_pushpin(mouse_point(lparam)) => {
            // The pushpin presses the pin down above the others, or lifts it.
            (*pin).above = !(*pin).above;
            raise_above_pins();
            invalidate(window);
        }
        WM_LBUTTONDOWN if !pin.is_null() && ctrl_down() => {
            toggle_selected(window, &mut *pin);
        }
        WM_MOVING if !pin.is_null() && (*pin).selected => {
            drag_selection(window, *(lparam as *const RECT));
            return DefWindowProcW(window, message, wparam, lparam);
        }
        WM_LBUTTONDOWN if !pin.is_null() && (*pin).over_toggle(window, mouse_point(lparam)) => {
            (*pin).show_original = !(*pin).show_original;
            invalidate(window);
        }
        WM_LBUTTONDOWN if !pin.is_null() && is_triple_click(&mut *pin, mouse_point(lparam)) => {
            let view = (*pin).view(window);
            if let Some(text) = &mut (*pin).text {
                text.select_line(view, mouse_point(lparam));
                invalidate(window);
            }
        }
        WM_LBUTTONDOWN if !pin.is_null() => {
            // A plain click on the text selects only this pin.
            select_only(window);
            let point = mouse_point(lparam);
            let view = (*pin).view(window);
            let code = (*pin).text.as_ref().and_then(|text| text.code_at(view, point));
            if let Some(index) = code {
                use_code(window, &mut *pin, index);
            } else {
                let view = (*pin).view(window);
                if let Some(text) = &mut (*pin).text {
                    text.begin(view, point);
                    (*pin).dragged = false;
                    SetCapture(window);
                    invalidate(window);
                }
            }
        }
        WM_LBUTTONUP if !pin.is_null() => {
            if let Some(text) = &mut (*pin).text {
                if text.selecting {
                    text.selecting = false;
                    // A click without dragging clears the selection.
                    if !(*pin).dragged {
                        text.clear();
                    }
                    ReleaseCapture();
                    invalidate(window);
                }
            }
        }
        WM_LBUTTONDBLCLK if !pin.is_null() && ctrl_down() => {
            toggle_selected(window, &mut *pin);
        }
        WM_LBUTTONDBLCLK if !pin.is_null() => {
            // Like a terminal: double-click picks the word, a third click the line.
            (*pin).double_click = Some((GetMessageTime() as u32, mouse_point(lparam)));
            let view = (*pin).view(window);
            if let Some(text) = &mut (*pin).text {
                text.select_word(view, mouse_point(lparam));
                invalidate(window);
            }
        }
        WM_CAPTURECHANGED if !pin.is_null() => {
            if let Some(text) = &mut (*pin).text {
                text.selecting = false;
            }
        }
        OCR_DONE if !pin.is_null() => {
            let result = *Box::from_raw(lparam as *mut Recognized);
            let translating = (*pin).translate.is_some();
            (*pin).read_from_element = wparam != 0 && result.is_ok();
            match result {
                Ok((lines, codes)) => {
                    let message = recognized_message(lines.len(), &codes);
                    if let Some(text) = &mut (*pin).text {
                        text.status = Status::Ready(lines);
                        text.codes = codes;
                    }
                    if translating {
                        // The panel reports progress; Ctrl+C copies the translation.
                        start_translation(window, &mut *pin);
                    } else if wparam != 0 {
                        // Text from the program is there at once; no note over the picture.
                        invalidate(window);
                    } else {
                        toast(window, &mut *pin, message);
                    }
                }
                Err(error) => {
                    if let Some(text) = &mut (*pin).text {
                        text.status = Status::Failed;
                    }
                    invalidate(window);
                    match &mut (*pin).translate {
                        // The popup shows the whole error with a retry button.
                        Some(pane) => {
                            pane.phase = Phase::Failed(error);
                            refresh_popup(window, &*pin);
                        }
                        None => show_error(window, &error),
                    }
                }
            }
        }
        TRANSLATE_DONE if !pin.is_null() => {
            let outcome = *Box::from_raw(lparam as *mut Outcome);
            if let Some(pane) = &mut (*pin).translate {
                let to = match pane.phase {
                    Phase::Translating { to, .. } if pane.request == wparam as u32 => to,
                    // A newer request replaced this one.
                    _ => return 0,
                };
                pane.scroll = 0;
                if let Outcome::Done(text) = &outcome {
                    let lines = (*pin).text.as_ref().map_or(&[][..], TextLayer::lines);
                    let overlay = (*pin)
                        .source
                        .as_ref()
                        .and_then(|source| crate::translate_overlay::render(source, lines, text).ok())
                        .and_then(|image| image.into_surface().ok());
                    (*pin).translated = overlay.map(|(surface, _, _)| surface);
                    (*pin).show_original = false;
                    invalidate(window);
                }
                let pane = (*pin).translate.as_mut().unwrap();
                pane.phase = match outcome {
                    Outcome::Done(text) => Phase::Done { text, to },
                    Outcome::Unconfigured => Phase::Unconfigured,
                    Outcome::Failed(error) => Phase::Failed(error),
                };
                refresh_popup(window, &*pin);
            }
        }
        SEARCH_DONE => {
            let outcome = crate::image_search::Outcome::from_message(lparam);
            let (opened, failure) = outcome.open();
            if let Some(message) = failure {
                show_error(window, &message);
            } else if !pin.is_null() && opened > 0 {
                toast(window, &mut *pin, "已在浏览器打开识图结果".into());
            }
        }
        RETRANSLATE if !pin.is_null() => {
            let waiting = (*pin)
                .translate
                .as_ref()
                .is_some_and(|pane| matches!(pane.phase, Phase::Unconfigured | Phase::Failed(_)));
            let recognized = (*pin).text.as_ref().is_some_and(|text| matches!(text.status, Status::Ready(_)));
            if waiting && recognized {
                start_translation(window, &mut *pin);
            }
        }
        WM_TIMER if !pin.is_null() && wparam == SHIMMER_TIMER => {
            if !(*pin).translate.as_ref().is_some_and(TranslatePane::busy) {
                KillTimer(window, SHIMMER_TIMER);
            }
            if !(*pin).popup.is_null() {
                InvalidateRect((*pin).popup, null(), 0);
            }
        }
        WM_TIMER if !pin.is_null() && wparam == TOAST_TIMER => {
            KillTimer(window, TOAST_TIMER);
            if let Some(text) = &mut (*pin).text {
                text.toast = None;
            }
            invalidate(window);
        }
        WM_WINDOWPOSCHANGED if !pin.is_null() => {
            if !(*pin).popup.is_null() {
                place_popup(window, &*pin);
            }
            // Another pin came to the front: the ones kept above go back over it.
            let flags = (*(lparam as *const WINDOWPOS)).flags;
            if flags & SWP_NOZORDER == 0 && !(*pin).above {
                raise_above_pins();
            }
            return DefWindowProcW(window, message, wparam, lparam);
        }
        WM_ERASEBKGND => return 1,
        // Clicking another window clears the text selection too.
        WM_ACTIVATE if !pin.is_null() && (wparam & 0xffff) as u32 == WA_INACTIVE => {
            if (*pin).text.as_mut().is_some_and(TextLayer::clear) {
                invalidate(window);
            }
            return DefWindowProcW(window, message, wparam, lparam);
        }
        WM_NCDESTROY if !pin.is_null() => {
            SetWindowLongPtrW(window, GWLP_USERDATA, 0);
            remember_closed(window, &*pin);
            drop(Box::from_raw(pin));
            return DefWindowProcW(window, message, wparam, lparam);
        }
        WM_NCRBUTTONUP | WM_RBUTTONUP if !pin.is_null() => context_menu(window, &mut *pin),
        // With Ctrl held, the second click of a double-click toggles the
        // selection again instead of closing the pin.
        WM_NCLBUTTONDBLCLK if !pin.is_null() && ctrl_down() => {
            toggle_selected(window, &mut *pin);
        }
        WM_NCLBUTTONDBLCLK => {
            DestroyWindow(window);
        }
        WM_KEYDOWN if wparam == VK_ESCAPE as usize => {
            let cleared = !pin.is_null() && (*pin).text.as_mut().is_some_and(TextLayer::clear);
            if cleared {
                invalidate(window);
            } else {
                // Esc on a selected pin closes the whole selection.
                for (other, _) in targets(window) {
                    DestroyWindow(other);
                }
                if IsWindow(window) != 0 {
                    DestroyWindow(window);
                }
            }
        }
        WM_KEYDOWN if !pin.is_null() && GetKeyState(i32::from(VK_CONTROL)) < 0 => {
            match wparam as u8 {
                b'C' => {
                    // Without a selection, a translate pin copies its translation.
                    let selected = (*pin).text.as_ref().is_some_and(TextLayer::has_selection);
                    let translated = (*pin).translate.as_ref().and_then(TranslatePane::translation).is_some();
                    if translated && !selected {
                        copy_translation(window, &mut *pin);
                    } else if (*pin).text.is_none() {
                        copy_image(window, &mut *pin);
                    } else {
                        copy(window, &mut *pin);
                    }
                }
                b'A' => {
                    if let Some(text) = &mut (*pin).text {
                        text.select_all();
                        invalidate(window);
                    }
                }
                _ => {}
            }
        }
        WM_MOUSEWHEEL if !pin.is_null() => {
            let delta = i32::from((wparam >> 16) as i16);
            // Wheel messages follow focus; the popup scrolls when the cursor is on it.
            if !(*pin).popup.is_null() && WindowFromPoint(mouse_point(lparam)) == (*pin).popup {
                return SendMessageW((*pin).popup, message, wparam, lparam);
            }
            // A selected pin zooms or fades the whole selection with it.
            let targets = targets(window);
            if wparam & 8 != 0 {
                let pending = (*pin).opacity_wheel_remainder + delta;
                (*pin).opacity_wheel_remainder = pending % WHEEL_NOTCH;
                let notches = pending / WHEEL_NOTCH;
                if notches == 0 {
                    return 0;
                }
                for (other, other_pin) in targets {
                    change_opacity(other, &mut *other_pin, notches);
                }
            } else {
                let factor = 1.15_f64.powf(f64::from(delta) / f64::from(WHEEL_NOTCH));
                for (other, other_pin) in targets {
                    zoom_by(other, &mut *other_pin, factor);
                }
            }
        }
        WM_TIMER if !pin.is_null() && wparam == BADGE_TIMER => {
            KillTimer(window, BADGE_TIMER);
            (*pin).badge = None;
            invalidate(window);
        }
        WM_PAINT if !pin.is_null() => {
            let mut paint = PAINTSTRUCT::default();
            BeginPaint(window, &mut paint);
            EndPaint(window, &paint);
            invalidate(window);
        }
        _ => return DefWindowProcW(window, message, wparam, lparam),
    }
    0
}

/// Draws the pin's whole client area into `dc`: glow, image, text layer,
/// buttons, pushpin and badge.
unsafe fn paint_pin(window: HWND, pin: &Pin, dc: HDC, client: RECT) {
    // The shadow and the selection ring are added with alpha in `compose`.
    ui::fill(dc, client, 0);
    let bounds = pin.image_rect();
    SetStretchBltMode(dc, HALFTONE);
    SetBrushOrgEx(dc, 0, 0, null_mut());
    StretchBlt(
        dc,
        bounds.left,
        bounds.top,
        bounds.right - bounds.left,
        bounds.bottom - bounds.top,
        match &pin.translated {
            Some(translated) if !pin.show_original => translated.dc,
            _ => pin.surface.dc,
        },
        0,
        0,
        pin.width,
        pin.height,
        SRCCOPY,
    );
    if let Some(text) = pin.text.as_ref().filter(|_| !pin.showing_translation()) {
        text.paint(dc, pin.view(window), bounds, &pin.fonts);
    }
    if let Some(button) = pin.toggle_button(dc) {
        let palette = theme::palette();
        let label = if pin.show_original { TOGGLE_TRANSLATION } else { TOGGLE_ORIGINAL };
        ui::button(dc, button, label, pin.fonts.small, palette, false, palette.card, 7.0 * pin.scale);
    }

    if let Some(badge) = pin.badge {
        paint_badge(dc, bounds, pin, badge);
    }
}

/// The translation popup. Its state lives in the owning pin; keys go to the
/// pin, which keeps the focus.
unsafe extern "system" fn popup_proc(popup: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let owner = GetWindow(popup, GW_OWNER);
    let pin = if owner.is_null() {
        null_mut()
    } else {
        GetWindowLongPtrW(owner, GWLP_USERDATA) as *mut Pin
    };
    if pin.is_null() {
        return DefWindowProcW(popup, message, wparam, lparam);
    }
    let pin = &mut *pin;
    let set_hovered = |pin: &mut Pin, hit: Option<PaneTarget>| {
        if let Some(pane) = &mut pin.translate {
            if std::mem::replace(&mut pane.hovered, hit) != hit {
                InvalidateRect(popup, null(), 0);
            }
        }
    };
    match message {
        WM_ERASEBKGND => return 1,
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as LRESULT,
        WM_SETCURSOR if (lparam & 0xffff) as u32 == HTCLIENT => {
            let hovered = pin.translate.as_ref().and_then(|pane| pane.hovered);
            SetCursor(LoadCursorW(null_mut(), if hovered.is_some() { IDC_HAND } else { IDC_ARROW }));
            return 1;
        }
        WM_MOUSEMOVE => {
            track_leave(popup, true);
            let hit = pin.pane_hit(mouse_point(lparam));
            set_hovered(pin, hit);
        }
        WM_MOUSELEAVE => set_hovered(pin, None),
        WM_LBUTTONDOWN => {
            let hit = pin.pane_hit(mouse_point(lparam));
            if let Some(pane) = &mut pin.translate {
                pane.pressed = hit;
            }
            SetCapture(popup);
            InvalidateRect(popup, null(), 0);
        }
        WM_LBUTTONUP => {
            let pressed = pin.translate.as_mut().and_then(|pane| pane.pressed.take());
            ReleaseCapture();
            InvalidateRect(popup, null(), 0);
            if let Some(pressed) = pressed.filter(|&pressed| pin.pane_hit(mouse_point(lparam)) == Some(pressed)) {
                activate_pane(owner, pin, pressed);
            }
        }
        WM_CAPTURECHANGED => {
            if let Some(pane) = &mut pin.translate {
                pane.pressed = None;
            }
        }
        WM_MOUSEWHEEL => {
            let delta = i32::from((wparam >> 16) as i16);
            let Some(layout) = pin.pane_layout() else { return 0 };
            let dc = GetDC(popup);
            let step = -delta * pin.s(WHEEL_SCROLL) / WHEEL_NOTCH;
            let fonts = &pin.fonts;
            let moved = pin
                .translate
                .as_mut()
                .is_some_and(|pane| pane.scroll_by(&layout, dc, fonts, step));
            ReleaseDC(popup, dc);
            if moved {
                InvalidateRect(popup, null(), 0);
            }
        }
        WM_KEYDOWN | WM_KEYUP => return SendMessageW(owner, message, wparam, lparam),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let target = BeginPaint(popup, &mut paint);
            let mut client = RECT::default();
            GetClientRect(popup, &mut client);
            if let (Ok(buffer), Some(pane), Some(layout)) = (
                Surface::new(target, client.right, client.bottom),
                pin.translate.as_ref(),
                pin.pane_layout(),
            ) {
                pane.paint(buffer.dc, &layout, &pin.fonts, now_ms());
                if let Some(graphics) = crate::gdiplus::Graphics::new(buffer.dc) {
                    let palette = theme::palette();
                    graphics.stroke_round(ui::inset(ui::to_f(client), 0.5), 0.0, theme::argb(palette.card_border, 255), 1.0);
                }
                BitBlt(target, 0, 0, client.right, client.bottom, buffer.dc, 0, 0, SRCCOPY);
            }
            EndPaint(popup, &paint);
        }
        _ => return DefWindowProcW(popup, message, wparam, lparam),
    }
    0
}

/// The see-through room above a pin's glow, in pixels at `scale`.
fn pushpin_room(scale: f32) -> i32 {
    let s = |value: i32| (value as f32 * scale).round() as i32;
    (s(PUSHPIN + PUSHPIN_GAP) - GLOW).max(0)
}

/// The pushpin above the image's top-right corner while the pointer is near
/// it: pressed down (accent, filled) while the pin stays above the others,
/// raised (quiet, outlined) otherwise. Kept above, a quiet dot stays there
/// when the pointer is away. Composed onto the finished premultiplied pin,
/// so it keeps its own alpha outside the image.
unsafe fn paint_pushpin_layer(dc: HDC, pin: &Pin) {
    let Some(rect) = pin.pushpin_place() else { return };
    let shown = pin.hovering && pin.near_pushpin;
    if !shown && !pin.above {
        return;
    }
    let size = rect.right - rect.left;
    let palette = theme::palette();
    let down = pin.above;
    let drawn = crate::gdiplus::rasterize(size, |graphics| {
        let bounds = [0.0, 0.0, size as f32, size as f32];
        if !shown {
            let radius = 3.5 * pin.scale;
            let middle = size as f32 / 2.0;
            graphics.fill_round([middle - radius, middle - radius, middle + radius, middle + radius], radius, argb(palette.accent, 190));
        } else if down {
            graphics.fill_round(bounds, size as f32 / 2.0, argb(palette.accent, 245));
        } else {
            graphics.fill_round(bounds, size as f32 / 2.0, argb(palette.card, 235));
            graphics.stroke_round(ui::inset(bounds, 0.5), size as f32 / 2.0, argb(palette.key_border, 240), 1.0);
        }
    });
    let Some(Ok((layer, _, _))) = drawn.map(|image| image.into_surface()) else { return };
    if shown {
        let color = if down { 0x00ff_ffff } else { palette.secondary };
        icons::paint(layer.dc, ui::inflate(RECT { left: 0, top: 0, right: size, bottom: size }, -(size / 5)), Icon::Pin, color);
    }
    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
    AlphaBlend(dc, rect.left, rect.top, size, size, layer.dc, 0, 0, size, size, blend);
}

unsafe fn paint_badge(dc: HDC, image: RECT, pin: &Pin, badge: Badge) {
    const WIDTH: i32 = 110;
    const HEIGHT: i32 = 24;

    let width = image.right - image.left;
    if width < 44 || image.bottom - image.top < HEIGHT {
        return;
    }
    let (name, percent) = match badge {
        Badge::Zoom => ("大小", (pin.zoom * 100.0).round() as i32),
        Badge::Opacity => ("不透明度", pin.opacity),
        Badge::Note => {
            let label: Vec<u16> = pin.note.encode_utf16().chain([0]).collect();
            let wide = (pin.note.chars().count() as i32 * 14 + 24).min(width);
            let bounds = RECT { left: image.left, top: image.top, right: image.left + wide, bottom: image.top + HEIGHT };
            paint_size_badge(dc, bounds, label.as_ptr());
            return;
        }
    };
    let text = if width >= WIDTH {
        format!("{name} {percent}%")
    } else {
        format!("{percent}%")
    };
    let label: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let bounds = RECT {
        left: image.left,
        top: image.top,
        right: image.left + width.min(WIDTH),
        bottom: image.top + HEIGHT,
    };
    paint_size_badge(dc, bounds, label.as_ptr());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shadow_is_see_through_and_the_rings_thin() {
        let (width, height) = (40, 30);
        let image = RECT { left: GLOW, top: GLOW, right: width - GLOW, bottom: height - GLOW };
        let alpha = |edge: Edge, x: i32, y: i32| {
            let mut pixels = vec![0u8; (width * height * 4) as usize];
            compose(&mut pixels, width, height, image, edge, 0x00ff_8040);
            pixels[((y * width + x) * 4 + 3) as usize]
        };
        let middle = height / 2;
        assert_eq!(alpha(Edge::Plain, width / 2, middle), 255, "the image is opaque");
        // Plain: a faint shadow fading to nothing at the outer edge.
        let next_to = alpha(Edge::Plain, GLOW - 1, middle);
        assert!(next_to > 20 && next_to < 70, "{next_to}");
        assert_eq!(alpha(Edge::Plain, 0, middle), 0);
        // Hovered: a thin ring right at the edge, back to the shadow within a few pixels.
        assert!(alpha(Edge::Hovered, GLOW - 1, middle) > next_to + 60);
        assert!(alpha(Edge::Hovered, GLOW - 5, middle) < 40, "thin, not a halo");
        // Selected: a stronger thin ring, no halo either.
        assert!(alpha(Edge::Selected, GLOW - 1, middle) > alpha(Edge::Hovered, GLOW - 1, middle));
        assert!(alpha(Edge::Selected, GLOW - 5, middle) < 40, "thin, not a halo");
        // In the accent color (BGRA, premultiplied): blue, no red.
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        compose(&mut pixels, width, height, image, Edge::Selected, 0x00ff_8040);
        let ring = &pixels[((middle * width + GLOW - 1) * 4) as usize..][..4];
        assert!(ring[0] > ring[2], "{ring:?}");
        // Selected under the pointer: the same blue ring, and red reaching
        // further out than either ring.
        assert_eq!(alpha(Edge::SelectedHovered, GLOW - 1, middle), alpha(Edge::Selected, GLOW - 1, middle));
        assert!(alpha(Edge::SelectedHovered, GLOW - 4, middle) > alpha(Edge::Selected, GLOW - 4, middle) + 30);
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        compose(&mut pixels, width, height, image, Edge::SelectedHovered, 0x00ff_8040);
        let outer = &pixels[((middle * width + GLOW - 4) * 4) as usize..][..4];
        assert!(outer[2] > outer[0], "red outside: {outer:?}");
    }

    #[test]
    fn the_recognition_toast_counts_text_and_codes() {
        let qr = codes::Code { text: "x".into(), matrix: true, rect: [0.0; 4] };
        let bar = codes::Code { text: "y".into(), matrix: false, rect: [0.0; 4] };
        assert_eq!(recognized_message(0, &[]), "没有识别到文字");
        assert_eq!(recognized_message(3, &[]), "识别到 3 行文字，拖动选择，Ctrl+C 复制");
        assert_eq!(recognized_message(2, &[qr.clone()]), "识别到 2 行文字、1 个二维码，拖动选择，Ctrl+C 复制");
        assert_eq!(recognized_message(0, &[qr.clone(), qr, bar]), "识别到 2 个二维码、1 个条形码，单击复制内容");
    }

    #[test]
    fn pins_hide_and_show_by_group_and_can_leave_the_top() {
        unsafe {
            let _ = register(GetModuleHandleW(null()));
            close_all();
            HIDDEN_GROUPS.set(Vec::new());
            CURRENT_GROUP.set(1);
            let image = || Image { width: 40, height: 30, pixels: vec![128; 40 * 30 * 4] };
            open(image(), RECT { left: 10, top: 10, right: 50, bottom: 40 }, Mode::Plain, None).unwrap();
            CURRENT_GROUP.set(2);
            open(image(), RECT { left: 80, top: 10, right: 120, bottom: 40 }, Mode::Plain, None).unwrap();
            // The style bit: an SSH session's desktop counts as invisible itself.
            let shown = |window: HWND| i32::from(GetWindowLongW(window, GWL_STYLE) as u32 & WS_VISIBLE != 0);
            let all = pins();
            assert_eq!(all.len(), 2);
            assert_eq!(groups(), vec![(1, 1, true), (2, 1, true)]);
            let window_of = |group: u32| all.iter().find(|(_, pin)| (**pin).group == group).unwrap().0;
            // A process started hidden ignores its first ShowWindow; show once more.
            set_all_hidden(false);
            toggle_group(2);
            assert!(shown(window_of(1)) != 0);
            assert!(shown(window_of(2)) == 0, "group 2 is hidden");
            assert_eq!(groups()[1], (2, 1, false));
            set_all_hidden(true);
            assert!(shown(window_of(1)) == 0);
            set_all_hidden(false);
            assert!(shown(window_of(1)) != 0 && shown(window_of(2)) != 0);
            // A new pin in a hidden group shows that group again.
            toggle_group(2);
            open(image(), RECT { left: 150, top: 10, right: 190, bottom: 40 }, Mode::Plain, None).unwrap();
            assert!(shown(window_of(2)) != 0);

            let (window, pin) = all[0];
            assert!((*pin).text.is_none() && (*pin).source.is_none());
            let mut center = POINT { x: GLOW + 20, y: GLOW + (*pin).room() + 15 };
            ClientToScreen(window, &mut center);
            let point = (center.x as u16 as LPARAM) | ((center.y as LPARAM) << 16);
            let hit = || SendMessageW(window, WM_NCHITTEST, 0, point);
            assert_eq!(hit(), HTCAPTION as LRESULT, "a plain pin drags anywhere");
            let mut layer = TextLayer::new();
            layer.status = Status::Ready(vec![ocr::Line { words: vec![ocr::Word {
                text: "Test".into(), rect: [0.0, 0.0, 40.0, 30.0], spaced: false, carets: Vec::new(),
            }] }]);
            (*pin).text = Some(layer);
            // Change only this test thread's key state.
            use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardState, SetKeyboardState};
            let mut keys = [0u8; 256];
            assert_ne!(GetKeyboardState(keys.as_mut_ptr()), 0);
            let mut local = keys;
            local[VK_SHIFT as usize] = 0;
            SetKeyboardState(local.as_ptr());
            let select = hit();
            local[VK_SHIFT as usize] = 0x80;
            SetKeyboardState(local.as_ptr());
            let drag = hit();
            SetKeyboardState(keys.as_ptr());
            (*pin).text = None;
            assert_eq!(select, HTCLIENT as LRESULT, "a text pin selects on text");
            assert_eq!(drag, HTCAPTION as LRESULT, "Shift drags even on text");
            assert!(GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0, "pins stay above other windows");
            let copy = pin_image(&*pin).unwrap();
            assert_eq!((copy.width, copy.height), (40, 30));
            assert_eq!(copy.pixels[..3], [128, 128, 128]);

            // Ctrl+click picks pins; actions on a selected pin reach the whole selection.
            let current = pins();
            assert_eq!(current.len(), 3);
            let [(a, pa), (b, pb), (c, pc)] = [current[0], current[1], current[2]];
            assert_eq!([(*pa).selected, (*pb).selected, (*pc).selected].iter().filter(|&&on| on).count(), 1, "the newest pin is selected");
            for (window, pin) in &current {
                set_selected(*window, &mut **pin, false);
            }
            toggle_selected(a, &mut *pa);
            toggle_selected(b, &mut *pb);
            let mut picked: Vec<isize> = targets(a).iter().map(|(window, _)| *window as isize).collect();
            picked.sort();
            let mut expected = vec![a as isize, b as isize];
            expected.sort();
            assert_eq!(picked, expected);
            assert_eq!(targets(c).len(), 1, "a pin outside the selection acts alone");
            let rect = |window: HWND| {
                let mut bounds = RECT::default();
                GetWindowRect(window, &mut bounds);
                (bounds.left, bounds.top)
            };
            let (before_a, before_b, before_c) = (rect(a), rect(b), rect(c));
            drag_selection(a, RECT { left: before_a.0 + 30, top: before_a.1 + 20, right: 0, bottom: 0 });
            assert_eq!(rect(b), (before_b.0 + 30, before_b.1 + 20), "the selection moves together");
            assert_eq!(rect(c), before_c);
            SendMessageW(a, WM_MOUSEWHEEL, (WHEEL_NOTCH as usize) << 16, 0);
            assert!((*pa).zoom > 1.0 && (*pb).zoom > 1.0 && (*pc).zoom == 1.0, "the wheel zooms the selection");
            select_only(c);
            assert!(!(*pa).selected && !(*pb).selected && (*pc).selected, "a plain click selects only that pin");

            // Hidden on its own until the tray shows everything again.
            (*pc).hidden = true;
            apply_visibility();
            assert!(shown(c) == 0);
            set_all_hidden(false);
            assert!(shown(c) != 0);

            // Kept above the other pins even when another comes to the front.
            (*pa).above = true;
            raise_above_pins();
            SetWindowPos(b, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            let mut above = GetWindow(b, GW_HWNDPREV);
            while !above.is_null() && above != a {
                above = GetWindow(above, GW_HWNDPREV);
            }
            assert!(above == a, "the pin kept above stays over the raised one");
            // Closed pins come back where they were, as they were.
            let (window, pin) = pins()[0];
            (*pin).zoom = 1.5;
            (*pin).above = true;
            let group = (*pin).group;
            let mut before = RECT::default();
            GetWindowRect(window, &mut before);
            let count = pins().len();
            CLOSED.set(Vec::new());
            DestroyWindow(window);
            assert_eq!(pins().len(), count - 1);
            assert_eq!(closed_pins().len(), 1);
            assert!(closed_pins()[0].contains("40×30"), "{:?}", closed_pins());
            restore_closed(0).unwrap();
            assert!(closed_pins().is_empty());
            let (back, back_pin) = pins().into_iter().find(|&(_, pin)| (*pin).selected).unwrap();
            let mut after = RECT::default();
            GetWindowRect(back, &mut after);
            assert_eq!((after.left, after.top), (before.left, before.top));
            assert!((*back_pin).zoom == 1.5 && (*back_pin).above && (*back_pin).group == group);
            assert_eq!(pin_image(&*back_pin).unwrap().pixels[..3], [128, 128, 128]);
            close_all();
            assert!(pins().is_empty());
            assert_eq!(closed_pins().len(), count);
            restore_all_closed().unwrap();
            assert_eq!(pins().len(), count);

            // 提取文字 and 翻译 from the menu turn a plain pin into a text or translate pin.
            let (window, pin) = pins()[0];
            assert!((*pin).text.is_none());
            extract_text(window, &mut *pin);
            assert!((*pin).text.is_some() && (*pin).source.is_some());
            translate_pin(window, &mut *pin);
            assert!((*pin).translate.is_some() && !(*pin).popup.is_null());
            close_all();
            CLOSED.set(Vec::new());
            CURRENT_GROUP.set(1);
        }
    }

    /// Renders a selected pin kept above the others and a plain one to
    /// `%TEMP%\snapshot-preview`. Run with `<test binary> pinned::tests::preview --ignored`.
    #[test]
    #[ignore]
    fn preview() {
        unsafe {
            let _ = register(GetModuleHandleW(null()));
            close_all();
            let folder = std::env::temp_dir().join("snapshot-preview");
            std::fs::create_dir_all(&folder).unwrap();
            let image = || Image { width: 220, height: 120, pixels: [235, 225, 215, 0].repeat(220 * 120) };
            open(image(), RECT { left: 40, top: 40, right: 260, bottom: 160 }, Mode::Plain, None).unwrap();
            open(image(), RECT { left: 300, top: 40, right: 520, bottom: 160 }, Mode::Plain, None).unwrap();
            open(image(), RECT { left: 560, top: 40, right: 780, bottom: 160 }, Mode::Plain, None).unwrap();
            let all = pins();
            let (first, first_pin) = all[0];
            (*first_pin).above = true;
            select_only(first);
            // The second with the pointer over it: the raised pushpin and the hover glow.
            let (hovered, hovered_pin) = all[1];
            set_hover(hovered, &mut *hovered_pin, true);
            (*hovered_pin).near_pushpin = true;
            for (index, (window, _)) in pins().into_iter().enumerate() {
                let pin = GetWindowLongPtrW(window, GWLP_USERDATA) as *const Pin;
                let name = if window == first { "selected-pinned" } else if window == hovered { "hovered" } else { "plain" };
                let mut looks = vec![((*pin).edge(), name)];
                if window == first {
                    // The selected pin under the pointer as well.
                    looks.push((Edge::SelectedHovered, "selected-hovered"));
                }
                for (edge, name) in looks {
                    let mut bounds = RECT::default();
                    GetWindowRect(window, &mut bounds);
                    let (width, height) = (bounds.right - bounds.left, bounds.bottom - bounds.top);
                    let surface = Surface::new(null_mut(), width, height).unwrap();
                    paint_pin(window, &*pin, surface.dc, RECT { left: 0, top: 0, right: width, bottom: height });
                    GdiFlush();
                    compose(surface.bytes_mut(width, height), width, height, (*pin).image_rect(), edge, theme::palette().accent);
                    paint_pushpin_layer(surface.dc, &*pin);
                    GdiFlush();
                    let bounds = RECT { left: 0, top: 0, right: width, bottom: height };
                    let mut picture = crate::capture::Desktop { bounds, surface }.crop(bounds).unwrap();
                    // Over a mid-gray desktop, as the window would show.
                    for pixel in picture.pixels.chunks_exact_mut(4) {
                        let keep = 255 - u32::from(pixel[3]);
                        for channel in &mut pixel[..3] {
                            *channel = (u32::from(*channel) + 90 * keep / 255) as u8;
                        }
                        pixel[3] = 255;
                    }
                    picture.save_png(&folder.join(format!("pin-{index}-{name}.png"))).unwrap();
                }
            }
            close_all();
        }
    }

    /// A text pin over a QR code: recognition finds it and a click copies it.
    /// Run with `<test binary> pinned --ignored --nocapture`.
    #[test]
    #[ignore]
    fn clicking_a_qr_code_on_a_pin_copies_it() {
        use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
        unsafe {
            let _ = register(GetModuleHandleW(null()));
            let image = codes::tests::render(300, 300, &[(rxing::BarcodeFormat::QR_CODE, "https://example.com/扫码", 40, 40, 6)]);
            let bounds = RECT { left: 60, top: 60, right: 360, bottom: 360 };
            open(image, bounds, Mode::Text, None).unwrap();
            let window = FindWindowW(CLASS, null());
            let pin = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Pin;
            let start = std::time::Instant::now();
            let mut message = MSG::default();
            while matches!((*pin).text.as_ref().unwrap().status, Status::Recognizing) && start.elapsed().as_secs() < 10 {
                while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&message);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let text = (*pin).text.as_ref().unwrap();
            assert_eq!(text.codes.len(), 1, "found in {:?}", start.elapsed());
            println!("{:?}", text.toast);
            assert!(text.toast.as_deref().is_some_and(|toast| toast.contains("1 个二维码")));
            let view = (*pin).view(window);
            let rect = text.codes[0].rect;
            let center = POINT {
                x: view.origin.x + ((rect[0] + rect[2]) / 2.0) as i32,
                y: view.origin.y + ((rect[1] + rect[3]) / 2.0) as i32,
            };
            assert!(text.over_text(view, center), "codes take clicks instead of dragging the pin");
            SendMessageW(window, WM_LBUTTONDOWN, 1, (center.x as u16 as isize) | ((center.y as isize) << 16));
            SendMessageW(window, WM_LBUTTONUP, 0, (center.x as u16 as isize) | ((center.y as isize) << 16));
            assert!(OpenClipboard(null_mut()) != 0);
            let handle = GetClipboardData(13);
            let data = windows_sys::Win32::System::Memory::GlobalLock(handle) as *const u16;
            let mut length = 0;
            while *data.add(length) != 0 {
                length += 1;
            }
            let copied = String::from_utf16_lossy(std::slice::from_raw_parts(data, length));
            windows_sys::Win32::System::Memory::GlobalUnlock(handle);
            CloseClipboard();
            assert_eq!(copied, "https://example.com/扫码");
            assert_eq!((*pin).text.as_ref().unwrap().toast.as_deref(), Some("已复制二维码内容"));
            DestroyWindow(window);
        }
    }

    /// Opens a text pin and pumps messages until background recognition lands.
    /// Run with `<test binary> pinned --ignored`.
    #[test]
    #[ignore]
    fn text_pin_becomes_selectable_after_recognition() {
        unsafe {
            let _ = register(GetModuleHandleW(null()));
            let image = crate::ocr::tests::sample("识别文字 Snapshot 保存到 C:\\Users\\Demo\\Pictures", 18, true);
            let bounds = RECT { left: 100, top: 100, right: 100 + image.width, bottom: 100 + image.height };
            open(image, bounds, Mode::Text, None).unwrap();
            let window = FindWindowW(CLASS, null());
            assert!(!window.is_null());
            let pin = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Pin;
            let ready = || matches!((*pin).text.as_ref().unwrap().status, Status::Ready(_));
            assert!(!ready(), "recognition runs in the background");
            let start = std::time::Instant::now();
            let mut message = MSG::default();
            while !ready() && start.elapsed().as_secs() < 10 {
                while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let text = (*pin).text.as_mut().unwrap();
            assert!(ready(), "recognized within 10 s");
            println!("{:?} in {:?}", text.copy_text(), start.elapsed());
            assert!(text.copy_text().contains("Pictures"));
            assert!(text.toast.as_deref().is_some_and(|toast| toast.contains("1 行")));
            // Text is a selection target; the margin around it still drags the pin.
            let view = (*pin).view(window);
            let word = text.lines()[0].words[0].rect;
            let on_word = POINT {
                x: view.origin.x + ((word[0] + word[2]) / 2.0) as i32,
                y: view.origin.y + ((word[1] + word[3]) / 2.0) as i32,
            };
            assert!(text.over_text(view, on_word));
            assert!(!text.over_text(view, POINT { x: view.origin.x + 2, y: view.origin.y + 2 }));
            text.select_all();
            SendMessageW(window, WM_KEYDOWN, VK_ESCAPE as usize, 0);
            assert!(IsWindow(window) != 0, "Esc first clears the selection");
            assert!(!(*pin).text.as_ref().unwrap().has_selection());
            SendMessageW(window, WM_KEYDOWN, VK_ESCAPE as usize, 0);
            assert!(IsWindow(window) == 0, "then closes the pin");
        }
    }

    /// Opens a translate pin and checks the popup sits beside it and follows
    /// it. Run with `<test binary> pinned --ignored --nocapture`.
    #[test]
    #[ignore]
    fn translate_pin_keeps_its_popup_beside_it() {
        unsafe {
            let _ = register(GetModuleHandleW(null()));
            let image = crate::ocr::tests::sample("Save the file to your desktop", 18, true);
            let bounds = RECT { left: 20, top: 150, right: 20 + image.width, bottom: 150 + image.height };
            open(image, bounds, Mode::Translate, None).unwrap();
            let window = FindWindowW(CLASS, null());
            let pin = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Pin;
            let popup = (*pin).popup;
            assert!(!popup.is_null());
            assert_eq!(GetWindow(popup, GW_OWNER), window, "the pin owns its popup");
            let rects = || {
                let (mut a, mut b) = (RECT::default(), RECT::default());
                GetWindowRect(window, &mut a);
                GetWindowRect(popup, &mut b);
                (a, b)
            };
            let (pin_rect, popup_rect) = rects();
            let room = (*pin).room();
            assert_eq!((pin_rect.left, pin_rect.top), (bounds.left - GLOW, bounds.top - GLOW - room), "the pin stays on the capture");
            assert_eq!(popup_rect.left, pin_rect.right + (*pin).s(POPUP_GAP));
            assert_eq!(popup_rect.top, pin_rect.top + room, "level with the image");
            assert_eq!(popup_rect.right - popup_rect.left, (*pin).s(pin_translate::WIDTH));
            SetWindowPos(window, null_mut(), 40, 260, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            let (pin_rect, popup_rect) = rects();
            assert_eq!((popup_rect.left, popup_rect.top), (pin_rect.right + (*pin).s(POPUP_GAP), pin_rect.top + room), "follows the pin");
            let start = std::time::Instant::now();
            let mut message = MSG::default();
            while (*pin).translate.as_ref().unwrap().busy() && start.elapsed().as_secs() < 30 {
                while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&message);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let (_, popup_rect) = rects();
            let phase = match &(*pin).translate.as_ref().unwrap().phase {
                Phase::Unconfigured => "unconfigured".to_string(),
                Phase::Done { text, .. } => format!("done: {text}"),
                Phase::Failed(error) => format!("failed: {error}"),
                _ => "busy".into(),
            };
            println!("{phase}; popup {}x{}", popup_rect.right - popup_rect.left, popup_rect.bottom - popup_rect.top);
            assert_ne!(phase, "busy");
            // Near the right edge of the screen it flips to the left.
            let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            GetMonitorInfoW(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST), &mut monitor);
            let (pin_rect, _) = rects();
            let width = pin_rect.right - pin_rect.left;
            SetWindowPos(window, null_mut(), monitor.rcWork.right - width, 260, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            let (pin_rect, popup_rect) = rects();
            if pin_rect.left - (*pin).s(POPUP_GAP + pin_translate::WIDTH) >= monitor.rcWork.left {
                assert_eq!(popup_rect.right, pin_rect.left - (*pin).s(POPUP_GAP), "flips to the left");
            }
            DestroyWindow(window);
            assert_eq!(IsWindow(popup), 0, "closing the pin closes the popup");
        }
    }

}
