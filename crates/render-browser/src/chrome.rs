//! Layout, hit-testing, and deterministic CPU painting for browser chrome.
#![allow(
    clippy::cast_precision_loss,
    reason = "native window coordinates are bounded far below f32's exact integer range"
)]

use crate::editor::{AddressCommand, AddressEditor};
use crate::model::{Tab, TabId, TabIntent};
use crate::navigation::NavigationIntent;
use std::time::Duration;
pub mod popup;

/// Smallest logical window for which the chrome keeps every control visible.
/// The native window's minimum size and the layout tests share these values.
pub const MIN_WINDOW_WIDTH: f64 = 560.0;
pub const MIN_WINDOW_HEIGHT: f64 = 360.0;

/// Safe leading inset for the AppKit-owned traffic lights in the full-size
/// content view (logical points; includes space beside the largest system
/// titlebar buttons). The rasterizer must never draw or hit-test their area.
const MACOS_NATIVE_CONTROLS_INSET: f32 = 104.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    #[must_use]
    pub fn contains(self, point: Point) -> bool {
        point.x >= self.x
            && point.y >= self.y
            && point.x < self.x + self.width
            && point.y < self.y + self.height
    }

    #[must_use]
    pub const fn inset(self, amount: f32) -> Self {
        Self {
            x: self.x + amount,
            y: self.y + amount,
            width: self.width - amount * 2.0,
            height: self.height - amount * 2.0,
        }
    }

    #[must_use]
    pub fn contains_top_rounded(self, point: Point, radius: f32) -> bool {
        if !self.contains(point) {
            return false;
        }
        let radius = radius.min(self.width * 0.5).min(self.height * 0.5);
        if radius <= 0.0 || point.y >= self.y + radius {
            return true;
        }
        let corner_x = if point.x < self.x + radius {
            self.x + radius
        } else if point.x >= self.x + self.width - radius {
            self.x + self.width - radius
        } else {
            return true;
        };
        let corner_y = self.y + radius;
        let dx = point.x - corner_x;
        let dy = point.y - corner_y;
        dx.mul_add(dx, dy * dy) <= radius * radius
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolbarButton {
    Back,
    Forward,
    Reload,
    Home,
    Menu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowControl {
    Minimize,
    MaximizeRestore,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAction {
    Minimize,
    ToggleMaximize,
    Close,
}

/// Ownership and placement of the window controls.
///
/// `AppKit` draws and handles macOS traffic lights itself. The browser keeps the
/// leading strip clear for them. Windows/Linux continue to paint trailing
/// caption buttons; the explicit traffic-light paint style is retained for
/// deterministic comparison of the older custom chrome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowControlStyle {
    /// Legacy custom traffic lights, used explicitly by raster tests.
    TrafficLights,
    /// macOS system titlebar buttons over a full-size content view.
    NativeMacOs,
    /// Windows and Linux: minimise/maximise/close glyph buttons, trailing edge.
    CaptionButtons,
}

impl WindowControlStyle {
    #[must_use]
    pub const fn native() -> Self {
        if cfg!(target_os = "macos") {
            Self::NativeMacOs
        } else {
            Self::CaptionButtons
        }
    }

    const fn is_traffic_lights(self) -> bool {
        matches!(self, Self::TrafficLights | Self::NativeMacOs)
    }

    const fn is_native_macos(self) -> bool {
        matches!(self, Self::NativeMacOs)
    }
}

impl WindowControl {
    #[must_use]
    pub const fn action(self) -> WindowAction {
        match self {
            Self::Minimize => WindowAction::Minimize,
            Self::MaximizeRestore => WindowAction::ToggleMaximize,
            Self::Close => WindowAction::Close,
        }
    }
}

impl ToolbarButton {
    #[must_use]
    pub const fn navigation_intent(self) -> Option<NavigationIntent> {
        match self {
            Self::Back => Some(NavigationIntent::Back),
            Self::Forward => Some(NavigationIntent::Forward),
            Self::Reload => Some(NavigationIntent::Reload),
            Self::Home => Some(NavigationIntent::Home),
            Self::Menu => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitTarget {
    Tab(TabId),
    CloseTab(TabId),
    NewTab,
    Toolbar(ToolbarButton),
    WindowControl(WindowControl),
    AddressBar,
    TitleBar,
    Content,
    Chrome,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TabGeometry {
    pub id: TabId,
    pub bounds: Rect,
    pub close: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ButtonGeometry {
    pub button: ToolbarButton,
    pub bounds: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowControlGeometry {
    pub control: WindowControl,
    pub bounds: Rect,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChromeLayout {
    pub tabs: Vec<TabGeometry>,
    pub new_tab: Rect,
    pub window_controls: Vec<WindowControlGeometry>,
    pub title_bar: Rect,
    pub buttons: Vec<ButtonGeometry>,
    pub address: Rect,
    pub content: Rect,
    pub chrome_height: u32,
    pub scale: f32,
    pub tab_strip_height: f32,
    pub toolbar_height: f32,
    pub tab_radius: f32,
    pub control_style: WindowControlStyle,
    /// Whether the active page has a back or forward entry. A disabled Back
    /// keeps its slot (dimmed, no hover, no hit target); Forward is also
    /// removed from the row when unavailable so the address bar can grow.
    pub back_available: bool,
    pub forward_available: bool,
}

/// Toolbar buttons and the address bar for one row. Forward is left out when
/// the active page has no forward entry, so Reload, Home and the address bar
/// close up into its slot instead of leaving a gap.
fn toolbar_geometry(
    width: f32,
    scale: f32,
    toolbar_y: f32,
    toolbar_height: f32,
    forward_available: bool,
    style: WindowControlStyle,
) -> (Vec<ButtonGeometry>, Rect) {
    let traffic_lights = style.is_traffic_lights();
    let left = 12.0 * scale;
    let button_size = if traffic_lights { 32.0 } else { 36.0 } * scale;
    let button_gap = if traffic_lights { 2.0 } else { 3.0 } * scale;
    let address_height = if traffic_lights { 30.0 } else { 36.0 } * scale;
    let mut kinds = vec![ToolbarButton::Back];
    if forward_available {
        kinds.push(ToolbarButton::Forward);
    }
    kinds.extend([ToolbarButton::Reload, ToolbarButton::Home]);
    let button_y = toolbar_y + (toolbar_height - button_size) * 0.5;
    let mut buttons = kinds
        .iter()
        .enumerate()
        .map(|(index, button)| ButtonGeometry {
            button: *button,
            bounds: Rect {
                x: left + index as f32 * (button_size + button_gap),
                y: button_y,
                width: button_size,
                height: button_size,
            },
        })
        .collect::<Vec<_>>();
    let address_x = left
        + kinds.len() as f32 * (button_size + button_gap)
        + if traffic_lights { 8.0 } else { 7.0 } * scale;
    let right_margin = if traffic_lights { 12.0 } else { 14.0 } * scale;
    let settings_x = width - right_margin - button_size;
    buttons.push(ButtonGeometry {
        button: ToolbarButton::Menu,
        bounds: Rect {
            x: settings_x,
            y: button_y,
            width: button_size,
            height: button_size,
        },
    });
    let address_y = toolbar_y + (toolbar_height - address_height) * 0.5;
    let address = Rect {
        x: address_x,
        y: address_y,
        width: (settings_x - address_x - 8.0 * scale).max(40.0 * scale),
        height: address_height,
    };
    (buttons, address)
}

impl ChromeLayout {
    /// Updates Back/Forward affordances from the active page's history.
    pub fn set_history_available(&mut self, back: bool, forward: bool) {
        self.back_available = back;
        self.set_forward_available(forward);
    }

    /// Shows or hides the forward button and re-flows the toolbar around it.
    pub fn set_forward_available(&mut self, available: bool) {
        if self.forward_available == available {
            return;
        }
        self.forward_available = available;
        let (buttons, address) = toolbar_geometry(
            self.content.width,
            self.scale,
            self.tab_strip_height,
            self.toolbar_height,
            available,
            self.control_style,
        );
        self.buttons = buttons;
        self.address = address;
    }

    #[must_use]
    pub const fn toolbar_button_enabled(&self, button: ToolbarButton) -> bool {
        match button {
            ToolbarButton::Back => self.back_available,
            ToolbarButton::Forward => self.forward_available,
            ToolbarButton::Reload | ToolbarButton::Home | ToolbarButton::Menu => true,
        }
    }

    #[must_use]
    pub fn new(width: u32, height: u32, scale: f32, tabs: &[Tab]) -> Self {
        Self::new_with_control_style(width, height, scale, tabs, WindowControlStyle::native())
    }

    /// Explicit control style for cross-platform layout tests.
    /// Production layouts call [`WindowControlStyle::native`].
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::too_many_lines,
        reason = "native dimensions and DPI-scaled chrome metrics are finite positive pixels"
    )]
    pub fn new_with_control_style(
        width: u32,
        height: u32,
        scale: f32,
        tabs: &[Tab],
        style: WindowControlStyle,
    ) -> Self {
        let scale = scale.max(0.5);
        let width_f = width as f32;
        let traffic_lights = style.is_traffic_lights();
        // macOS keeps the title row tighter than Windows' caption row:
        // 12pt UI text, 32pt tab, 30pt address field. Caption-button platforms
        // keep the taller metrics the shell has always used.
        let tab_strip_height = if traffic_lights { 40.0 } else { 42.0 } * scale;
        let toolbar_height = if traffic_lights { 50.0 } else { 54.0 } * scale;
        let chrome_height = (tab_strip_height + toolbar_height).round() as u32;
        let tab_gap = 4.0 * scale;
        let tab_height = if traffic_lights { 32.0 } else { 34.0 } * scale;
        let tab_radius = if traffic_lights { 8.0 } else { 9.0 } * scale;
        // Native macOS controls occupy the leading edge. Leave a larger
        // inset for actual system-provided buttons than the legacy painted
        // 60pt group; tabs and their drag slots begin after either group.
        let controls_x = if traffic_lights {
            12.0 * scale
        } else {
            (width_f - 46.0 * scale * 3.0).max(0.0)
        };
        let left = if style.is_native_macos() {
            MACOS_NATIVE_CONTROLS_INSET * scale
        } else if traffic_lights {
            82.0 * scale
        } else {
            12.0 * scale
        };
        let control_kinds = if traffic_lights {
            [
                WindowControl::Close,
                WindowControl::Minimize,
                WindowControl::MaximizeRestore,
            ]
        } else {
            [
                WindowControl::Minimize,
                WindowControl::MaximizeRestore,
                WindowControl::Close,
            ]
        };
        let window_controls = control_kinds
            .into_iter()
            // AppKit owns both paint and input for its native buttons. No
            // synthetic controls or hit targets may sit behind them.
            .filter(|_| !style.is_native_macos())
            .enumerate()
            .map(|(index, control)| {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "the three window controls have a fixed, tiny index"
                )]
                let index = index as f32;
                WindowControlGeometry {
                    control,
                    bounds: if traffic_lights {
                        // Centre the lights on the tab row into which they are
                        // visually inset, not on the full strip: a 32pt tab
                        // starts 8pt below the top, so its optical centre is
                        // 4pt lower than the strip centre.
                        Rect {
                            x: controls_x + index * 20.0 * scale,
                            y: tab_strip_height - tab_height * 0.5 - 10.0 * scale,
                            width: 20.0 * scale,
                            height: 20.0 * scale,
                        }
                    } else {
                        Rect {
                            x: controls_x + index * 46.0 * scale,
                            y: 0.0,
                            width: 46.0 * scale,
                            height: tab_strip_height,
                        }
                    },
                }
            })
            .collect::<Vec<_>>();
        let new_tab_width = 30.0 * scale;
        let tab_area_right = if traffic_lights {
            (width_f - new_tab_width - 8.0 * scale).max(left)
        } else {
            (controls_x - new_tab_width - 8.0 * scale).max(left)
        };
        let tab_area = (tab_area_right - left).max(0.0);
        #[allow(
            clippy::cast_precision_loss,
            reason = "tab count is bounded by available UI space"
        )]
        let count = tabs.len().max(1) as f32;
        let tab_width = ((tab_area - tab_gap * (count - 1.0)).max(0.0) / count).min(230.0 * scale);
        let tab_y = tab_strip_height - tab_height;
        let geometries = tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "tab count is bounded by UI state"
                )]
                let index = index as f32;
                let x = left + index * (tab_width + tab_gap);
                let bounds = Rect {
                    x,
                    y: tab_y,
                    width: tab_width,
                    height: tab_height,
                };
                // A tab too narrow to carry a close target hides it instead of
                // shrinking it into an unclickable sliver. Switching tabs still
                // works and the title keeps the space.
                let show_close = tab_width >= 56.0 * scale;
                let close_size = if show_close {
                    (if traffic_lights { 20.0 } else { 24.0 } * scale).min(tab_width)
                } else {
                    0.0
                };
                let close_inset = (5.0 * scale).min((tab_width - close_size).max(0.0));
                TabGeometry {
                    id: tab.id,
                    bounds,
                    close: Rect {
                        x: x + tab_width - close_size - close_inset,
                        y: tab_y + (tab_height - close_size) * 0.5,
                        width: close_size,
                        height: close_size,
                    },
                }
            })
            .collect::<Vec<_>>();
        let tabs_end = geometries
            .last()
            .map_or(left, |tab| tab.bounds.x + tab.bounds.width + tab_gap);
        let new_tab_height = if traffic_lights { 26.0 } else { 28.0 } * scale;
        let new_tab = Rect {
            x: tabs_end,
            y: tab_y + (tab_height - new_tab_height) * 0.5,
            width: new_tab_width,
            height: new_tab_height,
        };
        let title_bar_x = new_tab.x + new_tab.width + 4.0 * scale;
        let title_bar = Rect {
            x: title_bar_x,
            y: 0.0,
            width: if traffic_lights {
                (width_f - title_bar_x - 8.0 * scale).max(0.0)
            } else {
                (controls_x - title_bar_x).max(0.0)
            },
            height: tab_strip_height,
        };

        let (buttons, address) = toolbar_geometry(
            width_f,
            scale,
            tab_strip_height,
            toolbar_height,
            true,
            style,
        );
        let content_y = chrome_height.min(height);
        Self {
            tabs: geometries,
            new_tab,
            window_controls,
            title_bar,
            buttons,
            address,
            content: Rect {
                x: 0.0,
                y: content_y as f32,
                width: width_f,
                height: height.saturating_sub(content_y) as f32,
            },
            chrome_height,
            scale,
            tab_strip_height,
            toolbar_height,
            tab_radius,
            control_style: style,
            back_available: true,
            forward_available: true,
        }
    }

    #[must_use]
    pub fn hit_test(&self, point: Point) -> HitTarget {
        for tab in &self.tabs {
            if tab.close.contains(point) {
                return HitTarget::CloseTab(tab.id);
            }
            if tab.bounds.contains_top_rounded(point, self.tab_radius) {
                return HitTarget::Tab(tab.id);
            }
        }
        if self.new_tab.contains(point) {
            return HitTarget::NewTab;
        }
        for control in &self.window_controls {
            if control.bounds.contains(point) {
                return HitTarget::WindowControl(control.control);
            }
        }
        if self.title_bar.contains(point) {
            return HitTarget::TitleBar;
        }
        for button in &self.buttons {
            if button.bounds.contains(point) {
                return if self.toolbar_button_enabled(button.button) {
                    HitTarget::Toolbar(button.button)
                } else {
                    HitTarget::Chrome
                };
            }
        }
        if self.address.contains(point) {
            return HitTarget::AddressBar;
        }
        if self.content.contains(point) {
            HitTarget::Content
        } else {
            HitTarget::Chrome
        }
    }

    #[must_use]
    pub fn reorder_index(&self, dragged: TabId, pointer_x: f32) -> Option<usize> {
        let current = self.tabs.iter().position(|tab| tab.id == dragged)?;
        let mut index = self.tabs.len().saturating_sub(1);
        for (candidate, geometry) in self.tabs.iter().enumerate() {
            if pointer_x < geometry.bounds.x + geometry.bounds.width * 0.5 {
                index = candidate;
                break;
            }
        }
        (index != current).then_some(index)
    }

    /// Static slot stride (uniform tab width plus gap) used by drag geometry.
    fn drag_stride(&self) -> Option<(f32, f32, f32, f32)> {
        let first = self.tabs.first()?;
        let width = first.bounds.width;
        let stride = self
            .tabs
            .get(1)
            .map_or(0.0, |second| second.bounds.x - first.bounds.x);
        Some((first.bounds.x, width, stride, stride - width))
    }

    /// Per-tab paint offsets for one live-drag frame.
    ///
    /// The dragged tab is painted at `dragged_x` (clamped to the strip);
    /// every other tab slides one slot toward the dragged tab's origin, with
    /// the slide progressing across the gap the dragged tab's center is
    /// currently crossing. At the extremes this reproduces the exact slot
    /// order the committed reorder will produce.
    #[must_use]
    fn drag_slot_offsets(&self, dragged: TabId, dragged_x: f32) -> Vec<f32> {
        let Some(origin) = self.tabs.iter().position(|tab| tab.id == dragged) else {
            return Vec::new();
        };
        let Some((base, width, stride, gap)) = self.drag_stride() else {
            return Vec::new();
        };
        let count = self.tabs.len();
        let center = dragged_x.clamp(base, base + (count - 1) as f32 * stride) + width * 0.5;
        self.tabs
            .iter()
            .enumerate()
            .map(|(index, geometry)| {
                if index == origin {
                    return center - width * 0.5 - geometry.bounds.x;
                }
                // The midpoint between this slot and the adjacent slot on the
                // side facing the dragged tab's origin.
                let midpoint = if index > origin {
                    base + index as f32 * stride - gap * 0.5
                } else {
                    base + (index + 1) as f32 * stride - gap * 0.5
                };
                let progress = if index > origin {
                    ((center - midpoint) / stride + 0.5).clamp(0.0, 1.0)
                } else {
                    ((midpoint - center) / stride + 0.5).clamp(0.0, 1.0)
                };
                let shift = stride * progress;
                if index > origin { -shift } else { shift }
            })
            .collect()
    }

    /// The slot index the dragged tab would occupy if released at `dragged_x`.
    #[must_use]
    fn drag_insertion_index(&self, dragged: TabId, dragged_x: f32) -> Option<usize> {
        let origin = self.tabs.iter().position(|tab| tab.id == dragged)?;
        let (base, width, stride, _) = self.drag_stride()?;
        let count = self.tabs.len();
        let center = dragged_x.clamp(base, base + (count - 1) as f32 * stride) + width * 0.5;
        let nearest = ((center - base - width * 0.5) / stride).round();
        if !nearest.is_finite() {
            return Some(origin);
        }
        #[allow(
            clippy::cast_possible_truncation,
            reason = "the rounded slot index is bounded by the tab count before the cast"
        )]
        let index = usize::try_from(nearest as i64).unwrap_or(origin);
        Some(index.min(count - 1))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleBarGesture {
    BeginDrag,
    ToggleMaximize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TitleBarClickTracker {
    previous: Option<(Duration, Point)>,
}

impl TitleBarClickTracker {
    const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);

    #[must_use]
    pub fn register(&mut self, timestamp: Duration, point: Point, scale: f32) -> TitleBarGesture {
        let movement_limit = 5.0 * scale.max(0.5);
        let is_double_click = self
            .previous
            .is_some_and(|(previous_time, previous_point)| {
                let elapsed = timestamp.saturating_sub(previous_time);
                let dx = point.x - previous_point.x;
                let dy = point.y - previous_point.y;
                elapsed <= Self::DOUBLE_CLICK_INTERVAL
                    && dx.mul_add(dx, dy * dy) <= movement_limit * movement_limit
            });
        if is_double_click {
            self.previous = None;
            TitleBarGesture::ToggleMaximize
        } else {
            self.previous = Some((timestamp, point));
            TitleBarGesture::BeginDrag
        }
    }

    pub fn reset(&mut self) {
        self.previous = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TabDrag {
    tab: TabId,
    start_x: f32,
    active: bool,
    /// Pointer offset from the dragged tab's static left edge, captured when
    /// the drag activates so the tab keeps following the grab point.
    grab_offset: f32,
}

impl TabDrag {
    #[must_use]
    pub const fn new(tab: TabId, start_x: f32) -> Self {
        Self {
            tab,
            start_x,
            active: false,
            grab_offset: 0.0,
        }
    }

    /// The tab being dragged.
    #[must_use]
    pub const fn tab(&self) -> TabId {
        self.tab
    }

    /// Paint offsets (one per tab, in [`ChromeLayout::tabs`] order) for a live
    /// drag: the dragged tab follows the pointer continuously while neighbors
    /// slide toward the vacated slot in proportion to how far the dragged
    /// tab's center has crossed each gap midpoint. Returns `None` until the
    /// drag crosses its activation threshold.
    #[must_use]
    pub fn paint_offsets(&mut self, pointer_x: f32, layout: &ChromeLayout) -> Option<Vec<f32>> {
        self.activate(pointer_x, layout);
        if !self.active {
            return None;
        }
        Some(layout.drag_slot_offsets(self.tab, pointer_x - self.grab_offset))
    }

    /// The reorder committed when the pointer is released after a live drag.
    #[must_use]
    pub fn release(&mut self, pointer_x: f32, layout: &ChromeLayout) -> Option<TabIntent> {
        self.activate(pointer_x, layout);
        if !self.active {
            return None;
        }
        layout
            .drag_insertion_index(self.tab, pointer_x - self.grab_offset)
            .map(|index| TabIntent::Move {
                tab: self.tab,
                index,
            })
    }

    fn activate(&mut self, pointer_x: f32, layout: &ChromeLayout) {
        if self.active || (pointer_x - self.start_x).abs() < 6.0 * layout.scale {
            return;
        }
        self.active = true;
        // The grab offset comes from the pointer-down position so the tab
        // tracks the grab point from the first activated frame on.
        self.grab_offset = self.start_x
            - layout
                .tabs
                .iter()
                .find(|geometry| geometry.id == self.tab)
                .map_or(0.0, |geometry| geometry.bounds.x);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeTheme {
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AddressClickTracker {
    previous: Option<(Duration, Point)>,
}

impl AddressClickTracker {
    const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);

    /// Returns true for the second click of a spatially close double click.
    pub fn register(&mut self, timestamp: Duration, point: Point, scale: f32) -> bool {
        let movement_limit = 5.0 * scale.max(0.5);
        let is_double_click = self
            .previous
            .is_some_and(|(previous_time, previous_point)| {
                let elapsed = timestamp.saturating_sub(previous_time);
                let dx = point.x - previous_point.x;
                let dy = point.y - previous_point.y;
                elapsed <= Self::DOUBLE_CLICK_INTERVAL
                    && dx.mul_add(dx, dy * dy) <= movement_limit * movement_limit
            });
        self.previous = (!is_double_click).then_some((timestamp, point));
        is_double_click
    }

    pub fn reset(&mut self) {
        self.previous = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AddressMenuItem {
    pub command: AddressCommand,
    pub bounds: Rect,
    pub enabled: bool,
}

/// DPI-scaled, viewport-clamped geometry for the self-painted address menu.
#[derive(Clone, Debug, PartialEq)]
pub struct AddressContextMenu {
    pub bounds: Rect,
    pub items: Vec<AddressMenuItem>,
    pub scale: f32,
}

impl AddressContextMenu {
    #[must_use]
    pub fn new(
        origin: Point,
        viewport_width: u32,
        viewport_height: u32,
        scale: f32,
        editor: &AddressEditor,
        paste_available: bool,
    ) -> Self {
        let scale = scale.max(0.5);
        let width = 204.0 * scale;
        let row_height = 30.0 * scale;
        let padding = 6.0 * scale;
        let separator_gap = 5.0 * scale;
        let height = padding * 2.0 + row_height * 7.0 + separator_gap * 2.0;
        let viewport_width = viewport_width as f32;
        let viewport_height = viewport_height as f32;
        let bounds = Rect {
            x: origin.x.max(0.0).min((viewport_width - width).max(0.0)),
            y: origin.y.max(0.0).min((viewport_height - height).max(0.0)),
            width: width.min(viewport_width),
            height: height.min(viewport_height),
        };
        let commands = [
            AddressCommand::Undo,
            AddressCommand::Redo,
            AddressCommand::Cut,
            AddressCommand::Copy,
            AddressCommand::Paste,
            AddressCommand::Delete,
            AddressCommand::SelectAll,
        ];
        let mut y = bounds.y + padding;
        let items = commands
            .into_iter()
            .enumerate()
            .map(|(index, command)| {
                let item = AddressMenuItem {
                    command,
                    bounds: Rect {
                        x: bounds.x + padding,
                        y,
                        width: (bounds.width - padding * 2.0).max(0.0),
                        height: row_height.min((bounds.y + bounds.height - y).max(0.0)),
                    },
                    enabled: editor.command_is_enabled(command, paste_available),
                };
                y += row_height;
                if index == 1 || index == 5 {
                    y += separator_gap;
                }
                item
            })
            .collect();
        Self {
            bounds,
            items,
            scale,
        }
    }

    #[must_use]
    pub fn contains(&self, point: Point) -> bool {
        self.bounds.contains(point)
    }

    #[must_use]
    pub fn item_at(&self, point: Point) -> Option<AddressMenuItem> {
        self.items
            .iter()
            .copied()
            .find(|item| item.bounds.contains(point))
    }
}

/// Vertical metrics of the chrome's interface font at one size. Chrome text is
/// positioned from the top of its line box so every label shares the same
/// optical baseline instead of relying on a hand-tuned y offset per control.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextLineMetrics {
    pub ascent: f32,
    pub descent: f32,
}

impl TextLineMetrics {
    #[must_use]
    pub fn line_height(self) -> f32 {
        self.ascent + self.descent
    }
}

pub trait TextPainter {
    fn measure(&self, text: &str, size: f32) -> f32;
    fn paint(&self, canvas: &mut Canvas<'_>, text: &str, origin: Point, size: f32, color: u32);

    /// Ascent and descent of the interface face. The default keeps test
    /// painters and any future backend usable without implementing metrics.
    fn line_metrics(&self, size: f32) -> TextLineMetrics {
        TextLineMetrics {
            ascent: size * 0.8,
            descent: size * 0.2,
        }
    }
}

/// Top of a vertically centred line box inside `rect`, rounded to a whole
/// physical pixel so glyph rasterisation stays on the same grid at every DPI.
#[must_use]
pub fn centred_line_top(rect: Rect, metrics: TextLineMetrics) -> f32 {
    let line_height = metrics.line_height();
    (rect.y + (rect.height - line_height) * 0.5).round()
}

pub struct Canvas<'a> {
    pixels: &'a mut [u32],
    width: u32,
    height: u32,
    clip: Rect,
}

impl<'a> Canvas<'a> {
    pub fn new(pixels: &'a mut [u32], width: u32, height: u32) -> Self {
        debug_assert_eq!(pixels.len(), width as usize * height as usize);
        Self {
            pixels,
            width,
            height,
            clip: Rect {
                x: 0.0,
                y: 0.0,
                width: width as f32,
                height: height as f32,
            },
        }
    }

    pub fn with_clip<R>(&mut self, rect: Rect, paint: impl FnOnce(&mut Self) -> R) -> R {
        let previous = self.clip;
        let left = previous.x.max(rect.x);
        let top = previous.y.max(rect.y);
        let right = (previous.x + previous.width).min(rect.x + rect.width);
        let bottom = (previous.y + previous.height).min(rect.y + rect.height);
        self.clip = Rect {
            x: left,
            y: top,
            width: (right - left).max(0.0),
            height: (bottom - top).max(0.0),
        };
        let result = paint(self);
        self.clip = previous;
        result
    }

    pub fn fill(&mut self, color: u32) {
        self.pixels.fill(color);
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rectangles are clipped to finite framebuffer bounds before conversion"
    )]
    pub fn rect(&mut self, rect: Rect, color: u32) {
        let left = rect.x.max(self.clip.x).floor().max(0.0) as u32;
        let top = rect.y.max(self.clip.y).floor().max(0.0) as u32;
        let right = (rect.x + rect.width)
            .min(self.clip.x + self.clip.width)
            .ceil()
            .clamp(0.0, self.width as f32) as u32;
        let right = right.max(left);
        let bottom = (rect.y + rect.height)
            .min(self.clip.y + self.clip.height)
            .ceil()
            .clamp(0.0, self.height as f32) as u32;
        let bottom = bottom.max(top);
        for y in top..bottom {
            let start = y as usize * self.width as usize + left as usize;
            let end = y as usize * self.width as usize + right as usize;
            self.pixels[start..end].fill(color);
        }
    }

    /// Composite a small browser-chrome icon into the clipped framebuffer.
    /// Sample at physical pixel centers, preserving its straight alpha.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "icon geometry and source indices are clipped to their finite bounds"
    )]
    fn favicon(&mut self, icon: &crate::favicon::Favicon, rect: Rect) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let left = rect
            .x
            .max(self.clip.x)
            .floor()
            .clamp(0.0, self.width as f32) as u32;
        let top = rect
            .y
            .max(self.clip.y)
            .floor()
            .clamp(0.0, self.height as f32) as u32;
        let right = (rect.x + rect.width)
            .min(self.clip.x + self.clip.width)
            .ceil()
            .clamp(0.0, self.width as f32) as u32;
        let bottom = (rect.y + rect.height)
            .min(self.clip.y + self.clip.height)
            .ceil()
            .clamp(0.0, self.height as f32) as u32;
        let (width, height) = icon.dimensions();
        for y in top..bottom {
            let v = (y as f32 + 0.5 - rect.y) / rect.height;
            if !(0.0..1.0).contains(&v) {
                continue;
            }
            let sy = (v * height as f32).min((height - 1) as f32) as u32;
            for x in left..right {
                let u = (x as f32 + 0.5 - rect.x) / rect.width;
                if !(0.0..1.0).contains(&u) {
                    continue;
                }
                let sx = (u * width as f32).min((width - 1) as f32) as u32;
                let color = icon.pixels()[(sy * width + sx) as usize];
                let rgb = (u32::from(color.red) << 16)
                    | (u32::from(color.green) << 8)
                    | u32::from(color.blue);
                let index = y as usize * self.width as usize + x as usize;
                self.pixels[index] = blend(self.pixels[index], rgb, color.alpha);
            }
        }
    }

    /// Fill a clipped rectangle with a translucent color while preserving the
    /// pixels underneath. Used by focused page-control selection overlays.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rectangles are clipped to finite framebuffer bounds before conversion"
    )]
    pub fn blend_rect(&mut self, rect: Rect, color: u32, alpha: u8) {
        let left = rect.x.max(self.clip.x).floor().max(0.0) as u32;
        let top = rect.y.max(self.clip.y).floor().max(0.0) as u32;
        let right = (rect.x + rect.width)
            .min(self.clip.x + self.clip.width)
            .ceil()
            .clamp(0.0, self.width as f32) as u32;
        let right = right.max(left);
        let bottom = (rect.y + rect.height)
            .min(self.clip.y + self.clip.height)
            .ceil()
            .clamp(0.0, self.height as f32) as u32;
        let bottom = bottom.max(top);
        for y in top..bottom {
            for x in left..right {
                let index = y as usize * self.width as usize + x as usize;
                self.pixels[index] = blend(self.pixels[index], color, alpha);
            }
        }
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded rectangles are clipped to finite framebuffer bounds"
    )]
    pub fn rounded_rect(&mut self, rect: Rect, radius: f32, color: u32) {
        let radius = radius.min(rect.width * 0.5).min(rect.height * 0.5);
        if radius <= 0.0 {
            self.rect(rect, color);
            return;
        }
        let left = rect.x.max(self.clip.x).floor().max(0.0) as u32;
        let top = rect.y.max(self.clip.y).floor().max(0.0) as u32;
        let right = (rect.x + rect.width)
            .min(self.clip.x + self.clip.width)
            .ceil()
            .clamp(0.0, self.width as f32) as u32;
        let right = right.max(left);
        let bottom = (rect.y + rect.height)
            .min(self.clip.y + self.clip.height)
            .ceil()
            .clamp(0.0, self.height as f32) as u32;
        let bottom = bottom.max(top);
        let center_x = rect.x + rect.width * 0.5;
        let center_y = rect.y + rect.height * 0.5;
        let half_width = (rect.width * 0.5 - radius).max(0.0);
        let half_height = (rect.height * 0.5 - radius).max(0.0);
        for y in top..bottom {
            for x in left..right {
                let px = x as f32 + 0.5 - center_x;
                let py = y as f32 + 0.5 - center_y;
                // Signed distance to a rounded box: one-pixel coverage at the
                // edge makes pills and rounded selection as smooth as native
                // controls at 2x instead of showing the old stair-step corner.
                let qx = px.abs() - half_width;
                let qy = py.abs() - half_height;
                let outside = qx.max(0.0).hypot(qy.max(0.0));
                let inside = qx.max(qy).min(0.0);
                let distance = outside + inside - radius;
                self.blend_coverage(x, y, color, (0.5 - distance).clamp(0.0, 1.0));
            }
        }
    }

    /// Draw a one-physical-pixel horizontal separator on an integer pixel row.
    /// Chrome coordinates are already physical, so this stays hairline-crisp at
    /// 2x instead of becoming a two-pixel band from fractional rounding.
    pub fn hairline(&mut self, y: f32, x: f32, width: f32, color: u32) {
        self.rect(
            Rect {
                x,
                y: y.floor(),
                width,
                height: 1.0,
            },
            color,
        );
    }

    pub fn top_rounded_rect(&mut self, rect: Rect, radius: f32, color: u32) {
        let radius = radius.min(rect.width * 0.5).min(rect.height * 0.5);
        self.rounded_rect(rect, radius, color);
        self.rect(
            Rect {
                x: rect.x,
                y: rect.y + radius,
                width: rect.width,
                height: (rect.height - radius).max(0.0),
            },
            color,
        );
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "line endpoints are finite DPI-scaled chrome coordinates"
    )]
    pub fn line(&mut self, from: Point, to: Point, thickness: f32, color: u32) {
        // Anti-aliased capsule: coverage falls off over half a pixel at the
        // stroke edge, so diagonal strokes and round joins stay smooth.
        let half = thickness * 0.5;
        let (min_x, min_y, max_x, max_y) = self.clamped_bounds(
            from.x.min(to.x) - half - 1.0,
            from.y.min(to.y) - half - 1.0,
            from.x.max(to.x) + half + 1.0,
            from.y.max(to.y) + half + 1.0,
        );
        let dx = to.x - from.x;
        let dy = to.y - from.y;
        let length_squared = dx.mul_add(dx, dy * dy).max(f32::EPSILON);
        for y in min_y..max_y {
            for x in min_x..max_x {
                let px = x as f32 + 0.5 - from.x;
                let py = y as f32 + 0.5 - from.y;
                let t = (px.mul_add(dx, py * dy) / length_squared).clamp(0.0, 1.0);
                let distance = (px - dx * t).hypot(py - dy * t);
                let coverage = (half + 0.5 - distance).clamp(0.0, 1.0);
                self.blend_coverage(x, y, color, coverage);
            }
        }
    }

    /// A filled triangle whose outline anti-aliases like the strokes do: each
    /// pixel's coverage is its signed distance inside the three edges.
    pub fn fill_triangle(&mut self, a: Point, b: Point, c: Point, color: u32) {
        let area = (b.x - a.x).mul_add(c.y - a.y, -((c.x - a.x) * (b.y - a.y)));
        if area.abs() < f32::EPSILON {
            return;
        }
        let orientation = area.signum();
        let (min_x, min_y, max_x, max_y) = self.clamped_bounds(
            a.x.min(b.x).min(c.x) - 1.0,
            a.y.min(b.y).min(c.y) - 1.0,
            a.x.max(b.x).max(c.x) + 1.0,
            a.y.max(b.y).max(c.y) + 1.0,
        );
        let edge = |from: Point, to: Point, p: Point| {
            let ex = to.x - from.x;
            let ey = to.y - from.y;
            let length = ex.hypot(ey).max(f32::EPSILON);
            ex.mul_add(p.y - from.y, -(ey * (p.x - from.x))) * orientation / length
        };
        for y in min_y..max_y {
            for x in min_x..max_x {
                let p = Point {
                    x: x as f32 + 0.5,
                    y: y as f32 + 0.5,
                };
                let distance = edge(a, b, p).min(edge(b, c, p)).min(edge(c, a, p));
                self.blend_coverage(x, y, color, (distance + 0.5).clamp(0.0, 1.0));
            }
        }
    }

    /// Clamps a bounding box to the clip and framebuffer, returning whole
    /// pixel indices as `(min_x, min_y, max_x, max_y)` with an exclusive max.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "bounds are clamped to the finite framebuffer before conversion"
    )]
    fn clamped_bounds(&self, left: f32, top: f32, right: f32, bottom: f32) -> (u32, u32, u32, u32) {
        let min_x = left.floor().max(self.clip.x).max(0.0);
        let min_y = top.floor().max(self.clip.y).max(0.0);
        let max_x = right
            .ceil()
            .min(self.clip.x + self.clip.width)
            .min(self.width as f32)
            .max(min_x);
        let max_y = bottom
            .ceil()
            .min(self.clip.y + self.clip.height)
            .min(self.height as f32)
            .max(min_y);
        (min_x as u32, min_y as u32, max_x as u32, max_y as u32)
    }

    /// Blends `color` into one pixel by `coverage` (0..=1); a zero-coverage
    /// pixel is left untouched.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "coverage is clamped to 0..=1 before it scales to an alpha byte"
    )]
    fn blend_coverage(&mut self, x: u32, y: u32, color: u32, coverage: f32) {
        if coverage <= 0.0 {
            return;
        }
        let index = y as usize * self.width as usize + x as usize;
        let alpha = (coverage * 255.0).round() as u8;
        self.pixels[index] = blend(self.pixels[index], color, alpha);
    }

    pub fn blend_mask(&mut self, x: i32, y: i32, width: u32, mask: &[u8], color: u32) {
        for (index, coverage) in mask.iter().copied().enumerate() {
            let glyph_x = i32::try_from(index % width as usize).unwrap_or(0) + x;
            let glyph_y = i32::try_from(index / width as usize).unwrap_or(0) + y;
            if glyph_x < 0
                || glyph_y < 0
                || glyph_x >= i32::try_from(self.width).unwrap_or(i32::MAX)
                || glyph_y >= i32::try_from(self.height).unwrap_or(i32::MAX)
                || (glyph_x as f32) < self.clip.x
                || (glyph_y as f32) < self.clip.y
                || (glyph_x as f32) >= self.clip.x + self.clip.width
                || (glyph_y as f32) >= self.clip.y + self.clip.height
            {
                continue;
            }
            let pixel_index = usize::try_from(glyph_y).unwrap_or(0) * self.width as usize
                + usize::try_from(glyph_x).unwrap_or(0);
            self.pixels[pixel_index] = blend(self.pixels[pixel_index], color, coverage);
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "chrome painting consumes the complete immutable UI snapshot"
)]
pub fn paint_chrome(
    canvas: &mut Canvas<'_>,
    layout: &ChromeLayout,
    tabs: &[Tab],
    active: TabId,
    editor: &AddressEditor,
    theme: ChromeTheme,
    hot: HitTarget,
    pressed: Option<HitTarget>,
    maximized: bool,
    drag: Option<(TabId, &[f32])>,
    text: &impl TextPainter,
) {
    let palette = Palette::new(theme);
    canvas.rect(
        Rect {
            x: 0.0,
            y: 0.0,
            width: layout.content.width,
            height: layout.chrome_height as f32,
        },
        palette.tab_strip,
    );
    let toolbar_top = layout.tab_strip_height;
    canvas.rect(
        Rect {
            x: 0.0,
            y: toolbar_top,
            width: layout.content.width,
            height: layout.chrome_height as f32 - toolbar_top,
        },
        palette.toolbar,
    );
    // One device pixel, not one CSS pixel: on a 2x display this is the same
    // hairline the rest of macOS uses. The strip line is painted before the
    // tabs so the active tab can sit on it without a seam.
    canvas.hairline(
        toolbar_top - 1.0,
        0.0,
        layout.content.width,
        palette.separator,
    );
    paint_tabs(
        canvas, layout, tabs, active, hot, pressed, drag, text, palette,
    );
    paint_window_controls(canvas, layout, hot, pressed, maximized, palette);
    paint_toolbar(canvas, layout, hot, pressed, palette);
    paint_address(canvas, layout, editor, hot, text, palette);
    canvas.hairline(
        layout.chrome_height as f32 - 1.0,
        0.0,
        layout.content.width,
        palette.separator,
    );
}

