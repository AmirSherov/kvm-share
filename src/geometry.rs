//! Геометрия экранов: мониторы двух ПК, их взаимное расположение и переходы
//! курсора между ними. Чистая математика без Win32 — всё покрыто тестами.

use serde::{Deserialize, Serialize};

/// Прямоугольник в пикселях: `[x, x + w) × [y, y + h)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> i32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    /// Ближайшая к точке позиция внутри прямоугольника.
    pub fn clamp(&self, x: f64, y: f64) -> (f64, f64) {
        (
            x.clamp(self.x as f64, (self.right() - 1) as f64),
            y.clamp(self.y as f64, (self.bottom() - 1) as f64),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Monitor {
    pub rect: Rect,
    /// Масштаб Windows в процентах (100, 125, 150 ...).
    pub scale: u32,
    pub primary: bool,
}

/// Все мониторы одного ПК в координатах его виртуального рабочего стола.
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Desktop {
    pub monitors: Vec<Monitor>,
}

impl Desktop {
    /// Данные приходят по сети, поэтому проверяем их до любых вычислений.
    pub fn is_sane(&self) -> bool {
        const LIMIT: i32 = 200_000;
        (1..=32).contains(&self.monitors.len())
            && self.monitors.iter().all(|m| {
                (1..=LIMIT).contains(&m.rect.w)
                    && (1..=LIMIT).contains(&m.rect.h)
                    && (-LIMIT..=LIMIT).contains(&m.rect.x)
                    && (-LIMIT..=LIMIT).contains(&m.rect.y)
                    && (50..=1000).contains(&m.scale)
            })
    }

    pub fn at(&self, x: i32, y: i32) -> Option<usize> {
        self.monitors.iter().position(|m| m.rect.contains(x, y))
    }

    pub fn primary(&self) -> Option<&Monitor> {
        self.monitors
            .iter()
            .find(|m| m.primary)
            .or(self.monitors.first())
    }

    pub fn primary_scale(&self) -> f64 {
        self.primary().map_or(1.0, |m| m.scale as f64 / 100.0)
    }

    /// Ближайшая к точке видимая позиция и номер её монитора.
    pub fn nearest(&self, x: f64, y: f64) -> (f64, f64, usize) {
        let mut best = (x, y, 0);
        let mut best_distance = f64::MAX;
        for (i, m) in self.monitors.iter().enumerate() {
            let (cx, cy) = m.rect.clamp(x, y);
            let distance = (cx - x).powi(2) + (cy - y).powi(2);
            if distance < best_distance {
                best_distance = distance;
                best = (cx, cy, i);
            }
        }
        best
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

impl Side {
    pub const ALL: [Side; 4] = [Side::Left, Side::Right, Side::Top, Side::Bottom];

    pub fn opposite(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
            Side::Top => Side::Bottom,
            Side::Bottom => Side::Top,
        }
    }
    fn horizontal(self) -> bool {
        matches!(self, Side::Left | Side::Right)
    }
}

/// Прямоугольник в единицах раскладки (дробные пиксели главного ПК).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RectF {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl RectF {
    fn edge(&self, side: Side) -> f64 {
        match side {
            Side::Left => self.x,
            Side::Right => self.x + self.w,
            Side::Top => self.y,
            Side::Bottom => self.y + self.h,
        }
    }
    /// Отрезок вдоль грани: для вертикальных граней это диапазон Y.
    fn span(&self, side: Side) -> (f64, f64) {
        if side.horizontal() {
            (self.y, self.y + self.h)
        } else {
            (self.x, self.x + self.w)
        }
    }
    fn overlaps(&self, o: &RectF) -> bool {
        const E: f64 = 0.5;
        self.x + E < o.x + o.w && o.x + E < self.x + self.w && self.y + E < o.y + o.h && o.y + E < self.y + self.h
    }
}

/// Где стоит группа экранов второго ПК относительно экранов главного.
/// Координаты — левый верхний угол её габарита в пикселях главного ПК.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Placement {
    pub x: f64,
    pub y: f64,
}

/// Место стыка: грань монитора одного ПК, прилегающая к монитору другого.
#[derive(Clone, Debug)]
struct Portal {
    side: Side,
    local: usize,
    remote: usize,
    /// Общий участок грани в координатах раскладки.
    from: f64,
    to: f64,
}

/// Общая раскладка двух ПК.
#[derive(Clone, Debug)]
pub struct Layout {
    pub local: Desktop,
    pub remote: Desktop,
    pub placement: Placement,
    portals: Vec<Portal>,
}

/// Сколько единиц раскладки в одном пикселе второго ПК. Экраны с разным DPI
/// приводятся к одному «физическому» размеру: ноутбук 2880×1800 при 200 %
/// рядом с монитором 100 % занимает 1440×900.
fn remote_factor(local: &Desktop, remote: &Desktop) -> f64 {
    local.primary_scale() / remote.primary_scale()
}

fn local_rects(local: &Desktop) -> Vec<RectF> {
    local
        .monitors
        .iter()
        .map(|m| RectF { x: m.rect.x as f64, y: m.rect.y as f64, w: m.rect.w as f64, h: m.rect.h as f64 })
        .collect()
}

/// Мониторы второго ПК в единицах раскладки относительно угла своей группы.
fn remote_shape(local: &Desktop, remote: &Desktop) -> Vec<RectF> {
    let k = remote_factor(local, remote);
    let x0 = remote.monitors.iter().map(|m| m.rect.x).min().unwrap_or(0);
    let y0 = remote.monitors.iter().map(|m| m.rect.y).min().unwrap_or(0);
    remote
        .monitors
        .iter()
        .map(|m| RectF {
            x: (m.rect.x - x0) as f64 * k,
            y: (m.rect.y - y0) as f64 * k,
            w: m.rect.w as f64 * k,
            h: m.rect.h as f64 * k,
        })
        .collect()
}

fn shifted(shape: &[RectF], p: Placement) -> Vec<RectF> {
    shape.iter().map(|r| RectF { x: r.x + p.x, y: r.y + p.y, ..*r }).collect()
}

/// Приклеить группу экранов второго ПК к ближайшей подходящей грани так,
/// чтобы экраны соприкасались и не перекрывались.
pub fn snap(local: &Desktop, remote: &Desktop, wanted: Placement) -> Placement {
    let locals = local_rects(local);
    let shape = remote_shape(local, remote);
    let mut best = wanted;
    let mut best_distance = f64::MAX;

    for l in &locals {
        for r in &shape {
            for side in Side::ALL {
                let touch = l.edge(side) - r.edge(side.opposite());
                let (l0, l1) = l.span(side);
                let (r0, r1) = r.span(side);
                let along_wanted = if side.horizontal() { wanted.y } else { wanted.x };
                // Общий участок не короче четверти меньшей из граней.
                let min_overlap = (l1 - l0).min(r1 - r0) * 0.25;
                let low = l0 - r1 + min_overlap;
                let high = l1 - r0 - min_overlap;
                let mut along = along_wanted.clamp(low, high);
                // Прилипание к выравниванию по краям и по центру.
                let magnet = (l1 - l0).min(r1 - r0) * 0.06;
                let aligned = [l0 - r0, l1 - r1, (l0 + l1 - r0 - r1) / 2.0];
                if let Some(a) = aligned
                    .into_iter()
                    .filter(|a| (a - along).abs() <= magnet)
                    .min_by(|a, b| (a - along).abs().total_cmp(&(b - along).abs()))
                {
                    along = a;
                }
                let candidate = if side.horizontal() {
                    Placement { x: touch, y: along }
                } else {
                    Placement { x: along, y: touch }
                };
                let placed = shifted(&shape, candidate);
                if placed.iter().any(|p| locals.iter().any(|l| p.overlaps(l))) {
                    continue;
                }
                let distance = (candidate.x - wanted.x).powi(2) + (candidate.y - wanted.y).powi(2);
                if distance < best_distance {
                    best_distance = distance;
                    best = candidate;
                }
            }
        }
    }
    best
}

/// Расположение по умолчанию — вплотную к указанной стороне, по центру.
pub fn default_placement(local: &Desktop, remote: &Desktop, side: Side) -> Placement {
    let bounds = |rects: &[RectF]| {
        let x0 = rects.iter().map(|r| r.x).fold(f64::MAX, f64::min);
        let y0 = rects.iter().map(|r| r.y).fold(f64::MAX, f64::min);
        let x1 = rects.iter().map(|r| r.x + r.w).fold(f64::MIN, f64::max);
        let y1 = rects.iter().map(|r| r.y + r.h).fold(f64::MIN, f64::max);
        RectF { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
    };
    let l = bounds(&local_rects(local));
    let r = bounds(&remote_shape(local, remote));
    let (cx, cy) = (l.x + (l.w - r.w) / 2.0, l.y + (l.h - r.h) / 2.0);
    let wanted = match side {
        Side::Right => Placement { x: l.x + l.w, y: cy },
        Side::Left => Placement { x: l.x - r.w, y: cy },
        Side::Top => Placement { x: cx, y: l.y - r.h },
        Side::Bottom => Placement { x: cx, y: l.y + l.h },
    };
    snap(local, remote, wanted)
}

impl Layout {
    /// `placement` поправляется, если экраны с тех пор изменились.
    pub fn new(local: Desktop, remote: Desktop, placement: Option<Placement>) -> Self {
        let placement = match placement {
            Some(p) if p.x.is_finite() && p.y.is_finite() => snap(&local, &remote, p),
            _ => default_placement(&local, &remote, Side::Right),
        };
        let mut layout = Self { local, remote, placement, portals: Vec::new() };
        layout.portals = layout.find_portals();
        layout
    }

    pub fn local_rects(&self) -> Vec<RectF> {
        local_rects(&self.local)
    }

    pub fn remote_rects(&self) -> Vec<RectF> {
        self.remote_rects_at(self.placement)
    }

    pub fn remote_rects_at(&self, placement: Placement) -> Vec<RectF> {
        shifted(&remote_shape(&self.local, &self.remote), placement)
    }

    fn find_portals(&self) -> Vec<Portal> {
        let mut portals = Vec::new();
        for (li, l) in self.local_rects().iter().enumerate() {
            for (ri, r) in self.remote_rects().iter().enumerate() {
                for side in Side::ALL {
                    if (l.edge(side) - r.edge(side.opposite())).abs() > 1.0 {
                        continue;
                    }
                    let (l0, l1) = l.span(side);
                    let (r0, r1) = r.span(side);
                    let (from, to) = (l0.max(r0), l1.min(r1));
                    if to - from >= 1.0 {
                        portals.push(Portal { side, local: li, remote: ri, from, to });
                    }
                }
            }
        }
        portals
    }

    /// Стык для выхода с монитора `monitor` через сторону `side`.
    /// `whole_edge` — работает вся грань, а не только общий с соседом участок.
    fn portal(&self, side: Side, along: f64, whole_edge: bool, on_monitor: impl Fn(&Portal) -> bool) -> Option<(&Portal, f64)> {
        self.portals
            .iter()
            .filter(|p| p.side == side && on_monitor(p))
            .map(|p| (p, along.clamp(p.from, p.to)))
            .filter(|(_, a)| whole_edge || (a - along).abs() < 1.0)
            .min_by(|(_, a), (_, b)| (a - along).abs().total_cmp(&(b - along).abs()))
    }

    /// Куда на втором ПК попадёт курсор, уходящий с локального монитора
    /// `monitor` через сторону `side` на координате `along` вдоль грани.
    pub fn to_remote(&self, monitor: usize, side: Side, along: f64, whole_edge: bool) -> Option<(f64, f64)> {
        let (portal, along) = self.portal(side, along, whole_edge, |p| p.local == monitor)?;
        let placed = self.remote_rects()[portal.remote];
        let target = self.remote.monitors[portal.remote].rect;
        Some(entry_point(&placed, target, side.opposite(), along))
    }

    /// Обратный переход: со второго ПК на локальный экран.
    pub fn to_local(&self, monitor: usize, side: Side, along_px: f64, whole_edge: bool) -> Option<(f64, f64)> {
        let placed = *self.remote_rects().get(monitor)?;
        let source = self.remote.monitors[monitor].rect;
        let along = if side.horizontal() {
            placed.y + (along_px - source.y as f64) * placed.h / source.h as f64
        } else {
            placed.x + (along_px - source.x as f64) * placed.w / source.w as f64
        };
        let (portal, along) = self.portal(side.opposite(), along, whole_edge, |p| p.remote == monitor)?;
        let target = self.local.monitors[portal.local].rect;
        let placed = self.local_rects()[portal.local];
        Some(entry_point(&placed, target, side.opposite(), along))
    }

    /// Полоски вдоль стыков шириной `depth`: (на главном ПК, на втором ПК).
    pub fn edge_strips(&self, depth: i32) -> (Vec<Rect>, Vec<Rect>) {
        let strip = |r: Rect, side: Side| match side {
            Side::Left => Rect::new(r.x, r.y, depth, r.h),
            Side::Right => Rect::new(r.right() - depth, r.y, depth, r.h),
            Side::Top => Rect::new(r.x, r.y, r.w, depth),
            Side::Bottom => Rect::new(r.x, r.bottom() - depth, r.w, depth),
        };
        let mut locals = Vec::new();
        let mut remotes = Vec::new();
        for p in &self.portals {
            let l = strip(self.local.monitors[p.local].rect, p.side);
            let r = strip(self.remote.monitors[p.remote].rect, p.side.opposite());
            if !locals.contains(&l) {
                locals.push(l);
            }
            if !remotes.contains(&r) {
                remotes.push(r);
            }
        }
        (locals, remotes)
    }
}

/// Точка входа на монитор `target` через грань `side`.
fn entry_point(placed: &RectF, target: Rect, side: Side, along: f64) -> (f64, f64) {
    let (x, y) = if side.horizontal() {
        let y = target.y as f64 + (along - placed.y) * target.h as f64 / placed.h;
        (if side == Side::Left { target.x } else { target.right() - 1 } as f64, y)
    } else {
        let x = target.x as f64 + (along - placed.x) * target.w as f64 / placed.w;
        (x, if side == Side::Top { target.y } else { target.bottom() - 1 } as f64)
    };
    target.clamp(x, y)
}

/// Через какие стороны монитора точка вышла наружу; сильнейший выход первым.
pub fn exit_sides(rect: Rect, x: f64, y: f64) -> Vec<Side> {
    let mut out = Vec::with_capacity(2);
    let dx = if x < rect.x as f64 { x - rect.x as f64 } else { (x - (rect.right() - 1) as f64).max(0.0) };
    let dy = if y < rect.y as f64 { y - rect.y as f64 } else { (y - (rect.bottom() - 1) as f64).max(0.0) };
    if dx != 0.0 {
        out.push((dx.abs(), if dx < 0.0 { Side::Left } else { Side::Right }));
    }
    if dy != 0.0 {
        out.push((dy.abs(), if dy < 0.0 { Side::Top } else { Side::Bottom }));
    }
    out.sort_by(|a, b| b.0.total_cmp(&a.0));
    out.into_iter().map(|(_, s)| s).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn desktop(list: &[(i32, i32, i32, i32, u32)]) -> Desktop {
        Desktop {
            monitors: list
                .iter()
                .enumerate()
                .map(|(i, &(x, y, w, h, scale))| Monitor { rect: Rect::new(x, y, w, h), scale, primary: i == 0 })
                .collect(),
        }
    }

    #[test]
    fn round_trip_same_size() {
        let d = desktop(&[(0, 0, 1920, 1080, 100)]);
        let l = Layout::new(d.clone(), d, None);
        assert_eq!(l.to_remote(0, Side::Right, 500.0, false), Some((0.0, 500.0)));
        assert_eq!(l.to_local(0, Side::Left, 500.0, false), Some((1919.0, 500.0)));
        assert_eq!(l.to_remote(0, Side::Left, 500.0, true), None);
    }

    #[test]
    fn different_dpi_is_normalised() {
        let l = Layout::new(
            desktop(&[(0, 0, 1920, 1080, 100)]),
            desktop(&[(0, 0, 3840, 2160, 200)]),
            None,
        );
        let r = l.remote_rects()[0];
        assert_eq!((r.w, r.h), (1920.0, 1080.0));
        assert_eq!(l.to_remote(0, Side::Right, 540.0, false), Some((0.0, 1080.0)));
        let (x, y) = l.to_local(0, Side::Left, 1080.0, false).unwrap();
        assert_eq!((x, y), (1919.0, 540.0));
    }

    #[test]
    fn whole_edge_covers_smaller_screen() {
        // Второй экран ниже главного и стоит по центру: углы — мёртвые зоны.
        let l = Layout::new(
            desktop(&[(0, 0, 2560, 1440, 100)]),
            desktop(&[(0, 0, 1366, 768, 100)]),
            None,
        );
        assert_eq!(l.to_remote(0, Side::Right, 10.0, false), None);
        assert_eq!(l.to_remote(0, Side::Right, 10.0, true), Some((0.0, 0.0)));
        assert_eq!(l.to_remote(0, Side::Right, 1430.0, true), Some((0.0, 767.0)));
    }

    #[test]
    fn negative_coordinates_and_two_local_monitors() {
        // Слева от основного стоит второй локальный монитор.
        let local = desktop(&[(0, 0, 1920, 1080, 100), (-1920, 0, 1920, 1080, 100)]);
        let remote = desktop(&[(0, 0, 1920, 1080, 100)]);
        let left = default_placement(&local, &remote, Side::Left);
        assert_eq!(left, Placement { x: -3840.0, y: 0.0 });
        let l = Layout::new(local, remote, Some(left));
        assert_eq!(l.to_remote(1, Side::Left, 300.0, false), Some((1919.0, 300.0)));
        assert_eq!(l.to_remote(0, Side::Left, 300.0, true), None);
        assert_eq!(l.to_local(0, Side::Right, 300.0, false), Some((-1920.0, 300.0)));
    }

    #[test]
    fn snap_never_overlaps_and_always_touches() {
        let local = desktop(&[(0, 0, 2560, 1440, 125), (2560, 300, 1920, 1080, 100), (-1080, -200, 1080, 1920, 100)]);
        let remote = desktop(&[(0, 0, 2880, 1800, 200), (-1920, 100, 1920, 1080, 100)]);
        for x in (-6000..6000).step_by(370) {
            for y in (-4000..4000).step_by(290) {
                let l = Layout::new(local.clone(), remote.clone(), Some(Placement { x: x as f64, y: y as f64 }));
                assert!(!l.portals.is_empty(), "нет стыка для {x},{y}");
                for r in l.remote_rects() {
                    assert!(l.local_rects().iter().all(|q| !q.overlaps(&r)), "перекрытие для {x},{y}");
                }
                // Повторное приклеивание не должно сдвигать экраны.
                let again = snap(&local, &remote, l.placement);
                assert!((again.x - l.placement.x).abs() < 1e-6 && (again.y - l.placement.y).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn exit_sides_order() {
        let r = Rect::new(0, 0, 100, 100);
        assert_eq!(exit_sides(r, 105.0, 50.0), vec![Side::Right]);
        assert_eq!(exit_sides(r, 105.0, -20.0), vec![Side::Top, Side::Right]);
        assert!(exit_sides(r, 99.0, 0.0).is_empty());
    }

    #[test]
    fn insane_desktops_are_rejected() {
        assert!(!Desktop::default().is_sane());
        assert!(!desktop(&[(0, 0, 0, 100, 100)]).is_sane());
        assert!(!desktop(&[(i32::MIN, 0, 100, 100, 100)]).is_sane());
        assert!(desktop(&[(0, 0, 100, 100, 100)]).is_sane());
    }
}
