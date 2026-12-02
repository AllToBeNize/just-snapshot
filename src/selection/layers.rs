//! Stepping through nested auto-selection layers with the mouse side
//! buttons (or the wheel, or Alt+←/→): control, panel, window, screen. Moving
//! the mouse drops the choice and automatic snapping takes over again.

use super::*;

/// How far the pointer may drift before the chosen layer is let go.
const DRIFT: i32 = 3;

pub(super) struct LayerPick {
    anchor: POINT,
    /// Smallest first, in overlay coordinates.
    rects: Vec<Layer>,
    index: usize,
}

/// 「层 2/5 · 文档「页面标题」」 for the size badge.
fn note(layers: &[Layer], index: usize) -> String {
    let name = &layers[index].name;
    let place = format!("层 {}/{}", index + 1, layers.len());
    if name.is_empty() { place } else { format!("{place} · {name}") }
}

/// Says which layer the selection snapped to and what it is, while choosing
/// automatically; repaints the badge when that changes.
pub(super) unsafe fn refresh_layer_note(window: HWND) {
    let changed = SESSION.with_borrow_mut(|session| {
        let selection = session.as_mut()?;
        let next = match (&selection.layer, selection.pointer) {
            (Some(pick), _) => Some(note(&pick.rects, pick.index)),
            (None, Some(point)) if selection.automatic && !outline_empty(selection.rect) => {
                let layers = candidates(selection, point);
                layers
                    .iter()
                    .position(|layer| targets::same_rect(layer.rect, selection.rect))
                    .map(|index| note(&layers, index))
            }
            _ => None,
        };
        if next == selection.layer_note {
            return None;
        }
        selection.layer_note = next;
        badge_reach(selection.shown_rect(), selection.desktop.bounds, selection.canvas)
    });
    if let Some(badge) = changed {
        invalidate(window, &badge, 0);
    }
}

fn drifted(anchor: POINT, point: POINT) -> bool {
    (anchor.x - point.x).abs() > DRIFT || (anchor.y - point.y).abs() > DRIFT
}

/// Keeps a chosen layer while the pointer stays put. Returns true when hover
/// must not re-snap; drops the choice once the pointer has moved.
pub(super) fn hold_layer(selection: &mut Selection, point: POINT) -> bool {
    match &selection.layer {
        Some(pick) if !drifted(pick.anchor, point) => true,
        Some(_) => {
            selection.layer = None;
            // Snap again even if the pointer comes back to the same pixel.
            selection.pointer = None;
            selection.target = None;
            false
        }
        None => false,
    }
}

/// Every layer under `point`: the controls and child windows the probe found,
/// the snapped rectangle, the window and its monitor.
unsafe fn candidates(selection: &Selection, point: POINT) -> Vec<Layer> {
    let desktop = selection.desktop.bounds;
    let screen = POINT { x: point.x + desktop.left, y: point.y + desktop.top };
    let mut layers: Vec<Layer> = selection
        .element_layers
        .iter()
        .filter_map(|layer| Some(Layer { rect: overlay_rect(layer.rect, desktop)?, name: layer.name.clone() }))
        .collect();
    if let Some(target) = selection.targets.iter().find(|target| Some(target.id) == selection.target && contains(target.rect, screen)) {
        if let Some(rect) = overlay_rect(target.rect, desktop) {
            let title = targets::window_title(target.id as HWND);
            let monitor_sized = monitor_info(screen).is_some_and(|info| EqualRect(&info.rcMonitor, &target.rect) != 0);
            // The desktop is one target per monitor.
            let kind = if monitor_sized && title.is_empty() { "桌面" } else { "窗口" };
            layers.push(Layer::new(rect, kind, &title));
        }
    }
    if let Some(monitor) = monitor_info(screen).and_then(|info| overlay_rect(info.rcMonitor, desktop)) {
        layers.push(Layer::new(monitor, "屏幕", ""));
    }
    if !outline_empty(selection.rect) {
        // A panel found in the picture has no name of its own.
        layers.push(Layer::new(selection.rect, "区域", ""));
    }
    targets::layers(layers, point)
}

/// One layer out (`larger`) or in. False when not choosing automatically.
pub(super) unsafe fn step_layer(window: HWND, larger: bool) -> bool {
    let mut cursor = POINT::default();
    GetCursorPos(&mut cursor);
    ScreenToClient(window, &mut cursor);
    step_layer_at(window, cursor, larger)
}

pub(super) unsafe fn step_layer_at(window: HWND, point: POINT, larger: bool) -> bool {
    let change = SESSION.with_borrow_mut(|session| {
        let selection = session.as_mut()?;
        if !selection.automatic || selection.drag.is_some() {
            return None;
        }
        if selection.layer.as_ref().is_none_or(|pick| drifted(pick.anchor, point)) {
            let rects = candidates(selection, point);
            if rects.is_empty() {
                return None;
            }
            // Start from the layer automatic snapping picked.
            let current = selection.rect;
            let index = rects
                .iter()
                .enumerate()
                .min_by_key(|(_, layer)| {
                    let rect = layer.rect;
                    (rect.left - current.left).abs()
                        + (rect.top - current.top).abs()
                        + (rect.right - current.right).abs()
                        + (rect.bottom - current.bottom).abs()
                })
                .map_or(0, |(index, _)| index);
            selection.layer = Some(LayerPick { anchor: point, rects, index });
        }
        let drawn = selection.shown_rect();
        let pick = selection.layer.as_mut()?;
        pick.index = if larger { (pick.index + 1).min(pick.rects.len() - 1) } else { pick.index.saturating_sub(1) };
        let previous = selection.rect;
        selection.rect = pick.rects[pick.index].rect;
        Some((drawn, previous, ()))
    });
    let Some((drawn, previous, _)) = change else {
        return false;
    };
    glide_from(window, drawn, previous);
    // The badge shows the layer even when the rectangle stays.
    refresh_layer_note(window);
    true
}
