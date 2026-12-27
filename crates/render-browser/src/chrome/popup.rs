//! Native page and toolbar menus. One set of device-pixel rectangles drives
//! both painting and pointer input, including the gaps between groups.

use super::{
    ButtonGeometry, Canvas, ChromeTheme, Palette, Point, Rect, TextPainter, ToolbarButton, blend,
    centred_line_top, paint_toolbar_icon,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    NewTab,
    CloseTab,
    ReopenTab,
    Back,
    Forward,
    Reload,
    Home,
    ZoomIn,
    ZoomOut,
    ZoomReset(u16),
    Settings,
    Copy,
    CopyLink,
    CopyAddress,
    OpenLink,
}

impl Command {
    fn label(self) -> &'static str {
        match self {
            Self::NewTab => "新建标签页",
            Self::CloseTab => "关闭标签页",
            Self::ReopenTab => "恢复标签页",
            Self::Back => "后退",
            Self::Forward => "前进",
            Self::Reload => "刷新",
            Self::Home => "主页",
            Self::ZoomIn => "放大网页",
            Self::ZoomOut => "缩小网页",
            Self::ZoomReset(_) => "重置缩放",
            Self::Settings => "设置",
            Self::Copy => "复制",
            Self::CopyLink => "复制链接地址",
            Self::CopyAddress => "复制网页地址",
            Self::OpenLink => "在新标签页中打开链接",
        }
    }

    fn shortcut(self) -> &'static str {
        let (mac, other) = match self {
            Self::ZoomIn => ("⌘+", "Ctrl++"),
            Self::ZoomOut => ("⌘-", "Ctrl+-"),
            Self::ZoomReset(_) => ("⌘0", "Ctrl+0"),
            Self::NewTab => ("⌘T", "Ctrl+T"),
            Self::CloseTab => ("⌘W", "Ctrl+W"),
            Self::ReopenTab => ("⇧⌘T", "Ctrl+Shift+T"),
            Self::Reload => ("⌘R", "Ctrl+R"),
            Self::Copy => ("⌘C", "Ctrl+C"),
            Self::Back => ("⌥←", "Alt+←"),
            Self::Forward => ("⌥→", "Alt+→"),
            _ => return "",
        };
        if cfg!(target_os = "macos") {
            mac
        } else {
            other
        }
    }

    fn group(self) -> u8 {
        match self {
            Self::NewTab | Self::CloseTab | Self::ReopenTab => 0,
            Self::Back | Self::Forward | Self::Reload | Self::Home => 1,
            Self::Copy | Self::CopyLink | Self::OpenLink => 2,
            Self::ZoomIn | Self::ZoomOut | Self::ZoomReset(_) => 3,
            Self::CopyAddress | Self::Settings => 4,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Row {
    command: Command,
    enabled: bool,
    bounds: Rect,
    separator: bool,
}

#[derive(Clone, Debug)]
pub struct Popup {
    bounds: Rect,
    rows: Vec<Row>,
    scale: f32,
    highlight: Option<usize>,
}

const WIDTH: f32 = 232.0;
const ROW_HEIGHT: f32 = 30.0;
const PADDING: f32 = 6.0;
const GAP: f32 = 8.0;
const MARGIN: f32 = 6.0;

impl Popup {
    /// Align the right edge with a toolbar button or open at a page press.
    /// If a window is smaller than the logical minimum, shrink all metrics
    /// together so the last command and its hit target remain reachable.
    #[must_use]
    pub fn new(
        origin: Point,
        width: u32,
        height: u32,
        scale: f32,
        rows: &[(Command, bool)],
        right_aligned: bool,
    ) -> Self {
        let gaps = rows
            .windows(2)
            .filter(|pair| pair[0].0.group() != pair[1].0.group())
            .count();
        let height_units = 2.0 * PADDING + ROW_HEIGHT * rows.len() as f32 + GAP * gaps as f32;
        let scale = scale
            .max(0.5)
            .min(width as f32 / (WIDTH + 2.0 * MARGIN))
            .min(height as f32 / (height_units + 2.0 * MARGIN));
        let margin = MARGIN * scale;
        let w = WIDTH * scale;
        let h = height_units * scale;
        let mut x = origin.x;
        if right_aligned || (x + w + margin > width as f32 && x - w >= margin) {
            x -= w;
        }
        let mut y = origin.y;
        if !right_aligned && y + h + margin > height as f32 && y - h >= margin {
            y -= h;
        }
        let bounds = Rect {
            x: x.round()
                .clamp(margin, (width as f32 - margin - w).max(margin)),
            y: y.round()
                .clamp(margin, (height as f32 - margin - h).max(margin)),
            width: w,
            height: h,
        };
        let mut top = bounds.y + PADDING * scale;
        let rows = rows
            .iter()
            .enumerate()
            .map(|(index, &(command, enabled))| {
                let separator = index > 0 && rows[index - 1].0.group() != command.group();
                if separator {
                    top += GAP * scale;
                }
                let bounds = Rect {
                    x: bounds.x + PADDING * scale,
                    y: top,
                    width: bounds.width - 2.0 * PADDING * scale,
                    height: ROW_HEIGHT * scale,
                };
                top += bounds.height;
                Row {
                    command,
                    enabled,
                    bounds,
                    separator,
                }
            })
            .collect();
        Self {
            bounds,
            rows,
            scale,
            highlight: None,
        }
    }

    fn index_at(&self, point: Point) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| row.enabled && row.bounds.contains(point))
    }

    #[must_use]
    pub fn at(&self, point: Point) -> Option<Command> {
        self.index_at(point).map(|index| self.rows[index].command)
    }

    pub fn step(&mut self, reverse: bool) {
        let count = self.rows.len();
        let mut next = self.highlight;
        for _ in 0..count {
            let index = match (next, reverse) {
                (None | Some(0), true) => count - 1,
                (Some(i), true) => i - 1,
                (Some(i), false) => (i + 1) % count,
                (None, false) => 0,
            };
            if self.rows[index].enabled {
                self.highlight = Some(index);
                return;
            }
            next = Some(index);
        }
    }

    #[must_use]
    pub fn selected(&self) -> Option<Command> {
        self.highlight.map(|index| self.rows[index].command)
    }

    pub fn hover(&mut self, point: Point) -> bool {
        let next = self.index_at(point);
        let changed = next != self.highlight;
        self.highlight = next;
        changed
    }

    pub fn paint(&self, canvas: &mut Canvas<'_>, theme: ChromeTheme, text: &impl TextPainter) {
        if self.scale <= 0.0 || self.rows.is_empty() {
            return;
        }
        let palette = Palette::new(theme);
        let scale = self.scale;
        let radius = 11.0 * scale;
        paint_shadow(canvas, self.bounds, scale, radius);
        canvas.rounded_rect(self.bounds, radius, palette.menu_border);
        canvas.rounded_rect(
            self.bounds.inset(1.0),
            radius - 1.0,
            palette.menu_background,
        );
        let size = 13.0 * scale;
        let small = 12.0 * scale;
        let metrics = text.line_metrics(size);
        let shortcut_metrics = text.line_metrics(small);
        for (index, row) in self.rows.iter().enumerate() {
            let bounds = row.bounds;
            let active = self.highlight == Some(index);
            if row.separator {
                canvas.hairline(
                    bounds.y - GAP * scale * 0.5,
                    bounds.x + 7.0 * scale,
                    bounds.width - 14.0 * scale,
                    palette.menu_separator,
                );
            }
            if active {
                canvas.rounded_rect(
                    bounds,
                    6.0 * scale,
                    blend(palette.menu_background, palette.accent, 36),
                );
            }
            let tint = |normal| {
                if row.enabled {
                    normal
                } else {
                    palette.menu_disabled
                }
            };
            let icon = if active {
                palette.accent
            } else {
                tint(palette.icon)
            };
            paint_icon(canvas, row.command, bounds, scale, icon);
            let label = Point {
                x: (bounds.x + 35.0 * scale).round(),
                y: centred_line_top(bounds, metrics),
            };
            let reset;
            let title = if let Command::ZoomReset(percent) = row.command {
                reset = format!("{}  {percent}%", row.command.label());
                reset.as_str()
            } else {
                row.command.label()
            };
            text.paint(canvas, title, label, size, tint(palette.text));
            let shortcut = row.command.shortcut();
            if !shortcut.is_empty() {
                let right = bounds.x + bounds.width - 11.0 * scale;
                let origin = Point {
                    x: (right - text.measure(shortcut, small)).round(),
                    y: centred_line_top(bounds, shortcut_metrics),
                };
                text.paint(canvas, shortcut, origin, small, tint(palette.text_inactive));
            }
        }
    }
}

