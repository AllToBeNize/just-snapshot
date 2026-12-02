use std::{
    cell::OnceCell,
    collections::HashSet,
    ptr::{null, null_mut},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::Interface,
    Win32::{
        Foundation::HWND as AutomationHwnd,
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, IDispatch, CLSCTX_INPROC_SERVER,
                COINIT_MULTITHREADED,
            },
            Variant::{VARIANT, VT_DISPATCH, VT_I4},
        },
        UI::Accessibility::{
            AccessibleObjectFromWindow, CUIAutomation8, IAccessible, IUIAutomation, IUIAutomation2,
            IUIAutomationCacheRequest, IUIAutomationCondition, TreeScope_Children,
            GetRoleTextW, UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
            UIA_IsOffscreenPropertyId, UIA_LocalizedControlTypePropertyId, UIA_NamePropertyId,
            UIA_TextControlTypeId,
        },
    },
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT},
        Graphics::{
            Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS},
            Gdi::{EnumDisplayMonitors, ScreenToClient, HDC, HMONITOR},
        },
        UI::{
            Controls::{STATE_SYSTEM_INVISIBLE, STATE_SYSTEM_OFFSCREEN},
            WindowsAndMessaging::*,
        },
    },
};

use crate::selection_geometry::{contains, intersect};

pub const ELEMENT_READY: u32 = WM_APP + 2;

#[derive(Clone, Copy)]
pub struct WindowTarget {
    pub id: usize,
    pub rect: RECT,
}

pub unsafe fn windows_at_capture() -> Vec<WindowTarget> {
    let mut windows = Vec::new();
    EnumWindows(
        Some(collect_window),
        (&mut windows as *mut Vec<WindowTarget>) as LPARAM,
    );
    windows
}

unsafe extern "system" fn collect_window(window: HWND, context: LPARAM) -> i32 {
    if IsWindowVisible(window) == 0
        || IsIconic(window) != 0
        || GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT != 0
    {
        return 1;
    }
    let windows = &mut *(context as *mut Vec<WindowTarget>);
    let mut class = [0u16; 32];
    let length = GetClassNameW(window, class.as_mut_ptr(), class.len() as i32) as usize;
    if window == GetShellWindow()
        || ["WorkerW", "Progman"]
            .iter()
            .any(|name| class[..length].iter().copied().eq(name.encode_utf16()))
    {
        // The desktop spans every monitor. The window hosting the icons becomes
        // one target per monitor, so hovering the desktop selects the screen
        // under the pointer and the element probe can still find icons.
        let hosts_icons =
            !FindWindowExW(window, null_mut(), w!("SHELLDLL_DefView"), null()).is_null();
        if hosts_icons {
            windows.extend(monitors().into_iter().map(|rect| WindowTarget {
                id: window as usize,
                rect,
            }));
        }
        return 1;
    }
    let mut cloaked = 0u32;
    DwmGetWindowAttribute(
        window,
        DWMWA_CLOAKED as u32,
        (&mut cloaked as *mut u32).cast(),
        size_of::<u32>() as u32,
    );
    if cloaked != 0 {
        return 1;
    }

    let mut rect = RECT::default();
    let status = DwmGetWindowAttribute(
        window,
        DWMWA_EXTENDED_FRAME_BOUNDS as u32,
        (&mut rect as *mut RECT).cast(),
        size_of::<RECT>() as u32,
    );
    if status >= 0 || GetWindowRect(window, &mut rect) != 0 {
        windows.push(WindowTarget {
            id: window as usize,
            rect,
        });
    }
    1
}