/// Overlay page scrollbar: a translucent track strip with a rounded thumb.
/// `hot`/`dragging` darken the thumb the way mainstream browsers do.
pub fn paint_scrollbar(
    canvas: &mut Canvas<'_>,
    geometry: &ScrollbarGeometry,
    hot: bool,
    dragging: bool,
    theme: ChromeTheme,
) {
    let (resting, active_color) = match theme {
        ChromeTheme::Light => (0x00c1_c4c9, 0x00a8_acb2),
        ChromeTheme::Dark => (0x004a_4d55, 0x005c_6068),
    };
    let color = if dragging || hot {
        active_color
    } else {
        resting
    };
    canvas.rounded_rect(geometry.thumb, geometry.thumb.width * 0.5, color);
}

#[allow(
    clippy::too_many_arguments,
    reason = "painting a tab strip with live drag state needs the full visual snapshot"
)]
fn paint_tabs(
    canvas: &mut Canvas<'_>,
    layout: &ChromeLayout,
    tabs: &[Tab],
    active: TabId,
    hot: HitTarget,
    pressed: Option<HitTarget>,
    drag: Option<(TabId, &[f32])>,
    text: &impl TextPainter,
    palette: Palette,
) {
    let Some((dragged, drag_offsets)) = drag else {
        for (tab, geometry) in tabs.iter().zip(&layout.tabs) {
            paint_one_tab(
                canvas, layout, tab, *geometry, 0.0, active, hot, pressed, false, text, palette,
            );
        }
        paint_new_tab_button(canvas, layout, hot, pressed, palette);
        return;
    };
    let offsets = |index: usize| drag_offsets.get(index).copied().unwrap_or(0.0);
    for (index, (tab, geometry)) in tabs.iter().zip(&layout.tabs).enumerate() {
        if tab.id == dragged {
            continue;
        }
        paint_one_tab(
            canvas,
            layout,
            tab,
            *geometry,
            offsets(index),
            active,
            hot,
            pressed,
            true,
            text,
            palette,
        );
    }
    if let Some((index, (tab, geometry))) = tabs
        .iter()
        .zip(&layout.tabs)
        .enumerate()
        .find(|(_, (tab, _))| tab.id == dragged)
    {
        paint_one_tab(
            canvas,
            layout,
            tab,
            *geometry,
            offsets(index),
            active,
            hot,
            pressed,
            true,
            text,
            palette,
        );
    }
    paint_new_tab_button(canvas, layout, hot, pressed, palette);
}