/// Blend a soft, slightly lowered shadow against the actual page. Only the
/// outer band needs work since the menu completely covers the centre.
fn paint_shadow(canvas: &mut Canvas<'_>, bounds: Rect, scale: f32, radius: f32) {
    let spread = 9.0 * scale;
    let half_width = bounds.width * 0.5;
    let half_height = bounds.height * 0.5;
    let cx = bounds.x + half_width;
    let cy = bounds.y + half_height + 3.0 * scale;
    let (x0, y0, x1, y1) = canvas.clamped_bounds(
        cx - half_width - spread,
        cy - half_height - spread,
        cx + half_width + spread,
        cy + half_height + spread,
    );
    for y in y0..y1 {
        let dy = ((y as f32 + 0.5 - cy).abs() - half_height + radius).max(0.0);
        for x in x0..x1 {
            let dx = ((x as f32 + 0.5 - cx).abs() - half_width + radius).max(0.0);
            if dx == 0.0 && dy == 0.0 {
                continue;
            }
            let distance = (dx.hypot(dy) - radius).max(0.0);
            let fade = (1.0 - distance / spread).max(0.0);
            canvas.blend_coverage(x, y, 0x0007_1022, 0.19 * fade * fade);
        }
    }
}

fn paint_zoom_icon(command: Command, mut stroke: impl FnMut(&[(f32, f32)])) {
    if matches!(command, Command::ZoomReset(_)) {
        stroke(&[(-5.0, -1.0), (-5.0, -5.0), (-1.0, -5.0)]);
        stroke(&[(1.0, -5.0), (5.0, -5.0), (5.0, -1.0)]);
        stroke(&[(5.0, 1.0), (5.0, 5.0), (1.0, 5.0)]);
        stroke(&[(-1.0, 5.0), (-5.0, 5.0), (-5.0, 1.0)]);
        return;
    }
    stroke(&[
        (-6.0, -2.0),
        (-5.0, -5.0),
        (-2.0, -6.0),
        (1.0, -5.0),
        (2.0, -2.0),
        (1.0, 1.0),
        (-2.0, 2.0),
        (-5.0, 1.0),
        (-6.0, -2.0),
    ]);
    stroke(&[(1.0, 1.0), (6.0, 6.0)]);
    stroke(&[(-4.0, -2.0), (0.0, -2.0)]);
    if command == Command::ZoomIn {
        stroke(&[(-2.0, -4.0), (-2.0, 0.0)]);
    }
}