/// The screen bounds of the foreground window, without its invisible
/// resize borders and clipped to its monitor when maximized. `None` for the
/// desktop, the taskbar and hidden or minimized windows.
pub unsafe fn active_window() -> Option<RECT> {
    let window = GetAncestor(GetForegroundWindow(), GA_ROOT);
    if window.is_null() || IsWindowVisible(window) == 0 || IsIconic(window) != 0 {
        return None;
    }
    let mut class = [0u16; 32];
    let length = GetClassNameW(window, class.as_mut_ptr(), class.len() as i32) as usize;
    let shell = ["WorkerW", "Progman", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"]
        .iter()
        .any(|name| class[..length].iter().copied().eq(name.encode_utf16()));
    if shell || window == GetShellWindow() {
        return None;
    }
    let mut rect = RECT::default();
    let status = DwmGetWindowAttribute(
        window,
        DWMWA_EXTENDED_FRAME_BOUNDS as u32,
        (&mut rect as *mut RECT).cast(),
        size_of::<RECT>() as u32,
    );
    if status < 0 && GetWindowRect(window, &mut rect) == 0 {
        return None;
    }
    // A maximized window hangs a few pixels over the screen edges.
    let screen = monitors().into_iter().find_map(|monitor| intersect(rect, monitor).filter(|_| contains(monitor, POINT {
        x: rect.left + (rect.right - rect.left) / 2,
        y: rect.top + (rect.bottom - rect.top) / 2,
    })));
    screen.or_else(|| intersect(rect, rect))
}

/// One thing the selection can snap to under the pointer: a control, a
/// child window, the window, the screen.
#[derive(Clone, Default)]
pub struct Layer {
    pub rect: RECT,
    /// 「按钮「保存」」, 「文档」: what it is and what it is called, for the size badge.
    pub name: String,
}

impl Layer {
    pub fn new(rect: RECT, kind: &str, name: &str) -> Self {
        Self { rect, name: layer_name(kind, name) }
    }
}

/// 「类型「名称」」, the name cut short and on one line.
pub fn layer_name(kind: &str, name: &str) -> String {
    const LONGEST: usize = 18;
    let kind = kind.trim();
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let name = if name.chars().count() > LONGEST {
        format!("{}…", name.chars().take(LONGEST).collect::<String>())
    } else {
        name
    };
    match (kind.is_empty(), name.is_empty()) {
        (_, true) => kind.to_string(),
        (true, false) => format!("「{name}」"),
        (false, false) => format!("{kind}「{name}」"),
    }
}

pub fn same_rect(a: RECT, b: RECT) -> bool {
    (a.left - b.left).abs() <= 3 && (a.top - b.top).abs() <= 3 && (a.right - b.right).abs() <= 3 && (a.bottom - b.bottom).abs() <= 3
}

/// Layers under one point as distinct ones, smallest first: near duplicates
/// (every edge within 3 px) count once, under the first name found.
pub fn layers(mut found: Vec<Layer>, point: POINT) -> Vec<Layer> {
    found.retain(|layer| layer.rect.left < layer.rect.right && layer.rect.top < layer.rect.bottom && contains(layer.rect, point));
    found.sort_by_key(|layer| area(layer.rect));
    let mut distinct: Vec<Layer> = Vec::new();
    for layer in found {
        match distinct.iter_mut().find(|other| same_rect(other.rect, layer.rect)) {
            Some(other) if other.name.is_empty() => other.name = layer.name,
            Some(_) => {}
            None => distinct.push(layer),
        }
    }
    distinct
}

/// A window's title, for naming its layer.
pub unsafe fn window_title(window: HWND) -> String {
    let mut text = [0u16; 128];
    let length = GetWindowTextW(window, text.as_mut_ptr(), text.len() as i32).max(0) as usize;
    String::from_utf16_lossy(&text[..length])
}

/// Every monitor's rectangle in screen coordinates.
pub unsafe fn monitors() -> Vec<RECT> {
    unsafe extern "system" fn collect(_: HMONITOR, _: HDC, rect: *mut RECT, context: LPARAM) -> i32 {
        (*(context as *mut Vec<RECT>)).push(*rect);
        1
    }
    let mut rects = Vec::new();
    EnumDisplayMonitors(
        null_mut(),
        null(),
        Some(collect),
        (&mut rects as *mut Vec<RECT>) as LPARAM,
    );
    rects
}

#[derive(Clone, Copy)]
pub struct Request {
    pub window: WindowTarget,
    pub point: POINT,
}

pub struct ElementMatch {
    pub request: Request,
    pub region: Option<ElementRegion>,
    /// Every element and child window found under the point on the way
    /// down, in screen coordinates: the layers the side buttons step through.
    pub layers: Vec<Layer>,
}

#[derive(Clone, Copy)]
pub struct ElementRegion {
    pub rect: RECT,
    pub weak: bool,
}

pub struct ElementProbe {
    pending: Arc<Mutex<Option<Request>>>,
    wake: mpsc::SyncSender<()>,
    results: mpsc::Receiver<ElementMatch>,
}

impl ElementProbe {
    pub fn start(overlay: HWND) -> Option<Self> {
        let overlay = overlay as usize;
        let pending = Arc::new(Mutex::new(None::<Request>));
        let inbox = Arc::clone(&pending);
        let (wake, events) = mpsc::sync_channel(1);
        let (publish, results) = mpsc::channel();
        thread::Builder::new()
            .name("snapshot-elements".into())
            .spawn(move || unsafe {
                if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                    return;
                }
                {
                    let automation = OnceCell::new();
                    let mut seen = HashSet::new();
                    let mut retry = None;
                    loop {
                        let request = match retry.take() {
                            Some(request) => {
                                match events.recv_timeout(Duration::from_millis(160)) {
                                    Ok(()) => inbox.lock().unwrap().take(),
                                    Err(mpsc::RecvTimeoutError::Timeout) => Some(request),
                                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                }
                            }
                            None if events.recv().is_ok() => inbox.lock().unwrap().take(),
                            None => break,
                        };
                        let Some(request) = request else {
                            continue;
                        };
                        let (region, layers) = find_element(request, &automation);
                        // Browsers can expose their web accessibility tree after the first query.
                        if seen.insert(request.window.id) && region.is_none_or(|region| region.weak)
                        {
                            retry = Some(request);
                        }
                        if publish.send(ElementMatch { request, region, layers }).is_err() {
                            break;
                        }
                        PostMessageW(overlay as HWND, ELEMENT_READY, 0, 0);
                    }
                }
                CoUninitialize();
            })
            .ok()?;
        Some(Self {
            pending,
            wake,
            results,
        })
    }

    pub fn request(&self, request: Request) {
        *self.pending.lock().unwrap() = Some(request);
        let _ = self.wake.try_send(());
    }

    pub fn latest(&self) -> Option<ElementMatch> {
        self.results.try_iter().last()
    }
}