#[allow(
    clippy::too_many_arguments,
    reason = "one tab's full visual state is naturally wider than a handful of fields"
)]
fn paint_one_tab(
    canvas: &mut Canvas<'_>,
    layout: &ChromeLayout,
    tab: &Tab,
    geometry: TabGeometry,
    offset: f32,
    active: TabId,
    hot: HitTarget,
    pressed: Option<HitTarget>,
    dragging: bool,
    text: &impl TextPainter,
    palette: Palette,
) {
    let geometry = translate_tab_geometry(geometry, offset);
    let is_active = tab.id == active;
    let is_hot =
        !dragging && matches!(hot, HitTarget::Tab(id) | HitTarget::CloseTab(id) if id == tab.id);
    let is_pressed = !dragging
        && matches!(pressed, Some(HitTarget::Tab(id) | HitTarget::CloseTab(id)) if id == tab.id)
        && is_hot;
    let tab_pressed = is_pressed && matches!(pressed, Some(HitTarget::Tab(id)) if id == tab.id);
    let background = if is_active {
        palette.toolbar
    } else if tab_pressed {
        palette.tab_pressed
    } else if is_hot {
        palette.tab_hover
    } else {
        palette.tab_strip
    };
    canvas.top_rounded_rect(geometry.bounds, layout.tab_radius, background);
    let size = 13.0 * layout.scale;
    let mut text_x = geometry.bounds.x + 14.0 * layout.scale;
    let room_for_icon = geometry.bounds.width >= 88.0 * layout.scale;
    if tab.loading && room_for_icon {
        paint_loading_indicator(
            canvas,
            Point {
                x: text_x + 3.5 * layout.scale,
                y: geometry.bounds.y + geometry.bounds.height * 0.5,
            },
            layout.scale,
            palette.accent,
        );
        text_x += 18.0 * layout.scale;
    } else if room_for_icon {
        let scale = layout.scale;
        let y = geometry.bounds.y + geometry.bounds.height * 0.5;
        let color = if is_active {
            palette.text
        } else {
            palette.text_inactive
        };
        paint_tab_icon(canvas, tab, text_x, y, scale, color, background);
        text_x += 21.0 * scale;
    }
    let max_width = (geometry.close.x - text_x - 5.0 * layout.scale).max(0.0);
    let title = elide(&tab.title, max_width, size, text);
    let metrics = text.line_metrics(size);
    text.paint(
        canvas,
        &title,
        Point {
            x: text_x,
            y: centred_line_top(geometry.bounds, metrics),
        },
        size,
        if is_active {
            palette.text
        } else {
            palette.text_inactive
        },
    );
    if geometry.close.width > 0.0 {
        let close_hot = !dragging && matches!(hot, HitTarget::CloseTab(id) if id == tab.id);
        let close_pressed = close_hot && is_pressed;
        if close_hot || close_pressed {
            canvas.rounded_rect(
                geometry.close,
                geometry.close.width * 0.5,
                if close_pressed {
                    palette.tab_close_pressed
                } else {
                    palette.tab_close_hover
                },
            );
        }
        paint_close_icon(
            canvas,
            geometry.close,
            layout.scale,
            if close_pressed {
                0x00ff_ffff
            } else {
                palette.icon
            },
        );
    }
}