fn paint_icon(canvas: &mut Canvas<'_>, command: Command, bounds: Rect, scale: f32, color: u32) {
    let center = Point {
        x: bounds.x + 17.0 * scale,
        y: bounds.y + bounds.height * 0.5,
    };
    let point = |x: f32, y: f32| Point {
        x: center.x + x * scale,
        y: center.y + y * scale,
    };
    let mut stroke = |path: &[(f32, f32)]| {
        for pair in path.windows(2) {
            let [(x, y), (a, b)] = [pair[0], pair[1]];
            canvas.line(point(x, y), point(a, b), 1.3 * scale, color);
        }
    };
    let button = match command {
        Command::Back => ToolbarButton::Back,
        Command::Forward => ToolbarButton::Forward,
        Command::Home => ToolbarButton::Home,
        Command::Reload => ToolbarButton::Reload,
        Command::ZoomIn | Command::ZoomOut | Command::ZoomReset(_) => {
            return paint_zoom_icon(command, stroke);
        }
        Command::Settings => {
            for dir in [-1.0, 1.0] {
                let y = 3.5 * dir;
                stroke(&[(-6.0, y), (6.0, y)]);
                let x = -2.5 * dir;
                stroke(&[(x, y - 1.7), (x, y + 1.7)]);
            }
            return;
        }
        Command::NewTab => {
            stroke(&[(-5.5, 0.0), (5.5, 0.0)]);
            stroke(&[(0.0, -5.5), (0.0, 5.5)]);
            return;
        }
        Command::CloseTab => {
            stroke(&[(-4.5, -4.5), (4.5, 4.5)]);
            stroke(&[(4.5, -4.5), (-4.5, 4.5)]);
            return;
        }
        Command::ReopenTab => {
            stroke(&[(-2.0, -6.0), (-5.5, -2.5), (-2.0, 1.0)]);
            stroke(&[
                (-5.5, -2.5),
                (1.5, -2.5),
                (4.0, -1.5),
                (5.0, 1.0),
                (4.0, 3.5),
                (1.5, 4.5),
                (-3.0, 4.5),
            ]);
            return;
        }
        Command::Copy => {
            stroke(&[
                (-3.0, -3.0),
                (5.5, -3.0),
                (5.5, 6.0),
                (-3.0, 6.0),
                (-3.0, -3.0),
            ]);
            stroke(&[(-5.5, 2.5), (-5.5, -6.0), (2.5, -6.0)]);
            return;
        }
        Command::CopyLink | Command::CopyAddress => {
            for dir in [-1.0, 1.0] {
                stroke(&[
                    (0.0, -3.0 * dir),
                    (3.0 * dir, -6.0 * dir),
                    (5.0 * dir, -6.0 * dir),
                    (6.0 * dir, -5.0 * dir),
                    (6.0 * dir, -3.0 * dir),
                    (3.0 * dir, 0.0),
                ]);
            }
            stroke(&[(-2.5, 2.5), (2.5, -2.5)]);
            return;
        }
        Command::OpenLink => {
            stroke(&[
                (-1.0, -5.0),
                (-5.5, -5.0),
                (-5.5, 5.5),
                (5.0, 5.5),
                (5.0, 1.0),
            ]);
            stroke(&[(0.5, -5.5), (5.5, -5.5), (5.5, -0.5)]);
            stroke(&[(5.5, -5.5), (-0.5, 0.5)]);
            return;
        }
    };
    paint_menu_toolbar_icon(canvas, button, center, scale, color);
}