unsafe fn find_element(
    request: Request,
    automation: &OnceCell<Option<Automation>>,
) -> (Option<ElementRegion>, Vec<Layer>) {
    let mut layers = Vec::new();
    let region = find_element_into(request, automation, &mut layers);
    (region, layers)
}

unsafe fn find_element_into(
    request: Request,
    automation: &OnceCell<Option<Automation>>,
    layers: &mut Vec<Layer>,
) -> Option<ElementRegion> {
    let window = request.window.id as HWND;
    if IsHungAppWindow(window) != 0 {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(100);
    let child = child_at(request, layers);
    let mut hit =
        child.and_then(|(handle, bounds)| msaa_at(handle, bounds, request.point, deadline, layers));
    if hit.is_none_or(|rect| area(rect) * 10 >= area(request.window.rect) * 9)
        && Instant::now() < deadline
    {
        hit = msaa_at(window, request.window.rect, request.point, deadline, layers).or(hit);
    }
    let region = hit.map(|rect| ElementRegion {
        rect,
        weak: area(rect) * 10 >= area(request.window.rect) * 9,
    });
    if region.is_some_and(|region| !region.weak) {
        return region;
    }
    let uia = automation
        .get_or_init(|| Automation::new().ok())
        .as_ref()
        .and_then(|automation| automation.find(request, layers).ok().flatten());
    uia.filter(|region| !region.weak)
        .or_else(|| child.map(|(_, rect)| ElementRegion { rect, weak: true }))
        .or(uia)
        .or(region)
}

unsafe fn child_at(request: Request, layers: &mut Vec<Layer>) -> Option<(HWND, RECT)> {
    let root = request.window.id as HWND;
    let mut parent = root;
    let mut bounds = request.window.rect;
    for _ in 0..32 {
        let mut point = request.point;
        if ScreenToClient(parent, &mut point) == 0 {
            break;
        }
        let child = ChildWindowFromPointEx(parent, point, CWP_SKIPINVISIBLE | CWP_SKIPTRANSPARENT);
        if child.is_null() || child == parent {
            break;
        }
        let mut rect = RECT::default();
        if GetWindowRect(child, &mut rect) == 0 {
            break;
        }
        let Some(clipped) = intersect(rect, bounds).filter(|rect| contains(*rect, request.point))
        else {
            break;
        };
        parent = child;
        bounds = clipped;
        layers.push(Layer::new(clipped, "子窗口", &window_title(child)));
    }
    (parent != root).then_some((parent, bounds))
}

unsafe fn msaa_at(
    window: HWND,
    bounds: RECT,
    point: POINT,
    deadline: Instant,
    layers: &mut Vec<Layer>,
) -> Option<RECT> {
    let mut raw = null_mut();
    AccessibleObjectFromWindow(
        AutomationHwnd(window),
        OBJID_WINDOW as u32,
        &IAccessible::IID,
        &mut raw,
    )
    .ok()?;
    if raw.is_null() {
        return None;
    }
    let mut object = IAccessible::from_raw(raw);
    let self_id = VARIANT::from(CHILDID_SELF as i32);
    let mut clip = bounds;
    let mut best = None;
    for _ in 0..60 {
        if Instant::now() >= deadline {
            break;
        }
        let Ok(hit) = object.accHitTest(point.x, point.y) else {
            break;
        };
        let next = match hit.vt() {
            VT_DISPATCH => IDispatch::try_from(&hit)
                .and_then(|dispatch| dispatch.cast::<IAccessible>())
                .ok(),
            VT_I4 => {
                if let Some(rect) = accessible_bounds(&object, &hit, clip, point) {
                    best = Some(rect);
                    layers.push(accessible_layer(&object, &hit, rect));
                }
                break;
            }
            _ => break,
        };
        let Some(next) = next.filter(|next| *next != object) else {
            break;
        };
        if let Some(rect) = accessible_bounds(&next, &self_id, clip, point) {
            clip = rect;
            best = Some(rect);
            layers.push(accessible_layer(&next, &self_id, rect));
        }
        object = next;
    }
    best
}

/// An MSAA object's layer, named by its role and name.
unsafe fn accessible_layer(object: &IAccessible, child: &VARIANT, rect: RECT) -> Layer {
    let role = object
        .get_accRole(child)
        .ok()
        .and_then(|role| u32::try_from(&role).ok())
        .map(|role| {
            let mut text = [0u16; 64];
            let length = GetRoleTextW(role, Some(&mut text)) as usize;
            String::from_utf16_lossy(&text[..length.min(text.len())])
        })
        .unwrap_or_default();
    let name = object.get_accName(child).map(|name| name.to_string()).unwrap_or_default();
    Layer::new(rect, &role, &name)
}

unsafe fn accessible_bounds(
    object: &IAccessible,
    child: &VARIANT,
    clip: RECT,
    point: POINT,
) -> Option<RECT> {
    let state = object
        .get_accState(child)
        .ok()
        .filter(|state| state.vt() == VT_I4)
        .and_then(|state| u32::try_from(&state).ok());
    if state.is_some_and(|state| state & (STATE_SYSTEM_INVISIBLE | STATE_SYSTEM_OFFSCREEN) != 0) {
        return None;
    }
    let (mut left, mut top, mut width, mut height) = (0, 0, 0, 0);
    object
        .accLocation(&mut left, &mut top, &mut width, &mut height, child)
        .ok()?;
    intersect(
        clip,
        RECT {
            left,
            top,
            right: left.checked_add(width)?,
            bottom: top.checked_add(height)?,
        },
    )
    .filter(|rect| contains(*rect, point))
}

struct Automation {
    client: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    condition: IUIAutomationCondition,
}

impl Automation {
    unsafe fn new() -> windows::core::Result<Self> {
        let client: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        if let Ok(timeouts) = client.cast::<IUIAutomation2>() {
            let _ = timeouts.SetConnectionTimeout(120);
            let _ = timeouts.SetTransactionTimeout(120);
        }
        let cache = client.CreateCacheRequest()?;
        cache.AddProperty(UIA_BoundingRectanglePropertyId)?;
        cache.AddProperty(UIA_IsOffscreenPropertyId)?;
        cache.AddProperty(UIA_ControlTypePropertyId)?;
        cache.AddProperty(UIA_NamePropertyId)?;
        cache.AddProperty(UIA_LocalizedControlTypePropertyId)?;
        let condition = client.CreateTrueCondition()?;
        Ok(Self {
            client,
            cache,
            condition,
        })
    }

    unsafe fn find(&self, request: Request, layers: &mut Vec<Layer>) -> windows::core::Result<Option<ElementRegion>> {
        let deadline = Instant::now() + Duration::from_millis(100);
        let root = self
            .client
            .ElementFromHandle(AutomationHwnd(request.window.id as _))?;
        let mut candidates = vec![(root, request.window.rect)];
        let mut best = None;
        let mut score = (true, i64::MAX);
        for _ in 0..32 {
            if Instant::now() >= deadline {
                break;
            }
            let Some((parent, parent_rect)) = candidates.pop() else {
                break;
            };
            let Ok(children) =
                parent.FindAllBuildCache(TreeScope_Children, &self.condition, &self.cache)
            else {
                continue;
            };
            let Ok(length) = children.Length() else {
                continue;
            };
            for index in (0..length.min(384)).rev() {
                let Ok(child) = children.GetElement(index) else {
                    continue;
                };
                if child
                    .CachedIsOffscreen()
                    .is_ok_and(|offscreen| offscreen.as_bool())
                {
                    continue;
                }
                let Ok(bounds) = child.CachedBoundingRectangle() else {
                    continue;
                };
                if bounds.left >= bounds.right || bounds.top >= bounds.bottom {
                    // Virtual accessibility groups can have no rectangle of their own.
                    candidates.push((child, parent_rect));
                    continue;
                }
                let Some(rect) = intersect(
                    parent_rect,
                    RECT {
                        left: bounds.left,
                        top: bounds.top,
                        right: bounds.right,
                        bottom: bounds.bottom,
                    },
                ) else {
                    continue;
                };
                if contains(rect, request.point) {
                    let kind = child.CachedLocalizedControlType().map(|kind| kind.to_string()).unwrap_or_default();
                    let name = child.CachedName().map(|name| name.to_string()).unwrap_or_default();
                    layers.push(Layer::new(rect, &kind, &name));
                    let size = area(rect);
                    let weak = size * 10 >= area(request.window.rect) * 9
                        || child
                            .CachedControlType()
                            .is_ok_and(|kind| kind == UIA_TextControlTypeId);
                    if (weak, size) < score {
                        score = (weak, size);
                        best = Some(ElementRegion { rect, weak });
                    }
                    candidates.push((child, rect));
                }
            }
        }
        Ok(best)
    }
}

fn area(rect: RECT) -> i64 {
    i64::from(rect.right - rect.left) * i64::from(rect.bottom - rect.top)
}

#[cfg(test)]
mod desktop_tests {
    use super::*;

    #[test]
    fn layer_names_are_short_and_on_one_line() {
        assert_eq!(layer_name("按钮", "  保存\n设置 "), "按钮「保存 设置」");
        assert_eq!(layer_name("文档", ""), "文档");
        assert_eq!(layer_name("", "user_name"), "「user_name」");
        assert_eq!(layer_name("链接", "a very long link text that keeps going"), "链接「a very long link t…」");
    }

    #[test]
    fn layers_are_distinct_contain_the_point_and_grow() {
        let rect = |left, top, right, bottom| RECT { left, top, right, bottom };
        let point = POINT { x: 50, y: 50 };
        let found = layers(
            vec![
                Layer::new(rect(0, 0, 1920, 1080), "屏幕", ""),
                Layer::new(rect(40, 40, 60, 60), "", ""),
                Layer::new(rect(0, 0, 400, 300), "窗口", "Settings"),
                Layer::new(rect(41, 39, 61, 60), "按钮", "保存"),
                Layer::new(rect(100, 100, 200, 200), "", ""),
                Layer::new(rect(10, 10, 300, 200), "窗格", ""),
            ],
            point,
        );
        let edges: Vec<_> = found.iter().map(|l| (l.rect.left, l.rect.top, l.rect.right, l.rect.bottom)).collect();
        assert_eq!(edges, vec![(40, 40, 60, 60), (10, 10, 300, 200), (0, 0, 400, 300), (0, 0, 1920, 1080)]);
        let names: Vec<_> = found.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["按钮「保存」", "窗格", "窗口「Settings」", "屏幕"], "a duplicate lends its name");
    }

    /// Needs a real desktop session: `<test binary> desktop --ignored --nocapture`.
    #[test]
    #[ignore]
    fn the_desktop_is_one_target_per_monitor() {
        unsafe {
            let monitors = monitors();
            let targets = windows_at_capture();
            let desktop: Vec<_> = targets
                .iter()
                .filter(|target| {
                    monitors.iter().any(|monitor| {
                        (target.rect.left, target.rect.top, target.rect.right, target.rect.bottom)
                            == (monitor.left, monitor.top, monitor.right, monitor.bottom)
                    })
                })
                .collect();
            println!(
                "monitors: {}, targets: {}, monitor-sized targets: {}",
                monitors.len(),
                targets.len(),
                desktop.len()
            );
            assert!(desktop.len() >= monitors.len(), "desktop must cover every monitor");
        }
    }
}