fn paint_tab_icon(
    canvas: &mut Canvas<'_>,
    tab: &Tab,
    text_x: f32,
    y: f32,
    scale: f32,
    color: u32,
    background: u32,
) {
    if let Some(icon) = &tab.favicon {
        let (image_width, image_height) = icon.dimensions();
        let slot = 16.0 * scale;
        let fit = (slot / image_width as f32).min(slot / image_height as f32);
        let width = image_width as f32 * fit;
        let height = image_height as f32 * fit;
        canvas.favicon(
            icon,
            Rect {
                x: text_x + (slot - width) * 0.5,
                y: y - height * 0.5,
                width,
                height,
            },
        );
        return;
    }
    // Small overlapping page outlines reserve a stable slot for the
    // loading indicator and distinguish internal pages from web tabs.
    if tab.address.starts_with("render://") {
        for (x, dy, tint) in [(0.0, 1.5, 0x001a_9587), (4.0, -1.5, 0x0036_62d9)] {
            canvas.rounded_rect(
                Rect {
                    x: text_x + x * scale,
                    y: y + (dy - 5.5) * scale,
                    width: 10.0 * scale,
                    height: 11.0 * scale,
                },
                3.0 * scale,
                tint,
            );
        }
    } else {
        let page = Rect {
            x: text_x,
            y: y - 6.5 * scale,
            width: 11.0 * scale,
            height: 13.0 * scale,
        };
        canvas.rounded_rect(page, 2.5 * scale, color);
        canvas.rounded_rect(page.inset(1.3 * scale), 1.4 * scale, background);
        for dy in [-2.0, 1.0] {
            canvas.line(
                Point {
                    x: text_x + 3.0 * scale,
                    y: y + dy * scale,
                },
                Point {
                    x: text_x + 8.0 * scale,
                    y: y + dy * scale,
                },
                scale,
                color,
            );
        }
    }
}

fn paint_loading_indicator(canvas: &mut Canvas<'_>, center: Point, scale: f32, color: u32) {
    let radius = 3.4 * scale;
    let start = 0.35_f32;
    let end = std::f32::consts::TAU - 1.05_f32;
    let segments = 18;
    let on_arc = |angle: f32| Point {
        x: angle.cos().mul_add(radius, center.x),
        y: angle.sin().mul_add(radius, center.y),
    };
    for segment in 0..segments {
        let first = start + (end - start) * segment as f32 / segments as f32;
        let second = start + (end - start) * (segment + 1) as f32 / segments as f32;
        canvas.line(on_arc(first), on_arc(second), 1.3 * scale, color);
    }
}

fn translate_tab_geometry(geometry: TabGeometry, offset: f32) -> TabGeometry {
    if offset == 0.0 {
        return geometry;
    }
    TabGeometry {
        id: geometry.id,
        bounds: Rect {
            x: geometry.bounds.x + offset,
            ..geometry.bounds
        },
        close: Rect {
            x: geometry.close.x + offset,
            ..geometry.close
        },
    }
}

fn paint_new_tab_button(
    canvas: &mut Canvas<'_>,
    layout: &ChromeLayout,
    hot: HitTarget,
    pressed: Option<HitTarget>,
    palette: Palette,
) {
    let plus = layout.new_tab;
    if hot == HitTarget::NewTab {
        let is_pressed = pressed == Some(HitTarget::NewTab);
        canvas.rounded_rect(
            plus,
            7.0 * layout.scale,
            if is_pressed {
                palette.tab_pressed
            } else {
                palette.tab_hover
            },
        );
    }
    let center = Point {
        x: plus.x + plus.width * 0.5,
        y: plus.y + plus.height * 0.5,
    };
    canvas.line(
        Point {
            x: center.x - 6.0 * layout.scale,
            y: center.y,
        },
        Point {
            x: center.x + 6.0 * layout.scale,
            y: center.y,
        },
        1.4 * layout.scale,
        palette.icon,
    );
    canvas.line(
        Point {
            x: center.x,
            y: center.y - 6.0 * layout.scale,
        },
        Point {
            x: center.x,
            y: center.y + 6.0 * layout.scale,
        },
        1.4 * layout.scale,
        palette.icon,
    );
}

fn paint_window_controls(
    canvas: &mut Canvas<'_>,
    layout: &ChromeLayout,
    hot: HitTarget,
    pressed: Option<HitTarget>,
    maximized: bool,
    palette: Palette,
) {
    if layout.control_style.is_native_macos() {
        // The platform composites the real traffic lights after our opaque
        // client frame. Never draw a duplicate or fake their outer corners.
        return;
    }
    if layout.control_style.is_traffic_lights() {
        let group_hot = matches!(hot, HitTarget::WindowControl(_));
        for geometry in &layout.window_controls {
            let is_hot = hot == HitTarget::WindowControl(geometry.control);
            let is_pressed = is_hot && pressed == Some(HitTarget::WindowControl(geometry.control));
            let base = traffic_light_color(geometry.control);
            let color = if is_pressed {
                blend(base, 0x0000_0000, 45)
            } else {
                base
            };
            let diameter = 12.0 * layout.scale;
            let circle = Rect {
                x: geometry.bounds.x + (geometry.bounds.width - diameter) * 0.5,
                y: geometry.bounds.y + (geometry.bounds.height - diameter) * 0.5,
                width: diameter,
                height: diameter,
            };
            canvas.rounded_rect(circle, diameter * 0.5, color);
            if group_hot {
                paint_traffic_light_glyph(
                    canvas,
                    circle,
                    geometry.control,
                    blend(base, 0x0000_0000, 150),
                );
            }
        }
        return;
    }
    for geometry in &layout.window_controls {
        let is_hot = hot == HitTarget::WindowControl(geometry.control);
        let is_pressed = is_hot && pressed == Some(HitTarget::WindowControl(geometry.control));
        if is_hot {
            canvas.rect(
                geometry.bounds,
                if is_pressed {
                    palette.button_pressed
                } else if geometry.control == WindowControl::Close {
                    palette.close_hover
                } else {
                    palette.button_hover
                },
            );
        }
        let icon_color = if is_hot && geometry.control == WindowControl::Close {
            0x00ff_ffff
        } else {
            palette.icon
        };
        paint_window_control_icon(canvas, *geometry, layout.scale, maximized, icon_color);
    }
}

const fn traffic_light_color(control: WindowControl) -> u32 {
    match control {
        WindowControl::Close => 0x00ff_5f57,
        WindowControl::Minimize => 0x00fe_bc2e,
        WindowControl::MaximizeRestore => 0x0028_c840,
    }
}

/// Symbols inside the traffic lights only appear while the pointer is over
/// the group, matching macOS. They are darker shades of each light rather than
/// a separate colour so the dots keep their native weight.
fn paint_traffic_light_glyph(
    canvas: &mut Canvas<'_>,
    circle: Rect,
    control: WindowControl,
    color: u32,
) {
    let center = Point {
        x: circle.x + circle.width * 0.5,
        y: circle.y + circle.height * 0.5,
    };
    let scale = circle.width / 12.0;
    let line = 1.1 * scale;
    match control {
        WindowControl::Close => {
            let arm = 2.6 * scale;
            canvas.line(
                Point {
                    x: center.x - arm,
                    y: center.y - arm,
                },
                Point {
                    x: center.x + arm,
                    y: center.y + arm,
                },
                line,
                color,
            );
            canvas.line(
                Point {
                    x: center.x + arm,
                    y: center.y - arm,
                },
                Point {
                    x: center.x - arm,
                    y: center.y + arm,
                },
                line,
                color,
            );
        }
        WindowControl::Minimize => canvas.line(
            Point {
                x: center.x - 3.2 * scale,
                y: center.y,
            },
            Point {
                x: center.x + 3.2 * scale,
                y: center.y,
            },
            line,
            color,
        ),
        WindowControl::MaximizeRestore => {
            let tip = 3.0 * scale;
            let base = 0.5 * scale;
            canvas.fill_triangle(
                Point {
                    x: center.x - tip,
                    y: center.y - tip,
                },
                Point {
                    x: center.x - base,
                    y: center.y - tip,
                },
                Point {
                    x: center.x - tip,
                    y: center.y - base,
                },
                color,
            );
            canvas.fill_triangle(
                Point {
                    x: center.x + tip,
                    y: center.y + tip,
                },
                Point {
                    x: center.x + base,
                    y: center.y + tip,
                },
                Point {
                    x: center.x + tip,
                    y: center.y + base,
                },
                color,
            );
        }
    }
}

fn paint_window_control_icon(
    canvas: &mut Canvas<'_>,
    geometry: WindowControlGeometry,
    scale: f32,
    maximized: bool,
    color: u32,
) {
    // Snap the outer bounds first. A one-pixel stroke then falls on pixel
    // centres at 100% and 125%, even with a fractional button centre.
    let size = (10.0 * scale).round().max(6.0);
    let weight = scale.round().max(1.0);
    let left = (geometry.bounds.x + (geometry.bounds.width - size) * 0.5).round();
    let top = (geometry.bounds.y + (geometry.bounds.height - size) * 0.5).round();
    match geometry.control {
        WindowControl::Minimize => canvas.rect(
            Rect {
                x: left,
                y: top + ((size - weight) * 0.5).round(),
                width: size,
                height: weight,
            },
            color,
        ),
        WindowControl::MaximizeRestore => {
            let offset = if maximized {
                (2.0 * scale).round()
            } else {
                0.0
            };
            let half = (size - offset) * 0.5;
            let radius = (1.5 * scale).clamp(1.0, half);
            let inset = half - radius;
            let distance = |x: f32, y: f32| {
                let dx = x.abs() - inset;
                let dy = y.abs() - inset;
                dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius
            };
            let outline = |d: f32| d.max(-d - weight);
            let (x0, y0, x1, y1) = canvas.clamped_bounds(left, top, left + size, top + size);
            for y in y0..y1 {
                for x in x0..x1 {
                    let dx = x as f32 + 0.5 - left - half;
                    let dy = y as f32 + 0.5 - top - half;
                    let front = distance(dx, dy - offset);
                    let mut edge = outline(front);
                    if maximized {
                        // The front pane occludes the back outline, including
                        // through its empty centre. Keep the hover fill intact.
                        let back = distance(dx - offset, dy);
                        edge = edge.min(outline(back).max(-front));
                    }
                    canvas.blend_coverage(x, y, color, (0.5 - edge).clamp(0.0, 1.0));
                }
            }
        }
        WindowControl::Close => {
            let stroke = scale.max(1.0);
            let start = stroke * 0.5;
            let end = size - start;
            let point = |x, y| Point {
                x: left + x,
                y: top + y,
            };
            canvas.line(point(start, start), point(end, end), stroke, color);
            canvas.line(point(start, end), point(end, start), stroke, color);
        }
    }
}

fn paint_toolbar(
    canvas: &mut Canvas<'_>,
    layout: &ChromeLayout,
    hot: HitTarget,
    pressed: Option<HitTarget>,
    palette: Palette,
) {
    for button in &layout.buttons {
        let enabled = layout.toolbar_button_enabled(button.button);
        let is_hot = enabled && hot == HitTarget::Toolbar(button.button);
        if is_hot {
            canvas.rounded_rect(
                button.bounds,
                button.bounds.height * 0.5,
                if pressed == Some(HitTarget::Toolbar(button.button)) {
                    palette.button_pressed
                } else {
                    palette.button_hover
                },
            );
        }
        paint_toolbar_icon(
            canvas,
            *button,
            layout.scale,
            if enabled {
                palette.icon
            } else {
                palette.icon_disabled
            },
        );
    }
}