fn paint_menu_toolbar_icon(
    canvas: &mut Canvas<'_>,
    button: ToolbarButton,
    center: Point,
    scale: f32,
    color: u32,
) {
    let rect = Rect {
        x: center.x - 8.0 * scale,
        y: center.y - 8.0 * scale,
        width: 16.0 * scale,
        height: 16.0 * scale,
    };
    paint_toolbar_icon(
        canvas,
        ButtonGeometry {
            button,
            bounds: rect,
        },
        0.84 * scale,
        color,
    );
}

#[cfg(test)]
mod tests {
    use super::{Canvas, ChromeTheme, Command, Point, Popup, TextPainter};

    const ROWS: &[(Command, bool)] = &[
        (Command::NewTab, true),
        (Command::CloseTab, true),
        (Command::ReopenTab, false),
        (Command::Back, false),
        (Command::Forward, false),
        (Command::Reload, true),
        (Command::Home, true),
        (Command::CopyAddress, true),
        (Command::Settings, true),
    ];

    #[test]
    fn geometry_clamps_at_corners_and_separators_are_not_clickable() {
        for origin in [Point::default(), Point { x: 559.5, y: 359.0 }] {
            for scale in [1.0, 1.25, 1.5, 2.0] {
                for right in [true, false] {
                    let menu = Popup::new(origin, 560, 360, scale, ROWS, right);
                    assert!(menu.bounds.x >= 0.0 && menu.bounds.y >= 0.0);
                    assert!(menu.bounds.x + menu.bounds.width <= 560.0);
                    assert!(menu.bounds.y + menu.bounds.height <= 360.0);
                    for row in &menu.rows {
                        let bounds = row.bounds;
                        let x = bounds.x + bounds.width * 0.5;
                        let y = bounds.y + bounds.height * 0.5;
                        assert_eq!(menu.at(Point { x, y }), row.enabled.then_some(row.command));
                        if row.separator {
                            assert_eq!(
                                menu.at(Point {
                                    x,
                                    y: bounds.y - 1.0
                                }),
                                None
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn arrows_wrap_skip_disabled_items_and_share_the_pointer_highlight() {
        let mut menu = Popup::new(Point { x: 510.0, y: 70.0 }, 560, 360, 1.0, ROWS, true);
        assert!((menu.bounds.x + menu.bounds.width - 510.0).abs() < f32::EPSILON);
        assert_eq!(menu.selected(), None);
        menu.step(true);
        assert_eq!(menu.selected(), Some(Command::Settings));
        menu.step(false);
        assert_eq!(menu.selected(), Some(Command::NewTab));
        menu.step(false);
        menu.step(false);
        assert_eq!(menu.selected(), Some(Command::Reload));
        menu.step(true);
        assert_eq!(menu.selected(), Some(Command::CloseTab));
        let item = |i: usize| Point {
            x: menu.rows[i].bounds.x + 2.0,
            y: menu.rows[i].bounds.y + 2.0,
        };
        let (enabled, disabled) = (item(6), item(2));
        assert!(menu.hover(enabled));
        assert!(!menu.hover(enabled));
        assert_eq!(menu.selected(), Some(Command::Home));
        assert!(menu.hover(disabled));
        assert_eq!(menu.selected(), None);
        for rows in [&ROWS[2..4], &ROWS[..0]] {
            let mut menu = Popup::new(Point::default(), 560, 360, 1.0, rows, false);
            menu.step(true);
            menu.step(false);
            assert_eq!(menu.selected(), None);
        }
    }

    #[test]
    fn page_menu_paints_selection_and_shadow_in_both_themes() {
        struct EmptyText;
        impl TextPainter for EmptyText {
            fn measure(&self, text: &str, size: f32) -> f32 {
                text.chars().count() as f32 * size
            }
            fn paint(&self, _: &mut Canvas<'_>, _: &str, _: Point, _: f32, _: u32) {}
        }
        let page = [
            (Command::Copy, true),
            (Command::OpenLink, true),
            (Command::CopyLink, true),
        ];
        for theme in [ChromeTheme::Light, ChromeTheme::Dark] {
            let mut menu = Popup::new(Point { x: 30.0, y: 30.0 }, 560, 360, 1.0, &page, false);
            let background = 0x00aa_bbee;
            let render = |menu: &Popup| {
                let mut pixels = vec![background; 560 * 360];
                menu.paint(&mut Canvas::new(&mut pixels, 560, 360), theme, &EmptyText);
                pixels
            };
            let base = render(&menu);
            assert_eq!(base[0], background);
            assert_ne!(base[60 * 560 + 28], background);
            menu.step(false);
            let hot = render(&menu);
            assert_ne!(hot[50 * 560 + 100], base[50 * 560 + 100]);
            assert_eq!(hot[80 * 560 + 100], base[80 * 560 + 100]);
        }
    }
}