fn paint_address(
    canvas: &mut Canvas<'_>,
    layout: &ChromeLayout,
    editor: &AddressEditor,
    hot: HitTarget,
    text: &impl TextPainter,
    palette: Palette,
) {
    let radius = layout.address.height * 0.5;
    if editor.is_focused() {
        let border = (1.5 * layout.scale).max(2.0);
        canvas.rounded_rect(layout.address, radius, palette.accent);
        canvas.rounded_rect(
            layout.address.inset(border),
            (radius - border).max(0.0),
            palette.address_focused,
        );
    } else {
        // A one-device-pixel border keeps the field distinct from the toolbar
        // at both 1x and 2x without the heavy browser-style outline.
        canvas.rounded_rect(layout.address, radius, palette.address_border);
        canvas.rounded_rect(
            layout.address.inset(1.0),
            (radius - 1.0).max(0.0),
            if hot == HitTarget::AddressBar {
                palette.address_hover
            } else {
                palette.address
            },
        );
    }
    let clip = Rect {
        x: layout.address.x + 4.0 * layout.scale,
        y: layout.address.y + 2.0 * layout.scale,
        width: (layout.address.width - 8.0 * layout.scale).max(0.0),
        height: (layout.address.height - 4.0 * layout.scale).max(0.0),
    };
    canvas.with_clip(clip, |canvas| {
        paint_address_contents(canvas, layout, editor, text, palette);
    });
}

fn paint_address_contents(
    canvas: &mut Canvas<'_>,
    layout: &ChromeLayout,
    editor: &AddressEditor,
    text: &impl TextPainter,
    palette: Palette,
) {
    let geometry = address_text_geometry(layout, editor, text);
    let size = geometry.size;
    let text_x = geometry.base_x;
    let metrics = text.line_metrics(size);
    let line_top = centred_line_top(layout.address, metrics);
    if !editor.is_focused() && matches!(editor.text(), "" | "render://home" | "about:home") {
        let prompt = if cfg!(target_os = "macos") {
            "搜索或输入网址     ⌘ L"
        } else {
            "搜索或输入网址     Ctrl + L"
        };
        text.paint(
            canvas,
            prompt,
            Point {
                x: text_x + 4.0 * layout.scale,
                y: line_top,
            },
            size,
            palette.text_inactive,
        );
        return;
    }
    let cursor_prefix = &editor.text()[..editor.cursor()];
    let cursor_width = text.measure(cursor_prefix, size);
    let offset = geometry.offset;
    if let Some((start, end)) = editor.selection() {
        let prefix = text.measure(&editor.text()[..start], size);
        let selection = text.measure(&editor.text()[start..end], size);
        canvas.rounded_rect(
            Rect {
                x: text_x + offset + prefix,
                y: line_top,
                width: selection,
                height: metrics.line_height(),
            },
            3.0 * layout.scale,
            palette.selection,
        );
    }
    text.paint(
        canvas,
        editor.text(),
        Point {
            x: text_x + offset,
            y: line_top,
        },
        size,
        palette.text,
    );
    if editor.is_focused() {
        let cursor_x = text_x + offset + cursor_width;
        canvas.rect(
            Rect {
                x: cursor_x,
                y: line_top + layout.scale,
                width: layout.scale.max(1.0),
                height: (metrics.line_height() - 2.0 * layout.scale).max(1.0),
            },
            palette.accent,
        );
        if !editor.preedit().is_empty() {
            text.paint(
                canvas,
                editor.preedit(),
                Point {
                    x: cursor_x,
                    y: line_top,
                },
                size,
                palette.text,
            );
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct AddressTextGeometry {
    base_x: f32,
    offset: f32,
    size: f32,
}

fn address_text_geometry(
    layout: &ChromeLayout,
    editor: &AddressEditor,
    text: &impl TextPainter,
) -> AddressTextGeometry {
    let size = 13.0 * layout.scale;
    let base_x = layout.address.x + 12.0 * layout.scale;
    let available = (layout.address.width - 24.0 * layout.scale).max(0.0);
    let cursor_width = text.measure(&editor.text()[..editor.cursor()], size);
    let full_width = text.measure(editor.text(), size);
    let offset = if cursor_width > available - 8.0 * layout.scale {
        available - cursor_width - 8.0 * layout.scale
    } else if full_width > available {
        0.0
    } else {
        (available - full_width).min(0.0)
    };
    AddressTextGeometry {
        base_x,
        offset,
        size,
    }
}

/// Maps a physical pointer x-coordinate to the nearest UTF-8 character boundary.
/// The calculation shares the exact font metrics and horizontal scrolling used by painting.
#[must_use]
pub fn address_index_at_x(
    layout: &ChromeLayout,
    editor: &AddressEditor,
    pointer_x: f32,
    text: &impl TextPainter,
) -> usize {
    let geometry = address_text_geometry(layout, editor, text);
    let local_x = pointer_x - geometry.base_x - geometry.offset;
    if local_x <= 0.0 {
        return 0;
    }
    let mut previous_offset = 0;
    let mut previous_width: f32 = 0.0;
    for (offset, character) in editor.text().char_indices() {
        let next_offset = offset + character.len_utf8();
        // The native text painter advances by individual glyph widths.
        // Do not remeasure the entire prefix on every pointer move.
        let next_width =
            previous_width + text.measure(&editor.text()[offset..next_offset], geometry.size);
        if local_x < previous_width.midpoint(next_width) {
            return previous_offset;
        }
        previous_offset = next_offset;
        previous_width = next_width;
    }
    editor.text().len()
}

/// Paints the address context menu over the already composed chrome and page.
pub fn paint_address_context_menu(
    canvas: &mut Canvas<'_>,
    menu: &AddressContextMenu,
    theme: ChromeTheme,
    pointer: Point,
    text: &impl TextPainter,
) {
    let palette = Palette::new(theme);
    let scale = menu.scale;
    canvas.rounded_rect(
        Rect {
            x: menu.bounds.x + 2.0 * scale,
            y: menu.bounds.y + 3.0 * scale,
            ..menu.bounds
        },
        8.0 * scale,
        palette.menu_shadow,
    );
    canvas.rounded_rect(menu.bounds, 8.0 * scale, palette.menu_border);
    canvas.rounded_rect(
        menu.bounds.inset(1.0 * scale),
        7.0 * scale,
        palette.menu_background,
    );
    let font_size = 13.0 * scale;
    let metrics = text.line_metrics(font_size);
    for item in &menu.items {
        if item.enabled && item.bounds.contains(pointer) {
            canvas.rounded_rect(item.bounds, 4.0 * scale, palette.menu_hover);
        }
        let color = if !item.enabled {
            palette.menu_disabled
        } else if item.bounds.contains(pointer) {
            0x00ff_ffff
        } else {
            palette.text
        };
        let label_top = centred_line_top(item.bounds, metrics);
        let label = address_command_label(item.command);
        text.paint(
            canvas,
            label,
            Point {
                x: item.bounds.x + 10.0 * scale,
                y: label_top,
            },
            font_size,
            color,
        );
        let shortcut = address_command_shortcut(item.command);
        if !shortcut.is_empty() {
            let shortcut_width = text.measure(shortcut, font_size);
            text.paint(
                canvas,
                shortcut,
                Point {
                    x: item.bounds.x + item.bounds.width - shortcut_width - 10.0 * scale,
                    y: label_top,
                },
                font_size,
                color,
            );
        }
        if matches!(item.command, AddressCommand::Redo | AddressCommand::Delete) {
            canvas.hairline(
                item.bounds.y + item.bounds.height + 2.5 * scale,
                menu.bounds.x + 8.0 * scale,
                menu.bounds.width - 16.0 * scale,
                palette.menu_separator,
            );
        }
    }
}

const fn address_command_label(command: AddressCommand) -> &'static str {
    match command {
        AddressCommand::Undo => "Undo",
        AddressCommand::Redo => "Redo",
        AddressCommand::Cut => "Cut",
        AddressCommand::Copy => "Copy",
        AddressCommand::Paste => "Paste",
        AddressCommand::Delete => "Delete",
        AddressCommand::SelectAll => "Select all",
    }
}

const fn address_command_shortcut(command: AddressCommand) -> &'static str {
    // Native menu glyphs on macOS; accelerator text elsewhere.
    if cfg!(target_os = "macos") {
        match command {
            AddressCommand::Undo => "⌘Z",
            AddressCommand::Redo => "⇧⌘Z",
            AddressCommand::Cut => "⌘X",
            AddressCommand::Copy => "⌘C",
            AddressCommand::Paste => "⌘V",
            AddressCommand::Delete => "",
            AddressCommand::SelectAll => "⌘A",
        }
    } else {
        match command {
            AddressCommand::Undo => "Ctrl+Z",
            AddressCommand::Redo => "Ctrl+Y",
            AddressCommand::Cut => "Ctrl+X",
            AddressCommand::Copy => "Ctrl+C",
            AddressCommand::Paste => "Ctrl+V",
            AddressCommand::Delete => "",
            AddressCommand::SelectAll => "Ctrl+A",
        }
    }
}

fn paint_close_icon(canvas: &mut Canvas<'_>, rect: Rect, scale: f32, color: u32) {
    let inset = rect.width * 0.3;
    canvas.line(
        Point {
            x: rect.x + inset,
            y: rect.y + inset,
        },
        Point {
            x: rect.x + rect.width - inset,
            y: rect.y + rect.height - inset,
        },
        1.25 * scale,
        color,
    );
    canvas.line(
        Point {
            x: rect.x + rect.width - inset,
            y: rect.y + inset,
        },
        Point {
            x: rect.x + inset,
            y: rect.y + rect.height - inset,
        },
        1.25 * scale,
        color,
    );
}

#[allow(
    clippy::too_many_lines,
    reason = "small vector icons are easiest to audit as one exhaustive match"
)]
fn paint_toolbar_icon(canvas: &mut Canvas<'_>, geometry: ButtonGeometry, scale: f32, color: u32) {
    let bounds = geometry.bounds;
    let center = Point {
        x: bounds.x + bounds.width * 0.5,
        y: bounds.y + bounds.height * 0.5,
    };
    let line = 1.5 * scale;
    match geometry.button {
        ToolbarButton::Back | ToolbarButton::Forward => {
            // `direction` is where the arrow points: -1 for Back, +1 for
            // Forward. The head's tip sits at the shaft's end in that direction
            // and its wings trail behind the tip.
            let direction = if geometry.button == ToolbarButton::Back {
                -1.0
            } else {
                1.0
            };
            let tail = Point {
                x: center.x - 7.0 * direction * scale,
                y: center.y,
            };
            let tip = Point {
                x: center.x + 7.0 * direction * scale,
                y: center.y,
            };
            canvas.line(tail, tip, line, color);
            canvas.line(
                tip,
                Point {
                    x: center.x + direction * scale,
                    y: center.y - 5.5 * scale,
                },
                line,
                color,
            );
            canvas.line(
                tip,
                Point {
                    x: center.x + direction * scale,
                    y: center.y + 5.5 * scale,
                },
                line,
                color,
            );
        }
        ToolbarButton::Reload => {
            // A clockwise arc open on the right, with a solid head at its
            // upper-right end pointing along the direction of travel.
            let radius = 6.8 * scale;
            let start = 0.5_f32;
            let end = std::f32::consts::TAU - 0.5_f32;
            let segments = 40;
            let on_arc = |angle: f32| Point {
                x: angle.cos().mul_add(radius, center.x),
                y: angle.sin().mul_add(radius, center.y),
            };
            for segment in 0..segments {
                let first = start + (end - start) * segment as f32 / segments as f32;
                let second = start + (end - start) * (segment + 1) as f32 / segments as f32;
                canvas.line(on_arc(first), on_arc(second), line, color);
            }
            let tangent = Point {
                x: -end.sin(),
                y: end.cos(),
            };
            let normal = Point {
                x: end.cos(),
                y: end.sin(),
            };
            let arc_end = on_arc(end);
            let tip = Point {
                x: tangent.x.mul_add(3.2 * scale, arc_end.x),
                y: tangent.y.mul_add(3.2 * scale, arc_end.y),
            };
            let base = Point {
                x: tangent.x.mul_add(-1.2 * scale, arc_end.x),
                y: tangent.y.mul_add(-1.2 * scale, arc_end.y),
            };
            let wing_a = Point {
                x: normal.x.mul_add(3.6 * scale, base.x),
                y: normal.y.mul_add(3.6 * scale, base.y),
            };
            let wing_b = Point {
                x: normal.x.mul_add(-3.6 * scale, base.x),
                y: normal.y.mul_add(-3.6 * scale, base.y),
            };
            canvas.fill_triangle(tip, wing_a, wing_b, color);
        }
        ToolbarButton::Menu => {
            for dy in [-5.5, 0.0, 5.5] {
                let y = center.y + dy * scale;
                let radius = 1.55 * scale;
                canvas.rounded_rect(
                    Rect {
                        x: center.x - radius,
                        y: y - radius,
                        width: 2.0 * radius,
                        height: 2.0 * radius,
                    },
                    radius,
                    color,
                );
            }
        }
        ToolbarButton::Home => {
            canvas.line(
                Point {
                    x: center.x - 8.0 * scale,
                    y: center.y,
                },
                Point {
                    x: center.x,
                    y: center.y - 7.0 * scale,
                },
                line,
                color,
            );
            canvas.line(
                Point {
                    x: center.x,
                    y: center.y - 7.0 * scale,
                },
                Point {
                    x: center.x + 8.0 * scale,
                    y: center.y,
                },
                line,
                color,
            );
            canvas.line(
                Point {
                    x: center.x - 6.0 * scale,
                    y: center.y - 1.0 * scale,
                },
                Point {
                    x: center.x - 6.0 * scale,
                    y: center.y + 8.0 * scale,
                },
                line,
                color,
            );
            canvas.line(
                Point {
                    x: center.x - 6.0 * scale,
                    y: center.y + 8.0 * scale,
                },
                Point {
                    x: center.x + 6.0 * scale,
                    y: center.y + 8.0 * scale,
                },
                line,
                color,
            );
            canvas.line(
                Point {
                    x: center.x + 6.0 * scale,
                    y: center.y + 8.0 * scale,
                },
                Point {
                    x: center.x + 6.0 * scale,
                    y: center.y - 1.0 * scale,
                },
                line,
                color,
            );
        }
    }
}

/// Geometry of the page-content scrollbar for one frame. `None` when the
/// content does not overflow the viewport (nothing to scroll, nothing drawn).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarGeometry {
    pub track: Rect,
    pub thumb: Rect,
}

/// Scrollbar metrics: an overlay strip on the content's right edge whose
/// thumb length reflects the viewport/content ratio and whose position maps
/// the scroll offset through the remaining travel.
#[must_use]
pub fn scrollbar_geometry(
    content: Rect,
    content_height: f32,
    viewport_height: f32,
    scroll_y: f32,
    scale: f32,
) -> Option<ScrollbarGeometry> {
    let max_scroll = content_height - viewport_height;
    if !(max_scroll > 0.0 && content.height > 0.0) {
        return None;
    }
    let width = 11.0 * scale;
    let margin = 2.0 * scale;
    let track = Rect {
        x: content.x + content.width - width,
        y: content.y,
        width,
        height: content.height,
    };
    let travel = track.height - margin * 2.0;
    let thumb_height =
        (viewport_height / content_height * travel).clamp(24.0 * scale, travel.max(0.0));
    let scroll_ratio = (scroll_y / max_scroll).clamp(0.0, 1.0);
    let thumb_y = track.y + margin + scroll_ratio * (travel - thumb_height);
    Some(ScrollbarGeometry {
        track,
        thumb: Rect {
            x: track.x + margin,
            y: thumb_y,
            width: track.width - margin * 2.0,
            height: thumb_height,
        },
    })
}

/// Inverse mapping for thumb dragging: the thumb follows the pointer while
/// preserving the grab offset inside it, and the scroll offset follows the
/// thumb through the track's travel.
#[must_use]
pub fn scrollbar_scroll_offset(
    geometry: &ScrollbarGeometry,
    pointer_y: f32,
    grab_offset: f32,
    content_height: f32,
    viewport_height: f32,
    scale: f32,
) -> f32 {
    let max_scroll = (content_height - viewport_height).max(0.0);
    if max_scroll <= 0.0 {
        return 0.0;
    }
    let margin = 2.0 * scale;
    let travel = geometry.track.height - margin * 2.0 - geometry.thumb.height;
    // A thumb as tall as the track has no travel to map, and a degenerate
    // geometry must not yield a NaN offset.
    if travel.is_nan() || travel <= 0.0 {
        return 0.0;
    }
    let thumb_y = pointer_y - grab_offset;
    let ratio = ((thumb_y - (geometry.track.y + margin)) / travel).clamp(0.0, 1.0);
    ratio * max_scroll
}

fn elide(text_value: &str, max_width: f32, size: f32, text: &impl TextPainter) -> String {
    if text.measure(text_value, size) <= max_width {
        return text_value.to_owned();
    }
    let mut width = text.measure("…", size);
    if width > max_width {
        return String::new();
    }
    let mut result = String::new();
    for character in text_value.chars() {
        width += text.measure(character.encode_utf8(&mut [0; 4]), size);
        if width > max_width {
            break;
        }
        result.push(character);
    }
    result.push('…');
    result
}

#[derive(Clone, Copy)]
struct Palette {
    tab_strip: u32,
    toolbar: u32,
    tab_hover: u32,
    tab_pressed: u32,
    button_hover: u32,
    button_pressed: u32,
    address: u32,
    address_hover: u32,
    address_focused: u32,
    address_border: u32,
    text: u32,
    text_inactive: u32,
    icon: u32,
    icon_disabled: u32,
    accent: u32,
    selection: u32,
    separator: u32,
    close_hover: u32,
    tab_close_hover: u32,
    tab_close_pressed: u32,
    menu_background: u32,
    menu_border: u32,
    menu_hover: u32,
    menu_disabled: u32,
    menu_shadow: u32,
    menu_separator: u32,
}

impl Palette {
    const fn new(theme: ChromeTheme) -> Self {
        match theme {
            ChromeTheme::Light => Self {
                // macOS light-mode window chrome: cool toolbar, slightly
                // darker tab well, system blue accent.
                tab_strip: 0x00e0_e8f6,
                toolbar: 0x00f6_f7f9,
                tab_hover: 0x00dd_e0e6,
                tab_pressed: 0x00d2_d6dd,
                button_hover: 0x00e4_e7ec,
                button_pressed: 0x00d7_dbe2,
                address: 0x00ff_ffff,
                address_hover: 0x00f2_f6ff,
                address_focused: 0x00ff_ffff,
                address_border: 0x00d2_dcea,
                text: 0x001d_1d1f,
                text_inactive: 0x005e_6167,
                icon: 0x004b_5058,
                icon_disabled: 0x00a8_adb6,
                accent: 0x0000_7aff,
                selection: 0x00b3_d7ff,
                separator: 0x00d0_d4da,
                close_hover: 0x00ff_5f57,
                tab_close_hover: 0x00d5_d8de,
                tab_close_pressed: 0x00ff_5f57,
                menu_background: 0x00ff_ffff,
                menu_border: 0x00c9_cdd5,
                menu_hover: 0x0000_7aff,
                menu_disabled: 0x0093_98a3,
                menu_shadow: 0x006e_727a,
                menu_separator: 0x00e2_e4e8,
            },
            ChromeTheme::Dark => Self {
                tab_strip: 0x0012_1a28,
                toolbar: 0x0020_2a3b,
                tab_hover: 0x003a_3a3c,
                tab_pressed: 0x0048_484a,
                button_hover: 0x003a_3a3c,
                button_pressed: 0x0048_484a,
                address: 0x0013_1b29,
                address_hover: 0x0024_2426,
                address_focused: 0x001a_1a1c,
                address_border: 0x003d_3d40,
                text: 0x00f5_f5f7,
                text_inactive: 0x00a9_adb5,
                icon: 0x00c7_c7cc,
                icon_disabled: 0x005b_5f68,
                accent: 0x000a_84ff,
                selection: 0x003b_5f8a,
                separator: 0x003a_3a3c,
                close_hover: 0x00ff_5f57,
                tab_close_hover: 0x0048_484a,
                tab_close_pressed: 0x00ff_5f57,
                menu_background: 0x002b_2e35,
                menu_border: 0x004b_505b,
                menu_hover: 0x000a_84ff,
                menu_disabled: 0x007d_828c,
                menu_shadow: 0x000c_0d0f,
                menu_separator: 0x003d_3d40,
            },
        }
    }
}

/// Accent used for focus indicators in both the browser chrome and focused
/// page controls. Keeping this in one place prevents the page caret from
/// becoming unreadable when the native theme changes.
#[must_use]
pub const fn focus_accent(theme: ChromeTheme) -> u32 {
    match theme {
        ChromeTheme::Light => 0x0000_7aff,
        ChromeTheme::Dark => 0x000a_84ff,
    }
}

fn blend(background: u32, foreground: u32, alpha: u8) -> u32 {
    let alpha = u32::from(alpha);
    let inverse = 255 - alpha;
    let channel = |shift: u32| {
        let back = (background >> shift) & 0xff_u32;
        let front = (foreground >> shift) & 0xff_u32;
        (front * alpha + back * inverse + 127) / 255
    };
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::float_cmp,
        reason = "test window and chrome coordinates are small finite physical pixels"
    )]

    #[test]
    fn tab_favicon_paints_real_pixels_with_alpha_and_clip() {
        let mut tabs = crate::model::TabModel::new("Icon", "https://example.test/");
        let id = tabs.active_id();
        let icon = crate::favicon::Favicon::from_pixels(
            2,
            2,
            vec![
                render_core::paint::Color::rgb(255, 0, 0),
                render_core::paint::Color::TRANSPARENT,
                render_core::paint::Color::rgba(0, 255, 0, 128),
                render_core::paint::Color::rgb(0, 0, 255),
            ],
        )
        .expect("valid icon");
        tabs.set_favicon(id, Some(std::sync::Arc::new(icon)));
        let mut pixels = vec![0x00ff_ffff; 32 * 32];
        let mut canvas = super::Canvas::new(&mut pixels, 32, 32);
        super::paint_tab_icon(&mut canvas, tabs.active(), 8.0, 16.0, 1.0, 0, 0x00ff_ffff);
        assert_eq!(pixels[9 * 32 + 9], 0x00ff_0000);
        assert_eq!(pixels[9 * 32 + 21], 0x00ff_ffff);
        assert_eq!(pixels[21 * 32 + 9], 0x007f_ff7f);
        assert_eq!(pixels[21 * 32 + 21], 0x0000_00ff);
        assert_eq!(pixels[2 * 32 + 2], 0x00ff_ffff);
    }

    use std::time::Duration;

    use super::{
        AddressClickTracker, AddressContextMenu, ButtonGeometry, Canvas, ChromeLayout, ChromeTheme,
        HitTarget, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, Point, Rect, TabDrag, TextLineMetrics,
        TextPainter, TitleBarClickTracker, TitleBarGesture, ToolbarButton, WindowAction,
        WindowControl, WindowControlStyle, address_command_shortcut, address_index_at_x,
        centred_line_top, paint_chrome, paint_toolbar_icon,
    };
    use crate::editor::{AddressCommand, AddressEditor};
    use crate::model::{TabIntent, TabModel};

    struct FixedText;

    impl TextPainter for FixedText {
        fn measure(&self, text: &str, size: f32) -> f32 {
            text.chars().count() as f32 * size
        }

        fn paint(
            &self,
            _canvas: &mut Canvas<'_>,
            _text: &str,
            _origin: Point,
            _size: f32,
            _color: u32,
        ) {
        }
    }

    #[test]
    fn canvas_clip_limits_paint_to_the_requested_rectangle() {
        let mut pixels = [0_u32; 4];
        let mut canvas = Canvas::new(&mut pixels, 4, 1);
        canvas.with_clip(
            Rect {
                x: 1.0,
                y: 0.0,
                width: 2.0,
                height: 1.0,
            },
            |canvas| {
                canvas.rect(
                    Rect {
                        x: 0.0,
                        y: 0.0,
                        width: 4.0,
                        height: 1.0,
                    },
                    7,
                );
            },
        );

        assert_eq!(pixels, [0, 7, 7, 0]);
    }

    #[test]
    fn reload_icon_draws_arrowhead_beyond_the_arc_end() {
        const SIZE: u32 = 32;
        const BACKGROUND: u32 = 0xFF_FAFAFA;
        const ICON: u32 = 0xFF_202124;
        let mut pixels = [BACKGROUND; (SIZE * SIZE) as usize];
        let mut canvas = Canvas::new(&mut pixels, SIZE, SIZE);
        paint_toolbar_icon(
            &mut canvas,
            ButtonGeometry {
                button: ToolbarButton::Reload,
                bounds: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: SIZE as f32,
                    height: SIZE as f32,
                },
            },
            1.0,
            ICON,
        );
        let colored = |x: u32, y: u32| pixels[(y * SIZE + x) as usize] != BACKGROUND;
        // The solid head sits on the arc end and points into the arc gap.
        assert!(colored(22, 14), "missing arrowhead body");
        // Both wings of the head are drawn.
        assert!(colored(18, 13), "missing inward arrowhead wing");
        assert!(colored(23, 11), "missing outward arrowhead wing");
    }

    #[test]
    fn forward_button_is_hidden_until_the_page_can_go_forward() {
        let tabs = TabModel::new("One", "about:home");
        let mut layout = ChromeLayout::new(1_000, 700, 1.0, tabs.tabs());
        let has_forward = |layout: &ChromeLayout| {
            layout
                .buttons
                .iter()
                .any(|button| button.button == ToolbarButton::Forward)
        };
        let bounds_of = |layout: &ChromeLayout, kind: ToolbarButton| {
            layout
                .buttons
                .iter()
                .find(|button| button.button == kind)
                .expect("toolbar button")
                .bounds
        };
        assert!(
            has_forward(&layout),
            "a fresh layout shows forward by default"
        );
        let reload_shown = bounds_of(&layout, ToolbarButton::Reload).x;
        let address_shown = layout.address;

        // A fresh page has no forward entry: the button is gone, and Reload,
        // Home and the address bar close up into its slot.
        layout.set_forward_available(false);
        assert!(!has_forward(&layout));
        assert!(bounds_of(&layout, ToolbarButton::Reload).x < reload_shown);
        assert!(layout.address.x < address_shown.x);
        assert!(layout.address.width > address_shown.width);

        // After going back, forward has an entry: the button returns and the
        // toolbar re-opens at its original positions.
        layout.set_forward_available(true);
        assert!(has_forward(&layout));
        assert!((bounds_of(&layout, ToolbarButton::Reload).x - reload_shown).abs() < 1e-3);
        assert_eq!(layout.address, address_shown);
        let forward = bounds_of(&layout, ToolbarButton::Forward);
        let center = Point {
            x: forward.x + forward.width * 0.5,
            y: forward.y + forward.height * 0.5,
        };
        assert_eq!(
            layout.hit_test(center),
            HitTarget::Toolbar(ToolbarButton::Forward)
        );
    }

    #[test]
    fn hit_testing_distinguishes_tab_close_and_address() {
        let tabs = TabModel::new("One", "about:home");
        let layout = ChromeLayout::new(1_000, 700, 1.0, tabs.tabs());
        let tab = layout.tabs[0];
        assert_eq!(
            layout.hit_test(Point {
                x: tab.close.x + 2.0,
                y: tab.close.y + 2.0,
            }),
            HitTarget::CloseTab(tab.id)
        );
        assert_eq!(
            layout.hit_test(Point {
                x: layout.address.x + 10.0,
                y: layout.address.y + 10.0,
            }),
            HitTarget::AddressBar
        );
    }

    #[test]
    fn title_strip_distinguishes_tabs_drag_area_and_window_controls() {
        let tabs = TabModel::new("One", "about:home");
        let layout = ChromeLayout::new(1_000, 700, 1.0, tabs.tabs());
        let tab = layout.tabs[0];
        assert_eq!(
            layout.hit_test(Point {
                x: tab.bounds.x + 0.1,
                y: tab.bounds.y + 0.1,
            }),
            HitTarget::Chrome
        );
        assert_eq!(
            layout.hit_test(Point {
                x: tab.bounds.x + 0.1,
                y: tab.bounds.y + tab.bounds.height - 0.1,
            }),
            HitTarget::Tab(tab.id)
        );
        assert_eq!(
            layout.hit_test(Point {
                x: layout.title_bar.x + layout.title_bar.width * 0.5,
                y: layout.title_bar.height * 0.5,
            }),
            HitTarget::TitleBar
        );
        for geometry in &layout.window_controls {
            assert_eq!(
                layout.hit_test(Point {
                    x: geometry.bounds.x + geometry.bounds.width * 0.5,
                    y: geometry.bounds.y + geometry.bounds.height * 0.5,
                }),
                HitTarget::WindowControl(geometry.control)
            );
        }
    }

    #[test]
    fn window_controls_map_to_platform_actions() {
        assert_eq!(WindowControl::Minimize.action(), WindowAction::Minimize);
        assert_eq!(
            WindowControl::MaximizeRestore.action(),
            WindowAction::ToggleMaximize
        );
        assert_eq!(WindowControl::Close.action(), WindowAction::Close);
    }

    #[test]
    fn title_bar_double_click_toggles_maximize() {
        let mut clicks = TitleBarClickTracker::default();
        let point = Point { x: 500.0, y: 20.0 };
        assert_eq!(
            clicks.register(Duration::from_secs(1), point, 1.0),
            TitleBarGesture::BeginDrag
        );
        assert_eq!(
            clicks.register(Duration::from_millis(1_350), point, 1.0),
            TitleBarGesture::ToggleMaximize
        );
        assert_eq!(
            clicks.register(Duration::from_secs(2), point, 1.0),
            TitleBarGesture::BeginDrag
        );
        assert_eq!(
            clicks.register(
                Duration::from_millis(2_200),
                Point { x: 520.0, y: 20.0 },
                1.0,
            ),
            TitleBarGesture::BeginDrag
        );
    }

    #[test]
    fn tab_shape_rounds_only_the_top_corners() {
        let mut pixels = vec![0; 16 * 16];
        let mut canvas = Canvas::new(&mut pixels, 16, 16);
        canvas.top_rounded_rect(
            Rect {
                x: 2.0,
                y: 2.0,
                width: 10.0,
                height: 10.0,
            },
            4.0,
            0x00ff_ffff,
        );

        assert_eq!(pixels[2 * 16 + 2], 0);
        assert_eq!(pixels[11 * 16 + 2], 0x00ff_ffff);
        assert_eq!(pixels[11 * 16 + 11], 0x00ff_ffff);
    }

    #[test]
    fn drag_commits_reorder_only_on_release() {
        let mut tabs = TabModel::new("One", "about:home");
        let first = tabs.active_id();
        tabs.apply(TabIntent::New);
        let layout = ChromeLayout::new(1_000, 700, 1.0, tabs.tabs());
        let start = layout.tabs[0].bounds.x + 10.0;
        let mut drag = TabDrag::new(first, start);
        // Below the activation threshold nothing moves or commits.
        assert_eq!(drag.paint_offsets(start + 2.0, &layout), None);
        assert_eq!(drag.release(start + 2.0, &layout), None);
        // Activating only changes paint geometry; the model order is untouched
        // until release.
        let crossing = layout.tabs[1].bounds.x + layout.tabs[1].bounds.width;
        assert!(drag.paint_offsets(crossing, &layout).is_some());
        assert_eq!(
            drag.release(crossing, &layout),
            Some(TabIntent::Move {
                tab: first,
                index: 1,
            })
        );
    }

    #[test]
    fn live_drag_moves_dragged_tab_continuously_and_slides_neighbors() {
        let mut tabs = TabModel::new("One", "about:home");
        let first = tabs.active_id();
        tabs.apply(TabIntent::New);
        tabs.apply(TabIntent::New);
        let layout = ChromeLayout::new(1_000, 700, 1.0, tabs.tabs());
        let start = layout.tabs[0].bounds.x + 10.0;
        let mut drag = TabDrag::new(first, start);
        let static_second = layout.tabs[1].bounds.x;
        let stride = static_second - layout.tabs[0].bounds.x;

        // Midway into the first gap the dragged tab has moved continuously and
        // the neighbor is partially displaced.
        let midway = start + stride * 0.5;
        let offsets = drag.paint_offsets(midway, &layout).expect("active drag");
        let dragged_static = layout.tabs[0].bounds.x;
        assert!(
            (offsets[0] - stride * 0.5).abs() < 0.5,
            "dragged tab follows the pointer, got {}",
            offsets[0]
        );
        assert!(
            offsets[1] < 0.0 && offsets[1] > -stride,
            "neighbor slides left without overshooting, got {}",
            offsets[1]
        );
        assert!(
            offsets[2].abs() < 0.001,
            "far tabs do not move yet, got {}",
            offsets[2]
        );

        // Far right: the dragged tab clamps to the last slot; the two tabs in
        // between sit exactly one slot left; nothing else moves.
        let far = layout.tabs[0].bounds.x + layout.tabs[2].bounds.x + 1_000.0;
        let offsets = drag.paint_offsets(far, &layout).expect("active drag");
        let dragged_final = dragged_static + offsets[0];
        assert!(
            (dragged_final - layout.tabs[2].bounds.x).abs() < 0.5,
            "dragged tab rests on the last slot, got {dragged_final}"
        );
        assert!(
            (offsets[1] + stride).abs() < 0.5,
            "first neighbor slid one slot left"
        );
        assert!(
            (offsets[2] + stride).abs() < 0.5,
            "second neighbor slid one slot left"
        );
        assert_eq!(
            drag.release(far, &layout),
            Some(TabIntent::Move {
                tab: first,
                index: 2,
            })
        );

        // Far left of the origin: neighbors slide right by one slot instead.
        let mut drag = TabDrag::new(tabs.tabs()[2].id, layout.tabs[2].bounds.x + 10.0);
        let far_left = layout.tabs[0].bounds.x - 1_000.0;
        let offsets = drag.paint_offsets(far_left, &layout).expect("active drag");
        assert!(
            (offsets[0] - stride).abs() < 0.5,
            "left neighbor slid one slot right"
        );
        assert!(
            (offsets[1] - stride).abs() < 0.5,
            "left neighbor slid one slot right"
        );
        assert!(
            (offsets[2] + 2.0 * stride).abs() < 0.5,
            "dragged tab rests on the first slot, got {}",
            offsets[2]
        );
    }

    #[test]
    fn chrome_height_scales_with_system_dpi() {
        let tabs = TabModel::new("One", "about:home");
        let normal = ChromeLayout::new(800, 600, 1.0, tabs.tabs());
        let high_dpi = ChromeLayout::new(1_600, 1_200, 2.0, tabs.tabs());
        assert_eq!(high_dpi.chrome_height, normal.chrome_height * 2);
    }

    #[test]
    fn address_hit_testing_uses_nearest_ascii_and_cjk_boundaries_at_each_dpi() {
        let tabs = TabModel::new("One", "about:home");
        let text = FixedText;
        let editor = AddressEditor::new("ab中");
        for (scale, width, height) in [(1.0, 800, 600), (1.5, 1_200, 900), (2.0, 1_600, 1_200)] {
            let layout = ChromeLayout::new(width, height, scale, tabs.tabs());
            let origin = layout.address.x + 12.0 * scale;
            let advance = 13.0 * scale;
            assert_eq!(
                address_index_at_x(&layout, &editor, origin - 20.0, &text),
                0
            );
            assert_eq!(
                address_index_at_x(&layout, &editor, origin + advance * 0.25, &text),
                0
            );
            assert_eq!(
                address_index_at_x(&layout, &editor, origin + advance * 0.75, &text),
                1
            );
            assert_eq!(
                address_index_at_x(&layout, &editor, origin + advance * 1.75, &text),
                2
            );
            assert_eq!(
                address_index_at_x(&layout, &editor, origin + advance * 2.75, &text),
                5
            );
            assert_eq!(
                address_index_at_x(&layout, &editor, origin + advance * 20.0, &text),
                5
            );
        }
    }

    #[test]
    fn address_hit_testing_tracks_horizontal_text_scroll() {
        let tabs = TabModel::new("One", "about:home");
        let layout = ChromeLayout::new(560, 360, 1.0, tabs.tabs());
        let text = FixedText;
        let editor = AddressEditor::new("abcdefghijklmnopqrstuvwxyz0123456789");
        let visible_caret_x = layout.address.x + layout.address.width - 24.0;
        assert_eq!(
            address_index_at_x(&layout, &editor, visible_caret_x + 50.0, &text),
            editor.text().len()
        );
    }

    #[test]
    fn address_double_click_tracker_respects_time_distance_and_dpi() {
        let mut clicks = AddressClickTracker::default();
        let point = Point { x: 300.0, y: 70.0 };
        assert!(!clicks.register(Duration::from_secs(1), point, 2.0));
        assert!(clicks.register(
            Duration::from_millis(1_300),
            Point { x: 307.0, y: 70.0 },
            2.0
        ));
        assert!(!clicks.register(Duration::from_secs(2), point, 1.0));
        assert!(!clicks.register(
            Duration::from_millis(2_200),
            Point { x: 310.0, y: 70.0 },
            1.0
        ));
    }

    #[test]
    fn address_context_menu_clamps_scales_and_reports_disabled_items() {
        let editor = AddressEditor::new("value");
        let menu =
            AddressContextMenu::new(Point { x: 790.0, y: 590.0 }, 800, 600, 1.5, &editor, false);
        assert!(menu.bounds.x >= 0.0);
        assert!(menu.bounds.y >= 0.0);
        assert!(menu.bounds.x + menu.bounds.width <= 800.0);
        assert!(menu.bounds.y + menu.bounds.height <= 600.0);
        assert_eq!(menu.items.len(), 7);
        let paste = menu
            .items
            .iter()
            .find(|item| item.command == AddressCommand::Paste)
            .expect("paste item");
        assert!(!paste.enabled);
        assert!(
            menu.items
                .iter()
                .any(|item| item.command == AddressCommand::Redo),
            "native edit menus group Undo and Redo"
        );
        assert_eq!(
            menu.item_at(Point {
                x: paste.bounds.x + 1.0,
                y: paste.bounds.y + 1.0,
            }),
            Some(*paste)
        );
        assert_eq!(
            address_command_shortcut(AddressCommand::Undo),
            if cfg!(target_os = "macos") {
                "⌘Z"
            } else {
                "Ctrl+Z"
            }
        );
    }

    #[test]
    fn crowded_tab_close_targets_stay_inside_their_tabs() {
        let mut tabs = TabModel::new("One", "about:home");
        for _ in 0..31 {
            tabs.apply(TabIntent::New);
        }
        let layout = ChromeLayout::new(560, 360, 1.0, tabs.tabs());
        for tab in &layout.tabs {
            assert_eq!(
                tab.close.width, 0.0,
                "a sliver-wide tab must not expose a close target"
            );
            assert!(tab.close.x >= tab.bounds.x);
            assert!(tab.close.x + tab.close.width <= tab.bounds.x + tab.bounds.width);
            let center = Point {
                x: tab.bounds.x + tab.bounds.width * 0.5,
                y: tab.bounds.y + tab.bounds.height - 1.0,
            };
            assert_eq!(layout.hit_test(center), HitTarget::Tab(tab.id));
        }
    }

    #[test]
    fn menu_is_reachable_at_the_right_edge_at_each_scale() {
        let tabs = TabModel::new("One", "render://home");
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let mut layout = ChromeLayout::new(
                (560.0 * scale) as u32,
                (360.0 * scale) as u32,
                scale,
                tabs.tabs(),
            );
            for forward in [true, false] {
                layout.set_forward_available(forward);
                let settings = layout
                    .buttons
                    .iter()
                    .find(|b| b.button == ToolbarButton::Menu)
                    .unwrap();
                let bounds = settings.bounds;
                assert!(bounds.x > layout.address.x + layout.address.width);
                assert_eq!(
                    layout.hit_test(Point {
                        x: bounds.x + bounds.width / 2.0,
                        y: bounds.y + bounds.height / 2.0
                    }),
                    HitTarget::Toolbar(ToolbarButton::Menu)
                );
                assert_eq!(settings.button.navigation_intent(), None);
            }
        }
    }

    #[test]
    fn address_rounding_is_stable_at_fractional_dpi() {
        let tabs = TabModel::new("One", "about:home");
        for (scale, width, height) in [(1.25, 1_000, 750), (1.5, 1_200, 900)] {
            let layout = ChromeLayout::new(width, height, scale, tabs.tabs());
            let mut pixels = vec![0; width as usize * height as usize];
            let mut canvas = Canvas::new(&mut pixels, width, height);

            canvas.rounded_rect(layout.address, layout.address.height * 0.5, 0x00ff_ffff);

            assert!(pixels.contains(&0x00ff_ffff));
        }
    }

    fn paint_test_frame(
        layout: &ChromeLayout,
        tabs: &TabModel,
        editor: &AddressEditor,
        hot: HitTarget,
        pressed: Option<HitTarget>,
    ) -> Vec<u32> {
        let width = layout.content.width as u32;
        let height = layout.chrome_height;
        let mut pixels = vec![0; width as usize * height as usize];
        let mut canvas = Canvas::new(&mut pixels, width, height);
        paint_chrome(
            &mut canvas,
            layout,
            tabs.tabs(),
            tabs.active_id(),
            editor,
            ChromeTheme::Light,
            hot,
            pressed,
            false,
            None,
            &FixedText,
        );
        pixels
    }

    #[test]
    fn macos_traffic_lights_lead_the_strip_and_never_overlap_tabs() {
        let tabs = TabModel::new("One", "about:home");
        let layout = ChromeLayout::new_with_control_style(
            2_360,
            1_560,
            2.0,
            tabs.tabs(),
            WindowControlStyle::TrafficLights,
        );
        assert_eq!(layout.window_controls.len(), 3);
        assert_eq!(
            layout.window_controls[0].control,
            WindowControl::Close,
            "traffic lights run close/minimise/zoom from the leading edge"
        );
        assert_eq!(
            layout.window_controls[2].control,
            WindowControl::MaximizeRestore
        );
        let last = layout.window_controls[2].bounds;
        assert!(
            last.x + last.width <= layout.tabs[0].bounds.x,
            "tabs must start after the traffic-light group"
        );
        assert_eq!(layout.tabs[0].bounds.x, 82.0 * 2.0);
        let light_center =
            layout.window_controls[0].bounds.y + layout.window_controls[0].bounds.height * 0.5;
        let tab_center = layout.tabs[0].bounds.y + layout.tabs[0].bounds.height * 0.5;
        assert!(
            (light_center - tab_center).abs() < 0.01,
            "traffic lights share the tab's optical centre"
        );
        // Every light has a full-size hit target centred on its painted dot.
        for geometry in &layout.window_controls {
            assert_eq!(
                layout.hit_test(Point {
                    x: geometry.bounds.x + geometry.bounds.width * 0.5,
                    y: geometry.bounds.y + geometry.bounds.height * 0.5,
                }),
                HitTarget::WindowControl(geometry.control)
            );
        }
        assert!(layout.title_bar.width > 0.0);
        assert_eq!(layout.chrome_height, 180);
        assert_eq!(layout.tab_strip_height, 80.0);
    }

    #[test]
    fn native_macos_reserves_system_controls_without_painted_or_clickable_duplicates() {
        let mut tabs = TabModel::new("One", "about:home");
        tabs.apply(TabIntent::New);
        let editor = AddressEditor::new("render://home");
        for (scale, width, height) in [(1.0, 560, 360), (1.5, 840, 540), (2.0, 2_360, 1_560)] {
            let layout = ChromeLayout::new_with_control_style(
                width,
                height,
                scale,
                tabs.tabs(),
                WindowControlStyle::NativeMacOs,
            );
            let inset = super::MACOS_NATIVE_CONTROLS_INSET * scale;
            assert_eq!(layout.window_controls, []);
            assert_eq!(layout.tabs[0].bounds.x, inset);
            assert_eq!(
                layout.hit_test(Point {
                    x: 36.0 * scale,
                    y: 24.0 * scale
                }),
                HitTarget::Chrome
            );
            for tab in &layout.tabs {
                assert!(tab.bounds.x >= inset);
                assert_eq!(
                    layout.hit_test(Point {
                        x: tab.bounds.x + tab.bounds.width * 0.5,
                        y: tab.bounds.y + tab.bounds.height * 0.5,
                    }),
                    HitTarget::Tab(tab.id)
                );
            }
            assert_eq!(
                layout.hit_test(Point {
                    x: layout.address.x + layout.address.width * 0.5,
                    y: layout.address.y + layout.address.height * 0.5,
                }),
                HitTarget::AddressBar
            );
            if layout.title_bar.width > 0.0 {
                assert_eq!(
                    layout.hit_test(Point {
                        x: layout.title_bar.x + layout.title_bar.width * 0.5,
                        y: layout.title_bar.height * 0.5,
                    }),
                    HitTarget::TitleBar
                );
            }
            // Dragging a tab far left cannot intrude into the OS button area.
            let dragged = layout.tabs[1].id;
            let offsets = layout.drag_slot_offsets(dragged, -100.0);
            for (tab, offset) in layout.tabs.iter().zip(offsets) {
                assert!(tab.bounds.x + offset >= inset - 0.01);
            }
            let pixels = paint_test_frame(&layout, &tabs, &editor, HitTarget::Chrome, None);
            let y = (24.0 * scale) as usize;
            let row = &pixels[y * width as usize..(y + 1) * width as usize];
            assert!(
                row[..inset as usize]
                    .iter()
                    .all(|p| *p == super::Palette::new(ChromeTheme::Light).tab_strip),
                "the AppKit button region must contain only the tab-strip background"
            );
        }
        assert_eq!(
            WindowControlStyle::native(),
            if cfg!(target_os = "macos") {
                WindowControlStyle::NativeMacOs
            } else {
                WindowControlStyle::CaptionButtons
            },
        );
    }

    #[test]
    fn caption_controls_stay_at_the_trailing_edge_on_windows_and_linux() {
        let tabs = TabModel::new("One", "about:home");
        let layout = ChromeLayout::new_with_control_style(
            2_360,
            1_560,
            2.0,
            tabs.tabs(),
            WindowControlStyle::CaptionButtons,
        );
        assert_eq!(layout.window_controls[0].control, WindowControl::Minimize);
        assert_eq!(layout.window_controls[2].control, WindowControl::Close);
        let last = layout.window_controls[2].bounds;
        assert!((last.x + last.width - 2_360.0).abs() < 0.01);
        assert_eq!(layout.tabs[0].bounds.x, 12.0 * 2.0);
    }

    #[test]
    fn disabled_back_keeps_its_slot_but_has_no_hit_target_or_hover() {
        let tabs = TabModel::new("One", "about:home");
        let mut layout = ChromeLayout::new(2_360, 1_560, 2.0, tabs.tabs());
        layout.set_history_available(false, false);
        let back = layout
            .buttons
            .iter()
            .find(|button| button.button == ToolbarButton::Back)
            .expect("back slot")
            .bounds;
        let center = Point {
            x: back.x + back.width * 0.5,
            y: back.y + back.height * 0.5,
        };
        assert_eq!(layout.hit_test(center), HitTarget::Chrome);
        assert!(!layout.toolbar_button_enabled(ToolbarButton::Back));
        layout.set_history_available(true, true);
        assert_eq!(
            layout.hit_test(center),
            HitTarget::Toolbar(ToolbarButton::Back)
        );
        assert!(layout.toolbar_button_enabled(ToolbarButton::Back));
    }

    #[test]
    fn separators_and_active_tab_meet_on_device_pixel_rows() {
        let tabs = TabModel::new("One", "about:home");
        let layout = ChromeLayout::new(2_360, 1_560, 2.0, tabs.tabs());
        let editor = AddressEditor::new("render://home");
        let pixels = paint_test_frame(&layout, &tabs, &editor, HitTarget::Chrome, None);
        let width = layout.content.width as usize;
        let separator = 0x00d0_d4da;
        let bottom = layout.chrome_height as usize - 1;
        assert_eq!(pixels[bottom * width], separator);
        assert_eq!(pixels[bottom * width + width - 1], separator);
        assert_eq!(pixels[(bottom - 1) * width + 1_000], 0x00f6_f7f9);
        let strip = layout.tab_strip_height as usize - 1;
        assert_eq!(pixels[strip * width + 2_000], separator);
        let active_tab_center_x =
            (layout.tabs[0].bounds.x + layout.tabs[0].bounds.width * 0.5) as usize;
        assert_eq!(
            pixels[strip * width + active_tab_center_x],
            0x00f6_f7f9,
            "the active tab covers the strip hairline"
        );
    }

    #[test]
    fn rounded_corners_have_antialiased_coverage() {
        let mut pixels = vec![0x00ff_ffff; 20 * 20];
        let mut canvas = Canvas::new(&mut pixels, 20, 20);
        canvas.rounded_rect(
            Rect {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            },
            5.0,
            0x0000_0000,
        );
        assert_eq!(pixels[5 * 20 + 5], 0x0000_0000);
        let corner = pixels[20 + 1];
        assert_ne!(corner, 0x00ff_ffff);
        assert_ne!(corner, 0x0000_0000);
    }

    #[test]
    fn address_focus_ring_uses_the_native_accent() {
        let tabs = TabModel::new("One", "about:home");
        let layout = ChromeLayout::new(2_360, 1_560, 2.0, tabs.tabs());
        let mut editor = AddressEditor::new("render://home");
        let unfocused = paint_test_frame(&layout, &tabs, &editor, HitTarget::Chrome, None);
        editor.set_focused(true);
        let focused = paint_test_frame(&layout, &tabs, &editor, HitTarget::Chrome, None);
        let accent = 0x0000_7aff;
        assert!(!unfocused.contains(&accent));
        assert!(
            focused.iter().filter(|pixel| **pixel == accent).count() > 100,
            "focus ring must be visible around the whole field"
        );
    }

    #[test]
    fn close_and_toolbar_controls_react_to_hover_and_press() {
        let mut tabs = TabModel::new("One", "about:home");
        let active = tabs.active_id();
        tabs.apply(TabIntent::New);
        let layout = ChromeLayout::new(2_360, 1_560, 2.0, tabs.tabs());
        let editor = AddressEditor::new("render://home");
        let close = layout.tabs[0].close;
        // The hover feedback is a circle inscribed in the close box, so sample
        // its centre: a corner sample can legitimately fall outside the circle.
        let sample = Point {
            x: close.x + close.width * 0.5,
            y: close.y + close.height * 0.25,
        };
        let index = sample.y as usize * layout.content.width as usize + sample.x as usize;
        let tab_hot = paint_test_frame(&layout, &tabs, &editor, HitTarget::Tab(active), None);
        let close_hot =
            paint_test_frame(&layout, &tabs, &editor, HitTarget::CloseTab(active), None);
        let close_pressed = paint_test_frame(
            &layout,
            &tabs,
            &editor,
            HitTarget::CloseTab(active),
            Some(HitTarget::CloseTab(active)),
        );
        assert_ne!(tab_hot[index], close_hot[index]);
        let red_sample = Point {
            x: close.x + 4.0,
            y: close.y + close.height * 0.5,
        };
        let red_index =
            red_sample.y as usize * layout.content.width as usize + red_sample.x as usize;
        assert_eq!(
            close_pressed[red_index], 0x00ff_5f57,
            "pressed close target turns system red"
        );

        let reload = layout
            .buttons
            .iter()
            .find(|button| button.button == ToolbarButton::Reload)
            .expect("reload");
        let sample = Point {
            x: reload.bounds.x + 4.0,
            y: reload.bounds.y + reload.bounds.height * 0.5,
        };
        let index = sample.y as usize * layout.content.width as usize + sample.x as usize;
        let hovered = paint_test_frame(
            &layout,
            &tabs,
            &editor,
            HitTarget::Toolbar(ToolbarButton::Reload),
            None,
        );
        let pressed = paint_test_frame(
            &layout,
            &tabs,
            &editor,
            HitTarget::Toolbar(ToolbarButton::Reload),
            Some(HitTarget::Toolbar(ToolbarButton::Reload)),
        );
        assert_ne!(hovered[index], pressed[index]);
    }

    #[test]
    fn hovering_one_traffic_light_reveals_the_whole_group_symbols() {
        let tabs = TabModel::new("One", "about:home");
        let layout = ChromeLayout::new_with_control_style(
            2_360,
            1_560,
            2.0,
            tabs.tabs(),
            WindowControlStyle::TrafficLights,
        );
        let editor = AddressEditor::new("render://home");
        let base = paint_test_frame(&layout, &tabs, &editor, HitTarget::Chrome, None);
        let hot = paint_test_frame(
            &layout,
            &tabs,
            &editor,
            HitTarget::WindowControl(WindowControl::Minimize),
            None,
        );
        let width = layout.content.width as usize;
        for geometry in &layout.window_controls {
            let left = geometry.bounds.x as usize;
            let right = (geometry.bounds.x + geometry.bounds.width) as usize;
            let top = geometry.bounds.y as usize;
            let bottom = (geometry.bounds.y + geometry.bounds.height) as usize;
            let changed = (top..bottom)
                .flat_map(|y| (left..right).map(move |x| y * width + x))
                .filter(|index| base[*index] != hot[*index])
                .count();
            assert!(
                changed > 4,
                "symbols for {:?} should appear on group hover",
                geometry.control
            );
        }
    }

    #[test]
    fn chrome_centreline_rounds_to_the_device_pixel_grid() {
        let top = centred_line_top(
            Rect {
                x: 0.0,
                y: 10.0,
                width: 100.0,
                height: 30.0,
            },
            TextLineMetrics {
                ascent: 10.0,
                descent: 3.0,
            },
        );
        assert!((top - 19.0).abs() < f32::EPSILON);
    }

    #[test]
    fn minimum_window_geometry_keeps_every_control_inside_the_picture() {
        let mut tabs = TabModel::new("One", "about:home");
        for _ in 0..6 {
            tabs.apply(TabIntent::New);
        }
        let min_width = (MIN_WINDOW_WIDTH * 2.0) as u32;
        let min_height = (MIN_WINDOW_HEIGHT * 2.0) as u32;
        for width in [2_360_u32, 1_600, min_width] {
            let layout = ChromeLayout::new(width, min_height, 2.0, tabs.tabs());
            assert!(layout.chrome_height <= min_height);
            assert!(layout.address.x + layout.address.width <= width as f32 + 0.01);
            for button in &layout.buttons {
                assert!(button.bounds.x + button.bounds.width <= width as f32 + 0.01);
            }
            for tab in &layout.tabs {
                assert!(tab.close.x + tab.close.width <= tab.bounds.x + tab.bounds.width + 0.01);
            }
            assert!(!layout.title_bar.width.is_nan());
            assert!(layout.title_bar.width >= 0.0);
        }
    }
}

#[cfg(test)]
mod scrollbar_tests {
    use super::{Point, Rect, ScrollbarGeometry, scrollbar_geometry, scrollbar_scroll_offset};

    const CONTENT: Rect = Rect {
        x: 0.0,
        y: 100.0,
        width: 1000.0,
        height: 500.0,
    };

    #[test]
    fn no_geometry_without_overflow() {
        assert!(scrollbar_geometry(CONTENT, 500.0, 500.0, 0.0, 1.0).is_none());
        assert!(scrollbar_geometry(CONTENT, 400.0, 500.0, 0.0, 1.0).is_none());
    }

    #[test]
    fn thumb_length_reflects_viewport_ratio_and_position_maps_offset() {
        let geometry = scrollbar_geometry(CONTENT, 2000.0, 500.0, 0.0, 1.0).expect("scrollbar");
        // Quarter of the content is visible; thumb is a quarter of travel,
        // clamped to at least 24px.
        // travel = 500 - 2*2(margin) = 496; ratio 500/2000 -> 124px
        assert!((geometry.thumb.height - 124.0).abs() < 0.01);
        assert!((geometry.thumb.y - (geometry.track.y + 2.0)).abs() < 0.01);
        assert!((geometry.thumb.x + geometry.thumb.width - (CONTENT.width - 2.0)).abs() < 0.01);

        let bottom = scrollbar_geometry(CONTENT, 2000.0, 500.0, 1500.0, 1.0).expect("scrollbar");
        assert!(
            (bottom.thumb.y + bottom.thumb.height
                - (geometry.track.y + geometry.track.height - 2.0))
                .abs()
                < 0.01
        );
    }

    #[test]
    fn dragging_maps_pointer_back_to_scroll_offset() {
        let geometry = scrollbar_geometry(CONTENT, 2000.0, 500.0, 0.0, 1.0).expect("scrollbar");
        // Grab the thumb at its top (grab offset 0) and drag to the bottom
        // of the travel: the offset must reach max_scroll.
        let travel_bottom = geometry.track.y + geometry.track.height - 2.0 - geometry.thumb.height;
        let bottom = scrollbar_scroll_offset(&geometry, travel_bottom, 0.0, 2000.0, 500.0, 1.0);
        assert!((bottom - 1500.0).abs() < 0.01, "{bottom}");
        let top =
            scrollbar_scroll_offset(&geometry, geometry.track.y + 2.0, 0.0, 2000.0, 500.0, 1.0);
        assert!((top - 0.0).abs() < 0.01, "{top}");
    }

    #[test]
    fn track_hit_and_thumb_grab_use_the_same_geometry() {
        let geometry = scrollbar_geometry(CONTENT, 2000.0, 500.0, 375.0, 1.0).expect("scrollbar");
        // A pointer inside the thumb is inside the track too (single hit
        // region), and the thumb's y is between the track bounds.
        let center = Point {
            x: geometry.thumb.x + 1.0,
            y: geometry.thumb.y + 1.0,
        };
        assert!(geometry.track.contains(center));
    }

    #[test]
    fn thumb_minimum_length_keeps_tiny_viewport_ratios_grabbable() {
        let geometry = scrollbar_geometry(CONTENT, 100_000.0, 500.0, 0.0, 1.0).expect("scrollbar");
        assert!((geometry.thumb.height - 24.0).abs() < 0.01);
        let _ = ScrollbarGeometry {
            track: geometry.track,
            thumb: geometry.thumb,
        };
    }
}
