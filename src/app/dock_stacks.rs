//! Runtime state of the docked-panel edge stacks (#dock-stack).
//!
//! Window-level panels (sidebar / welcome / quick / ai / sftp) can share one
//! window edge: `DockStacks` keeps, per edge, the ordered list of
//! simultaneously-expanded panels and how the edge's secondary axis is divided
//! between them.
//! Pure logic — no Slint — so it is unit-testable; `app.rs` pushes the stacks
//! into the UI and persists them via `crate::config`.

use crate::config::{DockEdgeSer, DockSlotSer};

/// One stack slot: which panel and how much of the edge it owns (0..1).
/// A non-positive ratio is a sentinel for "just joined" — [`rebalance`]
/// hands such members an even share and squeezes the established ones
/// around them.
#[derive(Clone, Debug, PartialEq)]
pub struct DockSlotInfo {
    pub kind: &'static str,
    pub ratio: f32,
}

/// Smallest share a panel keeps along the stacking axis (ratio, not px).
const MIN_RATIO: f32 = 0.08;

/// Visible thickness of a divider between two stacked panels, in px.
pub const DIVIDER: f32 = 4.0;

/// Clamp bounds for a stacked panel's thickness along its edge's normal
/// (its width on a left/right edge, height on a top/bottom one).
pub const MIN_THICK: f32 = 120.0;
/// Floor for a side-docked SFTP panel's width. The file list (icon + name +
/// perms columns) is unreadable below it, and a width saved from an older
/// layout can be far smaller, so every write path and the config getter hold
/// this line (#505). `MIN_THICK` stays shared with the other panels.
pub const MIN_SFTP_WIDTH: f32 = 300.0;
/// Max share of the dock-area an edge stack may take. Kept well under half so
/// the terminal never fully disappears even with opposite edges both maxed.
const MAX_THICK_FRAC: f32 = 0.38;
/// Outer band an edge reserves for the collapsed-panel ToolStrip (a folded
/// panel still shows its 36px icon strip; stacked panels live inside it).
pub const STRIP: f32 = 36.0;

/// Smallest dock-area extent that can still lay out a two-panel stack. The
/// real main window never gets near it (720x420 minimum minus the title bar
/// leaves ~720x377), so anything below is a transient size, not user intent.
pub const MIN_LAYOUT_EXTENT: f32 = 2.0 * MIN_THICK;

/// True when `w`/`h` is a transient degenerate dock-area size. Pushing the
/// geometry computed from one would strand every panel as an invisible
/// sliver (compute_geom clamps thickness down to a 1px line); keeping the
/// last pushed layout until a real size arrives avoids the pop.
pub fn area_is_transient(w: f32, h: f32) -> bool {
    w < MIN_LAYOUT_EXTENT || h < MIN_LAYOUT_EXTENT
}

/// True when `next` differs from the last pushed area `prev` by at most
/// `eps` logical px on both axes. Window restore re-derives the size through
/// DPI rounding and can report 1-2px of pure noise; refreshing on it churns
/// the panel model for no visible gain.
pub fn area_is_noise(prev: (f32, f32), next: (f32, f32), eps: f32) -> bool {
    (next.0 - prev.0).abs() <= eps && (next.1 - prev.1).abs() <= eps
}

/// Slot index a drop should land at: the number of stacked panels whose
/// stacking-axis midpoint is at or above the pointer. Slot indices grow along
/// the stacking axis, so that count is exactly the dragged panel's destination
/// slot. `midpoints` must exclude the dragged panel itself, or a small nudge
/// past its own centre would already swap it with its neighbour.
pub fn insertion_index(midpoints: &[f32], axis_pos: f32) -> usize {
    midpoints.iter().filter(|&&m| m <= axis_pos).count()
}

/// Absolute rectangle in dock-area logical px.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RectGeom {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// One rendered, expanded dock panel placed by [`DockStacks::compute_geom`].
#[derive(Clone, Debug, PartialEq)]
pub struct PanelGeom {
    pub kind: &'static str,
    /// The dock edge this panel sits on ("left|right|top|bottom") — used by
    /// the UI to paint the in-edge resize handle on the correct side.
    pub edge: &'static str,
    pub rect: RectGeom,
}

/// A draggable divider between two stacked panels; dragging updates the
/// boundary via [`DockStacks::set_ratio`] with `index` = the slot before it.
/// `axis_start`/`axis_len` are the stack's split window along its secondary
/// axis (dock-area px): the drag handler maps a cursor position through them,
/// which matters for top/bottom stacks laid out inside the x range the side
/// stacks left behind.
#[derive(Clone, Debug, PartialEq)]
pub struct DividerGeom {
    pub edge: &'static str,
    pub index: usize,
    pub rect: RectGeom,
    /// True when the handle is vertical (left/right edge → drag up/down).
    pub vertical: bool,
    pub axis_start: f32,
    pub axis_len: f32,
}

/// Full layout output: the central content rect (after every edge stack is
/// carved off) plus absolute geoms for every expanded panel and divider.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DockGeom {
    pub central: RectGeom,
    pub panels: Vec<PanelGeom>,
    pub dividers: Vec<DividerGeom>,
}

/// Known panel kinds, in the order they appear in the config / UI.
/// `sftp` docks like any other window panel; its per-tab data is mirrored onto
/// the window by `sync_active_sftp_to_root` (#dock-stack).
pub const KINDS: [&str; 5] = ["sidebar", "welcome", "quick", "ai", "sftp"];

fn edges() -> impl Iterator<Item = &'static str> {
    ["left", "right", "top", "bottom"].into_iter()
}

#[derive(Clone, Debug, Default)]
pub struct DockStacks {
    pub left: Vec<DockSlotInfo>,
    pub right: Vec<DockSlotInfo>,
    pub top: Vec<DockSlotInfo>,
    pub bottom: Vec<DockSlotInfo>,
}

impl DockStacks {
    pub fn table_mut(&mut self, edge: &str) -> Option<&mut Vec<DockSlotInfo>> {
        match edge {
            "left" => Some(&mut self.left),
            "right" => Some(&mut self.right),
            "top" => Some(&mut self.top),
            "bottom" => Some(&mut self.bottom),
            _ => None,
        }
    }

    fn table(&self, edge: &str) -> Option<&[DockSlotInfo]> {
        match edge {
            "left" => Some(&self.left),
            "right" => Some(&self.right),
            "top" => Some(&self.top),
            "bottom" => Some(&self.bottom),
            _ => None,
        }
    }

    /// The edge a panel currently stacks on (None when it is not in any stack).
    pub fn edge_of(&self, kind: &str) -> Option<&'static str> {
        for (e, table) in [
            ("left", self.table("left")),
            ("right", self.table("right")),
            ("top", self.table("top")),
            ("bottom", self.table("bottom")),
        ] {
            if table.is_some_and(|t| t.iter().any(|s| s.kind == kind)) {
                return Some(e);
            }
        }
        None
    }

    /// Move (or add) `kind` onto `edge`, taking it off whatever edge it was on.
    /// Ratios are rebalanced evenly for the edge's new member count.
    pub fn dock_to(&mut self, edge: &str, kind: &'static str) {
        if let Some(old_edge) = self.edge_of(kind) {
            if old_edge == edge {
                return;
            }
            if let Some(t) = self.table_mut(old_edge) {
                t.retain(|s| s.kind != kind);
            }
        }
        let Some(t) = self.table_mut(edge) else { return };
        if t.iter().any(|s| s.kind == kind) {
            return;
        }
        t.push(DockSlotInfo { kind, ratio: 0.0 });
        rebalance(t);
    }

    /// Remove `kind` from `edge` (a fold / close).
    pub fn remove(&mut self, edge: &str, kind: &str) {
        if let Some(t) = self.table_mut(edge) {
            t.retain(|s| s.kind != kind);
        }
    }

    /// Set the split boundary after slot `index` so slot `index` holds
    /// approximately `ratio` of the edge, sliding the two groups around it.
    pub fn set_ratio(&mut self, edge: &str, index: usize, ratio: f32) {
        if let Some(t) = self.table_mut(edge) {
            if index + 1 >= t.len() {
                return;
            }
            let r = ratio.clamp(MIN_RATIO, 1.0 - MIN_RATIO);
            let group_a: f32 = t.iter().take(index + 1).map(|s| s.ratio).sum();
            let group_b: f32 = t.iter().skip(index + 1).map(|s| s.ratio).sum();
            let total = group_a + group_b;
            if total <= 0.0 {
                return;
            }
            let (a, b) = (r, 1.0 - r);
            let len = t.len();
            for (i, s) in t.iter_mut().enumerate() {
                s.ratio = if i <= index {
                    a * if group_a > 0.0 { s.ratio / group_a } else { 1.0 / (index + 1) as f32 }
                } else {
                    b * if group_b > 0.0 { s.ratio / group_b } else { 1.0 / (len - index - 1) as f32 }
                };
                s.ratio = s.ratio.clamp(MIN_RATIO, 1.0 - MIN_RATIO);
            }
            rebalance(t);
        }
    }

    /// Move `kind` to slot `target` (an index into the table *before* the
    /// move) within its `edge` stack. Every slot keeps its own ratio, so a
    /// reorder never changes how much space anyone gets — only who is where.
    /// Returns `true` when the order actually changed.
    pub fn move_to_index(&mut self, edge: &str, kind: &str, target: usize) -> bool {
        let Some(t) = self.table_mut(edge) else {
            return false;
        };
        if t.len() < 2 {
            return false;
        }
        let Some(cur) = t.iter().position(|s| s.kind == kind) else {
            return false;
        };
        let target = target.min(t.len() - 1);
        if target == cur {
            return false;
        }
        let slot = t.remove(cur);
        // `target` is already the slot the panel should occupy afterwards:
        // `remove` + `insert(target, ..)` puts it there regardless of whether
        // it moved up or down.
        t.insert(target, slot);
        true
    }

    /// Serialize the current stacks for config persistence (2+ slots only).
    pub fn to_saved(&self) -> Vec<DockEdgeSer> {
        edges()
            .filter_map(|edge| {
                let slots = self.table(edge)?;
                if slots.len() < 2 {
                    return None;
                }
                Some(DockEdgeSer {
                    edge: edge.to_string(),
                    slots: slots
                        .iter()
                        .map(|s| DockSlotSer {
                            kind: s.kind.to_string(),
                            ratio: s.ratio,
                        })
                        .collect(),
                })
            })
            .collect()
    }

    /// Replace the state from persisted config (already sanitised by the
    /// config layer).
    pub fn from_saved<'a>(&mut self, stacks: impl IntoIterator<Item = &'a DockEdgeSer>) {
        self.left.clear();
        self.right.clear();
        self.top.clear();
        self.bottom.clear();
        for e in stacks {
            let Some(t) = self.table_mut(&e.edge) else { continue };
            for s in &e.slots {
                let Some(kind) = KINDS.iter().copied().find(|k| *k == s.kind) else {
                    continue;
                };
                t.push(DockSlotInfo { kind, ratio: s.ratio });
            }
            rebalance(t);
        }
    }

    /// Rebuild the stacks from the current *expanded* panel set, so the saved
    /// (kind, edge, ratio) triples survive while panels folded/closed drop out
    /// and newly-expanded ones join their edge with an even share. `expanded`
    /// returns the edge a panel is currently docked to (`None` = folded/off).
    /// Reads order from the previous state first, then new panels afterwards —
    /// stable so an untouched layout keeps its exact split.
    pub fn rebuild_from(
        &mut self,
        saved: &DockStacks,
        expanded: &dyn Fn(&str) -> Option<&'static str>,
    ) {
        for edge in ["left", "right", "top", "bottom"] {
            let mut order: Vec<&'static str> = Vec::new();
            if let Some(slots) = saved.table(edge) {
                // Keep the persisted order and ratio for panels still on this
                // edge and still expanded.
                let mut kept: Vec<&'static str> =
                    slots.iter().map(|s| s.kind).collect();
                kept.retain(|k| expanded(k) == Some(edge));
                order.append(&mut kept);
            }
            // Any newly-expanded panel on this edge joins behind the kept ones.
            for k in KINDS {
                if expanded(k) == Some(edge) && !order.contains(&k) {
                    order.push(k);
                }
            }
            if order.is_empty() {
                if let Some(t) = self.table_mut(edge) {
                    t.clear();
                }
                continue;
            }
            // Inherit the saved ratio for panels we already knew; a new
            // panel takes the leftover of the edge, or an even share of the
            // whole edge when nothing is left over.
            let mut slots: Vec<DockSlotInfo> = Vec::with_capacity(order.len());
            let mut fresh: Vec<&'static str> = Vec::new();
            let mut known: f32 = 0.0;
            for k in &order {
                let ratio = saved
                    .table(edge)
                    .and_then(|sl| sl.iter().find(|s| s.kind == *k))
                    .map(|s| s.ratio);
                match ratio {
                    Some(r) => {
                        known += r;
                        slots.push(DockSlotInfo { kind: k, ratio: r });
                    }
                    None => fresh.push(k),
                }
            }
            if !fresh.is_empty() {
                // A comfortable leftover keeps the established split intact
                // (a user-tuned ratio never gets wiped by an unrelated
                // stack). But a leftover at or below MIN_RATIO means the
                // edge is already spoken for — handing newcomers the crumbs
                // would strand them, so push the sentinel instead and let
                // rebalance squeeze everyone to even shares.
                let leftover = 1.0 - known;
                let each = if leftover > MIN_RATIO {
                    leftover / fresh.len() as f32
                } else {
                    0.0
                };
                for k in fresh {
                    slots.push(DockSlotInfo { kind: k, ratio: each });
                }
            }
            if let Some(target) = self.table_mut(edge) {
                *target = slots;
                rebalance(target);
            }
        }
    }

    /// Compute absolute rectangles for every expanded panel (and its
    /// dividers) plus the central content rect, for the given dock-area size
    /// in logical px. `extent` returns a panel's preferred thickness along its
    /// edge's normal (width on a left/right edge, height on a top/bottom one).
    /// `has_strip` marks edges whose collapsed panels still show the outer
    /// 36px ToolStrip band: the band stays at the very edge and the whole
    /// stack is carved INSIDE it (the band spans the full edge, so the split
    /// axis and ratios are unaffected).
    ///
    /// Left/right stacks own the full edge height; the top/bottom stacks are
    /// laid out inside the x range the side stacks left behind, so no two
    /// edges ever overlap (#dock-cross-edge).
    pub fn compute_geom(
        &self,
        extent: &dyn Fn(&str) -> f32,
        has_strip: &dyn Fn(&str) -> bool,
        w: f32,
        h: f32,
    ) -> DockGeom {
        let mut g = DockGeom {
            central: RectGeom {
                x: 0.0,
                y: 0.0,
                w: w.max(1.0),
                h: h.max(1.0),
            },
            ..Default::default()
        };
        let (cw, ch) = (w.max(1.0), h.max(1.0));
        // The x range a side edge claims: its band plus the stack it holds
        // there (band alone when nothing is expanded on it).
        let side_taken = |edge: &str| -> f32 {
            let band = if has_strip(edge) { STRIP } else { 0.0 };
            let Some(slots) = self.table(edge).filter(|t| !t.is_empty()) else {
                return band;
            };
            band + Self::stack_thickness(slots, cw, band, extent)
        };
        let left_taken = side_taken("left");
        let right_taken = side_taken("right");
        let h_axis_len = (cw - left_taken - right_taken).max(0.0);
        for edge in ["left", "right", "top", "bottom"] {
            // A collapsed panel's ToolStrip band is reserved even when no
            // panel on this edge is expanded (the edge is strip-only).
            let band = if has_strip(edge) { STRIP } else { 0.0 };
            let slots = match self.table(edge) {
                Some(t) if !t.is_empty() => t,
                _ => {
                    let taken = band;
                    match edge {
                        "left" => {
                            g.central.x += taken;
                            g.central.w -= taken;
                        }
                        "right" => {
                            g.central.w -= taken;
                        }
                        "top" => {
                            g.central.y += taken;
                            g.central.h -= taken;
                        }
                        _ => {
                            g.central.h -= taken;
                        }
                    }
                    continue;
                }
            };
            let horizontal = matches!(edge, "left" | "right");
            // All stacked panels on an edge share its thickness; clamp so the
            // central area keeps at least half of the dock-area. Tiny
            // dock-areas (the pre-show 0×0 pass, or a user-shrunk window)
            // put the cap below MIN_THICK — f32::clamp panics when
            // min > max, so floor the cap at MIN_THICK; the next real
            // resize pass overwrites the transient geometry.
            let thickness = Self::stack_thickness(
                slots,
                if horizontal { cw } else { ch },
                band,
                extent,
            );
            // The split axis: the full edge height for side stacks, or the
            // central x range for top/bottom ones.
            let (axis_start, axis_len) = if horizontal {
                (0.0, ch)
            } else {
                (left_taken, h_axis_len)
            };
            // The stack sits inside the band; the split axis spans the full
            // edge (the band runs along it), so only the normal offsets move.
            let mut offset = 0.0;
            for (i, s) in slots.iter().enumerate() {
                let seg = if i + 1 == slots.len() {
                    (axis_len - offset).max(0.0)
                } else {
                    (s.ratio * axis_len).max(0.0)
                };
                let at = axis_start + offset;
                let rect = match edge {
                    "left" => RectGeom { x: band, y: at, w: thickness, h: seg },
                    "right" => RectGeom { x: cw - band - thickness, y: at, w: thickness, h: seg },
                    "top" => RectGeom { x: at, y: band, w: seg, h: thickness },
                    _ => RectGeom { x: at, y: ch - band - thickness, w: seg, h: thickness },
                };
                g.panels.push(PanelGeom { kind: s.kind, edge, rect });
                if i + 1 < slots.len() {
                    let boundary = at + seg;
                    let drect = if horizontal {
                        RectGeom { x: rect.x, y: boundary, w: thickness, h: DIVIDER }
                    } else {
                        RectGeom { x: boundary, y: rect.y, w: DIVIDER, h: thickness }
                    };
                    g.dividers.push(DividerGeom {
                        edge,
                        index: i,
                        rect: drect,
                        vertical: horizontal,
                        axis_start,
                        axis_len,
                    });
                }
                offset += seg;
            }
            // Carve this edge's band + stack off the central content rect.
            let taken = band + thickness;
            match edge {
                "left" => {
                    g.central.x += taken;
                    g.central.w -= taken;
                }
                "right" => {
                    g.central.w -= taken;
                }
                "top" => {
                    g.central.y += taken;
                    g.central.h -= taken;
                }
                "bottom" => {
                    g.central.h -= taken;
                }
                _ => {}
            }
        }
        // Opposite-edge stacks on a tiny dock-area can over-carve the central
        // rect into negative extents; the UI derives toolbar offsets from it,
        // so keep the transient geometry at least self-consistent.
        g.central.w = g.central.w.max(0.0);
        g.central.h = g.central.h.max(0.0);
        g
    }

    /// A stack's shared thickness: the largest preferred extent of its panels,
    /// clamped to `MIN_THICK..=MAX_THICK_FRAC` of the edge's normal axis so
    /// the central area keeps at least half of the dock-area. `band` is the
    /// collapsed-panel band carved off that axis first.
    fn stack_thickness(
        slots: &[DockSlotInfo],
        normal: f32,
        band: f32,
        extent: &dyn Fn(&str) -> f32,
    ) -> f32 {
        // Floor the cap at MIN_THICK: a tiny dock-area (the pre-show 0×0 pass
        // or a user-shrunk window) puts it below MIN_THICK, and f32::clamp
        // panics when min > max. The next real resize overwrites the transient.
        let cap = (((normal - band).max(0.0)) * MAX_THICK_FRAC).max(MIN_THICK);
        slots
            .iter()
            .map(|s| extent(s.kind))
            .fold(0.0, f32::max)
            .clamp(MIN_THICK, cap)
    }
}

/// The split ratio for a divider dragged to `pos` (dock-area px along the
/// edge's split axis), given the span `(start, len)` its stack divides.
/// Without a known span (no panel rows yet) the whole `fallback_axis` is
/// used, as before #582.
pub fn split_ratio_at(pos: f32, span: Option<(f32, f32)>, fallback_axis: f32) -> f32 {
    let (start, len) = span.filter(|(_, len)| *len > 0.0).unwrap_or((0.0, fallback_axis));
    if len > 0.0 {
        ((pos - start) / len).clamp(0.02, 0.98)
    } else {
        0.5
    }
}

fn rebalance(t: &mut [DockSlotInfo]) {
    if t.is_empty() {
        return;
    }
    let n = t.len() as f32;
    // Sentinels: slots that just joined the edge (see `DockSlotInfo`). Give
    // each an even 1/n share and squeeze the established members around
    // them — otherwise a merge onto a fully-occupied edge clamps the
    // newcomer to MIN_RATIO and strands it as an 8% sliver.
    let fresh = t.iter().filter(|s| s.ratio <= 0.0).count() as f32;
    if fresh > 0.0 {
        let each = 1.0 / n;
        let known: f32 = t.iter().map(|s| s.ratio.max(0.0)).sum();
        let scale = if known > 0.0 {
            (1.0 - each * fresh).max(0.0) / known
        } else {
            0.0
        };
        for s in t.iter_mut() {
            if s.ratio <= 0.0 {
                s.ratio = each;
            } else {
                s.ratio *= scale;
            }
        }
    }
    let total: f32 = t.iter().map(|s| s.ratio).sum();
    if total <= 0.0 {
        for s in t.iter_mut() {
            s.ratio = 1.0 / n;
        }
        return;
    }
    for s in t.iter_mut() {
        s.ratio = (s.ratio / total).clamp(MIN_RATIO, 1.0 - MIN_RATIO);
    }
    // Absorb the rounding/clamping drift into the last slot: shares are
    // absolute edge fractions (what compute_geom multiplies by the axis),
    // so each keeps its own share and only the tail takes the remainder —
    // a summed 1.0 means an exactly 50/50 two-panel merge.
    let mut rem: f32 = 1.0;
    let n = t.len();
    for (i, s) in t.iter_mut().enumerate() {
        if i == n - 1 {
            // Floor the tail: a clamped-up overflow elsewhere could leave
            // less than MIN here, and a 0.0 ratio persisted by to_saved
            // would read back as a sentinel — or get dropped by the config
            // sanitiser — silently losing the panel on the next load.
            s.ratio = rem.max(MIN_RATIO);
        } else {
            let share = s.ratio.min(rem);
            s.ratio = share;
            rem -= share;
        }
    }
    // The clamps above keep every panel visible at the cost of the two
    // invariants the rest of the module relies on, so repair them here.
    enforce_ratio_invariant(t);
}

/// Guarantee `ratio >= MIN_RATIO` for every slot and shares summing to 1.0.
///
/// The clamping normalisation inside [`rebalance`] can clamp several small
/// shares up to `MIN_RATIO` at once (a fresh panel on an already busy edge),
/// which leaves the tail loop with nothing left to hand out: a middle slot
/// ends up at 0.0 and the total drifts above 1.0. A 0.0 share is the "just
/// joined" sentinel, so `to_saved` persists it and the config sanitiser drops
/// that panel on the next load — losing the user's stacked layout for good.
///
/// Correction is taken from (or given back to) the slots with room to move,
/// in proportion to that room, so a split the user just dragged — which
/// already satisfies both invariants — is left exactly where it was.
fn enforce_ratio_invariant(t: &mut [DockSlotInfo]) {
    let n = t.len();
    match n {
        0 => return,
        1 => t[0].ratio = 1.0,
        _ => {}
    }

    // Lift every starved slot to the floor; the total drift that costs is
    // corrected below against the same floor.
    for s in t.iter_mut() {
        if s.ratio < MIN_RATIO {
            s.ratio = MIN_RATIO;
        }
    }

    let diff = 1.0 - t.iter().map(|s| s.ratio).sum::<f32>();
    if diff.abs() < 1e-6 {
        return;
    }
    if diff > 0.0 {
        // Under 1.0: hand the remainder back out, never past 1 - MIN_RATIO.
        let room: f32 = t.iter().map(|s| (1.0 - MIN_RATIO - s.ratio).max(0.0)).sum();
        if room <= 0.0 {
            return;
        }
        for s in t.iter_mut() {
            s.ratio += diff * ((1.0 - MIN_RATIO - s.ratio).max(0.0) / room);
        }
        return;
    }

    // Over 1.0: take it back from whoever can spare.
    let room: f32 = t.iter().map(|s| (s.ratio - MIN_RATIO).max(0.0)).sum();
    if room <= 0.0 {
        // Nobody is above the floor, i.e. n > 1/MIN_RATIO. Even shares keep
        // every panel visible rather than persisting zeros.
        let each = (1.0 / n as f32).max(MIN_RATIO);
        for s in t.iter_mut() {
            s.ratio = each;
        }
        return;
    }
    for s in t.iter_mut() {
        s.ratio = (s.ratio - diff.abs() * ((s.ratio - MIN_RATIO).max(0.0) / room)).max(MIN_RATIO);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_to_moves_between_edges() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        s.dock_to("left", "quick");
        assert_eq!(s.left.len(), 2);
        s.dock_to("right", "sidebar");
        assert_eq!(s.left.len(), 1);
        assert_eq!(s.right.len(), 1);
        assert_eq!(s.right[0].kind, "sidebar");
        assert_eq!(s.edge_of("sidebar"), Some("right"));
    }

    #[test]
    fn dock_to_is_idempotent() {
        let mut s = DockStacks::default();
        s.dock_to("left", "quick");
        s.dock_to("left", "quick");
        assert_eq!(s.left.len(), 1);
    }

    #[test]
    fn move_to_index_moves_slot_and_keeps_its_ratio() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        s.dock_to("left", "quick");
        s.dock_to("left", "ai");
        s.set_ratio("left", 1, 0.4);
        let (a, b, c) = (s.left[0].ratio, s.left[1].ratio, s.left[2].ratio);
        assert!(s.move_to_index("left", "ai", 0));
        assert_eq!(
            s.left.iter().map(|x| x.kind).collect::<Vec<_>>(),
            vec!["ai", "sidebar", "quick"]
        );
        // Ratios travel with their slot: nobody lost or gained space.
        assert_eq!(
            s.left.iter().map(|x| x.ratio).collect::<Vec<_>>(),
            vec![c, a, b]
        );
    }

    #[test]
    fn move_to_index_noop_when_unmoved_or_unknown() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        s.dock_to("left", "quick");
        // Same slot: nothing to do.
        assert!(!s.move_to_index("left", "sidebar", 0));
        assert!(!s.move_to_index("left", "quick", 1));
        // Panel on another edge, on an empty edge, or not docked at all.
        assert!(!s.move_to_index("right", "sidebar", 0));
        assert!(!s.move_to_index("nope", "sidebar", 0));
        assert!(!s.move_to_index("left", "sftp", 0));
        assert_eq!(s.left.len(), 2);
    }

    #[test]
    fn move_to_index_clamps_past_the_last_slot() {
        let mut s = DockStacks::default();
        s.dock_to("bottom", "quick");
        s.dock_to("bottom", "sftp");
        assert!(s.move_to_index("bottom", "quick", 99));
        assert_eq!(s.bottom[1].kind, "quick");
    }

    #[test]
    fn move_to_index_moves_a_middle_slot_both_ways() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        s.dock_to("left", "quick");
        s.dock_to("left", "ai");
        assert!(s.move_to_index("left", "quick", 0));
        assert_eq!(
            s.left.iter().map(|x| x.kind).collect::<Vec<_>>(),
            vec!["quick", "sidebar", "ai"]
        );
        // Back to the tail: `target` is the final slot, not an offset.
        assert!(s.move_to_index("left", "quick", 2));
        assert_eq!(
            s.left.iter().map(|x| x.kind).collect::<Vec<_>>(),
            vec!["sidebar", "ai", "quick"]
        );
    }

    #[test]
    fn move_to_index_refuses_a_single_slot_stack() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        assert!(!s.move_to_index("left", "sidebar", 0));
    }

    #[test]
    fn insertion_index_counts_panels_above_the_pointer() {
        let midpoints = [50.0, 150.0, 250.0];
        assert_eq!(insertion_index(&midpoints, 0.0), 0);
        assert_eq!(insertion_index(&midpoints, 50.0), 1);
        assert_eq!(insertion_index(&midpoints, 100.0), 1);
        assert_eq!(insertion_index(&midpoints, 150.0), 2);
        assert_eq!(insertion_index(&midpoints, 999.0), 3);
        assert_eq!(insertion_index(&[], 0.0), 0);
    }

    #[test]
    fn remove_folds_panel() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        s.dock_to("left", "quick");
        s.remove("left", "sidebar");
        assert_eq!(s.left.len(), 1);
        assert_eq!(s.left[0].kind, "quick");
        assert_eq!(s.edge_of("sidebar"), None);
    }

    #[test]
    fn ratios_rebalance_evenly_on_add() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        s.dock_to("left", "quick");
        // A merge onto an occupied edge splits it in halves, not slivers.
        assert!((s.left[0].ratio - 0.5).abs() < 1e-5);
        assert!((s.left[1].ratio - 0.5).abs() < 1e-5);
        s.dock_to("left", "ai");
        assert_eq!(s.left.len(), 3);
        let sum: f32 = s.left.iter().map(|x| x.ratio).sum();
        assert!((sum - 1.0).abs() < 1e-5);
        for x in &s.left {
            assert!((x.ratio - 1.0 / 3.0).abs() < 1e-5);
        }
    }

    #[test]
    fn merge_keeps_established_split_proportional() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        s.dock_to("left", "quick");
        s.set_ratio("left", 0, 0.7);
        s.dock_to("left", "ai");
        // The 70/30 tuning survives as its original 7:3 ratio inside the
        // share the newcomer did NOT take; the newcomer itself gets an
        // even third.
        assert!((s.left[2].ratio - 1.0 / 3.0).abs() < 1e-3);
        assert!((s.left[0].ratio / s.left[1].ratio - 7.0 / 3.0).abs() < 0.05);
        let sum: f32 = s.left.iter().map(|x| x.ratio).sum();
        assert!((sum - 1.0).abs() < 1e-5);
    }

    #[test]
    fn rebuild_from_full_edge_expands_evenly() {
        // Left holds a lone sidebar (ratio 1.0); quick newly expands there.
        let mut saved = DockStacks::default();
        saved.dock_to("left", "sidebar");
        let expanded = |k: &str| match k {
            "sidebar" | "quick" => Some("left"),
            _ => None,
        };
        let mut cur = DockStacks::default();
        cur.rebuild_from(&saved, &expanded);
        assert_eq!(cur.left.len(), 2);
        assert!((cur.left[0].ratio - 0.5).abs() < 1e-5);
        assert!((cur.left[1].ratio - 0.5).abs() < 1e-5);
    }

    #[test]
    fn rebuild_heals_legacy_sliver_on_reexpand() {
        // A 92/8 pair (the old merge bug's persisted shape) with the sliver
        // folded; re-expanding a panel onto the edge normalises to halves.
        let mut saved = DockStacks::default();
        saved.left.push(DockSlotInfo {
            kind: "sidebar",
            ratio: 0.92,
        });
        let expanded = |k: &str| match k {
            "sidebar" | "ai" => Some("left"),
            _ => None,
        };
        let mut cur = DockStacks::default();
        cur.rebuild_from(&saved, &expanded);
        assert_eq!(cur.left.len(), 2);
        assert!((cur.left[0].ratio - 0.5).abs() < 1e-5);
        assert!((cur.left[1].ratio - 0.5).abs() < 1e-5);
    }

    #[test]
    fn set_ratio_moves_boundary_and_stays_normalised() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        s.dock_to("left", "quick");
        s.dock_to("left", "ai");
        s.set_ratio("left", 0, 0.6);
        assert!((s.left[0].ratio - 0.6).abs() < 1e-5);
        let sum: f32 = s.left.iter().map(|x| x.ratio).sum();
        assert!((sum - 1.0).abs() < 1e-5);
        // Out-of-range index is ignored.
        let before = s.left.clone();
        s.set_ratio("left", 99, 0.5);
        assert_eq!(s.left, before);
    }

    #[test]
    fn rebalance_never_starves_a_middle_slot() {
        // Four newcomers on a nearly occupied edge: each takes far less than
        // MIN_RATIO, the clamps push the total over 1.0, and the tail pass
        // used to leave a middle slot at 0.0 — the "just joined" sentinel,
        // which `to_saved` persists and the config layer then drops.
        let mut t = [
            DockSlotInfo {
                kind: "sidebar",
                ratio: 0.91,
            },
            DockSlotInfo {
                kind: "quick",
                ratio: 0.0225,
            },
            DockSlotInfo {
                kind: "ai",
                ratio: 0.0225,
            },
            DockSlotInfo {
                kind: "welcome",
                ratio: 0.0225,
            },
            DockSlotInfo {
                kind: "sftp",
                ratio: 0.0225,
            },
        ];
        rebalance(&mut t);
        let sum: f32 = t.iter().map(|s| s.ratio).sum();
        assert!((sum - 1.0).abs() < 1e-5, "shares must sum to 1.0, got {sum:?}");
        for s in &t {
            assert!(
                s.ratio > 0.0,
                "{} starved to {s:?}: a zero share is dropped on the next load",
                s.kind
            );
            assert!(s.ratio >= MIN_RATIO, "{} below the floor: {s:?}", s.kind);
        }
    }

    #[test]
    fn rebalance_repairs_a_clamped_total_overflow() {
        let mut t = [
            DockSlotInfo {
                kind: "sidebar",
                ratio: 0.95,
            },
            DockSlotInfo {
                kind: "quick",
                ratio: 0.03,
            },
            DockSlotInfo {
                kind: "ai",
                ratio: 0.02,
            },
        ];
        rebalance(&mut t);
        let sum: f32 = t.iter().map(|s| s.ratio).sum();
        assert!((sum - 1.0).abs() < 1e-5, "shares must sum to 1.0, got {sum:?}");
        for s in &t {
            assert!(s.ratio >= MIN_RATIO, "{} below the floor: {s:?}", s.kind);
        }
    }

    #[test]
    fn rebalance_leaves_a_dragged_split_alone() {
        // The repair must not touch an already-consistent split, or every
        // divider drag would snap back to a differently-shaped split.
        let mut t = [
            DockSlotInfo {
                kind: "sidebar",
                ratio: 0.92,
            },
            DockSlotInfo {
                kind: "quick",
                ratio: 0.08,
            },
        ];
        rebalance(&mut t);
        assert!((t[0].ratio - 0.92).abs() < 1e-6);
        assert!((t[1].ratio - 0.08).abs() < 1e-6);
    }

    #[test]
    fn crowded_edge_survives_a_save_reload() {
        let mut saved = DockStacks::default();
        saved.left.push(DockSlotInfo {
            kind: "sidebar",
            ratio: 0.91,
        });
        let expanded = |k: &str| {
            matches!(k, "sidebar" | "quick" | "ai" | "welcome" | "sftp").then_some("left")
        };
        let mut cur = DockStacks::default();
        cur.rebuild_from(&saved, &expanded);
        let saved = cur.to_saved();
        assert!(saved[0].slots.iter().all(|s| s.ratio > 0.0));
        let mut t = DockStacks::default();
        t.from_saved(&saved);
        assert_eq!(t.left.len(), 5, "a panel was lost across the round trip");
        assert_eq!(
            t.left.iter().map(|s| s.kind).collect::<Vec<_>>(),
            ["sidebar", "welcome", "quick", "ai", "sftp"]
        );
    }

    #[test]
    fn saved_roundtrip_keeps_stack() {
        let mut s = DockStacks::default();
        s.dock_to("bottom", "sidebar");
        s.dock_to("bottom", "ai");
        let saved = s.to_saved();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].edge, "bottom");
        let mut t = DockStacks::default();
        t.from_saved(&saved);
        assert_eq!(t.bottom.len(), 2);
        assert_eq!(t.bottom[0].kind, "sidebar");
        assert_eq!(t.bottom[1].kind, "ai");
        assert!((t.bottom.iter().map(|x| x.ratio).sum::<f32>() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn sftp_stacks_with_sidebar_on_same_edge() {
        // SFTP docked to the right alongside a resource sidebar: the two share
        // the edge, split evenly, and SFTP survives a persist roundtrip.
        let mut s = DockStacks::default();
        s.dock_to("right", "sidebar");
        s.dock_to("right", "sftp");
        assert_eq!(s.right.len(), 2);
        assert!((s.right[0].ratio - 0.5).abs() < 1e-5);
        assert!((s.right[1].ratio - 0.5).abs() < 1e-5);
        let saved = s.to_saved();
        let mut t = DockStacks::default();
        t.from_saved(&saved);
        assert_eq!(t.right.len(), 2);
        assert_eq!(t.right[1].kind, "sftp");
        assert!((t.right.iter().map(|x| x.ratio).sum::<f32>() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn sftp_moves_between_edges_and_can_fold() {
        let mut s = DockStacks::default();
        s.dock_to("bottom", "sftp");
        s.dock_to("right", "sftp");
        assert!(s.bottom.is_empty());
        assert_eq!(s.right.len(), 1);
        assert_eq!(s.right[0].kind, "sftp");
        // Collapse = remove; a lone sftp stack is not persisted either.
        s.remove("right", "sftp");
        assert!(s.right.is_empty());
        assert!(s.to_saved().is_empty());
        assert_eq!(s.edge_of("sftp"), None);
    }

    #[test]
    fn sftp_geom_splits_right_edge_with_sidebar() {
        let mut s = DockStacks::default();
        s.dock_to("right", "sidebar");
        s.dock_to("right", "sftp");
        let extent = |k: &str| match k {
            "sidebar" => 240.0,
            _ => 320.0,
        };
        let g = s.compute_geom(&extent, &no_strip, 1000.0, 600.0);
        assert_eq!(g.panels.len(), 2);
        assert_eq!(g.panels[0].kind, "sidebar");
        assert_eq!(g.panels[1].kind, "sftp");
        // Both share the right-edge thickness and split the height in halves.
        assert_eq!(g.panels[0].rect.w, 320.0);
        assert_eq!(g.panels[0].rect.h, 300.0);
        assert_eq!(g.panels[1].rect.h, 300.0);
        assert_eq!(g.dividers.len(), 1);
        assert!(g.dividers[0].vertical);
    }

    #[test]
    fn sftp_rebuild_joins_existing_sidebar_on_reexpand() {
        // A live layout where the resource sidebar is expanded on the right and
        // SFTP re-expands (tab switched back to an SFTP-backed session): the
        // fresh sftp panel joins behind the established one with an even share.
        let mut saved = DockStacks::default();
        saved.dock_to("right", "sidebar");
        let expanded = |k: &str| match k {
            "sidebar" | "sftp" => Some("right"),
            _ => None,
        };
        let mut cur = DockStacks::default();
        cur.rebuild_from(&saved, &expanded);
        assert_eq!(cur.right.len(), 2);
        assert_eq!(cur.right[0].kind, "sidebar");
        assert_eq!(cur.right[1].kind, "sftp");
        assert!((cur.right[0].ratio - 0.5).abs() < 1e-3);
        assert!((cur.right[1].ratio - 0.5).abs() < 1e-3);
    }

    #[test]
    fn sftp_rebuild_drops_when_folded() {
        let mut saved = DockStacks::default();
        saved.dock_to("right", "sidebar");
        saved.dock_to("right", "sftp");
        // SFTP folded (local tab): it leaves the stack; only the sidebar is
        // still expanded, so the rebuild keeps exactly that one slot.
        let expanded = |k: &str| match k {
            "sidebar" => Some("right"),
            _ => None,
        };
        let mut cur = DockStacks::default();
        cur.rebuild_from(&saved, &expanded);
        assert_eq!(cur.right.len(), 1);
        assert_eq!(cur.right[0].kind, "sidebar");
    }

    #[test]
    fn single_panel_stack_is_not_persisted() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        assert!(s.to_saved().is_empty());
    }

    #[test]
    fn from_saved_ignores_unknown_kind_and_edge() {
        let saved = vec![DockEdgeSer {
            edge: "left".into(),
            slots: vec![
                DockSlotSer { kind: "bogus".into(), ratio: 0.5 },
                DockSlotSer { kind: "quick".into(), ratio: 0.5 },
            ],
        }];
        let mut t = DockStacks::default();
        t.from_saved(&saved);
        assert_eq!(t.left.len(), 1);
        assert_eq!(t.left[0].kind, "quick");
    }

    fn extent_220(_: &str) -> f32 {
        220.0
    }

    fn no_strip(_: &str) -> bool {
        false
    }

    #[test]
    fn geom_splits_two_panels_vertically_on_left_edge() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        s.dock_to("left", "quick");
        let g = s.compute_geom(&extent_220, &no_strip, 800.0, 600.0);
        // Both panels share the left-edge thickness (220) and split the height.
        assert_eq!(g.panels.len(), 2);
        assert_eq!(g.panels[0].kind, "sidebar");
        assert_eq!(g.panels[0].rect, RectGeom { x: 0.0, y: 0.0, w: 220.0, h: 300.0 });
        assert_eq!(g.panels[1].kind, "quick");
        assert_eq!(g.panels[1].rect, RectGeom { x: 0.0, y: 300.0, w: 220.0, h: 300.0 });
        assert_eq!(g.dividers.len(), 1);
        assert!(g.dividers[0].vertical);
        assert_eq!(g.dividers[0].rect, RectGeom { x: 0.0, y: 300.0, w: 220.0, h: DIVIDER });
        assert_eq!(g.central, RectGeom { x: 220.0, y: 0.0, w: 580.0, h: 600.0 });
    }

    #[test]
    fn geom_single_panel_carves_edge_full_height() {
        let mut s = DockStacks::default();
        s.dock_to("right", "ai");
        let g = s.compute_geom(&extent_220, &no_strip, 800.0, 600.0);
        assert_eq!(g.panels.len(), 1);
        assert_eq!(g.panels[0].rect, RectGeom { x: 580.0, y: 0.0, w: 220.0, h: 600.0 });
        assert!(g.dividers.is_empty());
        assert_eq!(g.central, RectGeom { x: 0.0, y: 0.0, w: 580.0, h: 600.0 });
    }

    #[test]
    fn geom_top_edge_splits_horizontally() {
        let mut s = DockStacks::default();
        s.dock_to("top", "sidebar");
        s.dock_to("top", "ai");
        let g = s.compute_geom(&extent_220, &no_strip, 800.0, 600.0);
        assert_eq!(g.panels.len(), 2);
        assert_eq!(g.panels[0].rect, RectGeom { x: 0.0, y: 0.0, w: 400.0, h: 220.0 });
        assert_eq!(g.panels[1].rect, RectGeom { x: 400.0, y: 0.0, w: 400.0, h: 220.0 });
        assert!(!g.dividers[0].vertical);
        assert_eq!(g.dividers[0].rect, RectGeom { x: 400.0, y: 0.0, w: DIVIDER, h: 220.0 });
        assert_eq!(g.central, RectGeom { x: 0.0, y: 220.0, w: 800.0, h: 380.0 });
    }

    #[test]
    fn geom_no_panels_leaves_central_untouched() {
        let s = DockStacks::default();
        let g = s.compute_geom(&extent_220, &no_strip, 800.0, 600.0);
        assert!(g.panels.is_empty());
        assert!(g.dividers.is_empty());
        assert_eq!(g.central, RectGeom { x: 0.0, y: 0.0, w: 800.0, h: 600.0 });
    }

    #[test]
    fn geom_clamps_thickness_so_central_survives() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        let g = s.compute_geom(&|_| 900.0, &no_strip, 800.0, 600.0);
        // cap = 800 → max thickness 304 (0.38 × 800); central keeps ≥ 62%.
        assert_eq!(g.panels[0].rect.w, 304.0);
        assert_eq!(g.central.w, 496.0);
    }

    #[test]
    fn geom_survives_tiny_dock_area() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        // The pre-show 0×0 pass: before the cap floor, clamp(120, 0.38)
        // panicked with "min > max" and killed the app at startup.
        let g = s.compute_geom(&extent_220, &no_strip, 0.0, 0.0);
        assert_eq!(g.panels[0].rect.w, 120.0);
        assert_eq!(g.central.w, 0.0);
        assert_eq!(g.central.h, 1.0);
    }

    #[test]
    fn geom_reserves_outer_strip_band() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        s.dock_to("left", "quick");
        // Left edge stacks behind its band; the right edge is strip-only
        // (folded panels, nothing expanded) yet still takes its 36px.
        let strip = |e: &str| e == "left" || e == "right";
        let g = s.compute_geom(&extent_220, &strip, 800.0, 600.0);
        assert_eq!(g.panels.len(), 2);
        assert_eq!(g.panels[0].rect.x, 36.0);
        // The band runs ALONG the edge: split axis and ratios untouched.
        assert_eq!(g.panels[0].rect.h, 300.0);
        assert_eq!(g.panels[1].rect.y, 300.0);
        assert_eq!(g.central.x, 256.0);
        assert_eq!(g.central.w, 800.0 - 256.0 - 36.0);
    }

    #[test]
    fn geom_side_stack_owns_full_height_and_bottom_stays_clear() {
        // A left-docked panel keeps the whole edge height; a bottom-docked
        // stack lays out inside the x range the left panel left behind, so
        // the two never overlap (#dock-cross-edge).
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        s.dock_to("bottom", "sftp");
        s.dock_to("bottom", "quick");
        let extent = |k: &str| if k == "sidebar" { 200.0 } else { 180.0 };
        let g = s.compute_geom(&extent, &no_strip, 1000.0, 600.0);
        let left = g.panels.iter().find(|p| p.kind == "sidebar").unwrap();
        assert_eq!(left.rect, RectGeom { x: 0.0, y: 0.0, w: 200.0, h: 600.0 });
        let bottom: Vec<&PanelGeom> = g.panels.iter().filter(|p| p.edge == "bottom").collect();
        assert_eq!(bottom.len(), 2);
        // Both sit right of the left panel, tiled edge to edge without overlap.
        assert_eq!(bottom[0].rect.x, 200.0);
        assert_eq!(bottom[1].rect.x, bottom[0].rect.x + bottom[0].rect.w);
        for p in &bottom {
            assert!(p.rect.w > 0.0);
            assert!(p.rect.y + p.rect.h <= 600.0);
        }
        let last = bottom.last().unwrap();
        assert_eq!(last.rect.x + last.rect.w, 1000.0);
    }

    #[test]
    fn geom_bottom_divider_reports_clipped_axis_window() {
        let mut s = DockStacks::default();
        s.dock_to("left", "sidebar");
        s.dock_to("right", "ai");
        s.dock_to("bottom", "sftp");
        s.dock_to("bottom", "quick");
        let extent = |k: &str| if k == "sidebar" { 200.0 } else { 160.0 };
        let g = s.compute_geom(&extent, &no_strip, 1000.0, 600.0);
        let d = g.dividers.iter().find(|d| d.edge == "bottom").unwrap();
        // The bottom stack splits the range between the two side stacks, so
        // the divider's drag window must be reported with that same offset.
        assert!(!d.vertical);
        assert_eq!(d.axis_start, 200.0);
        assert_eq!(d.axis_len, 1000.0 - 200.0 - 160.0);
        assert_eq!(d.rect.x, 200.0 + d.axis_len / 2.0);
    }

    #[test]
    fn geom_top_bottom_stacks_cleave_from_side_strip_bands() {
        // No panel expanded on the sides, only collapsed strips: the top/bottom
        // stack still starts behind the left band, and its divider window spans
        // from that band to the right one.
        let mut s = DockStacks::default();
        s.dock_to("bottom", "sftp");
        s.dock_to("bottom", "quick");
        let strip = |_edge: &str| true;
        let g = s.compute_geom(&extent_220, &strip, 800.0, 600.0);
        let bottom = g.panels.iter().find(|p| p.edge == "bottom").unwrap();
        assert_eq!(bottom.rect.x, STRIP);
        assert_eq!(g.dividers[0].axis_start, STRIP);
        assert_eq!(g.dividers[0].axis_len, 800.0 - 2.0 * STRIP);
    }

    fn expanded_left_sidebar_ai(k: &str) -> Option<&'static str> {
        matches!(k, "sidebar" | "ai").then_some("left")
    }

    fn expanded_none(_: &str) -> Option<&'static str> {
        None
    }

    #[test]
    fn rebuild_inherits_ratio_and_appends_new_panel() {
        let mut saved = DockStacks::default();
        saved.dock_to("left", "sidebar");
        saved.dock_to("left", "quick");
        saved.set_ratio("left", 0, 0.7);
        // Quick folds; AI joins the left edge.
        let mut cur = DockStacks::default();
        cur.rebuild_from(&saved, &expanded_left_sidebar_ai);
        assert_eq!(cur.left.len(), 2);
        assert_eq!(cur.left[0].kind, "sidebar");
        assert_eq!(cur.left[1].kind, "ai");
        // The tuned 0.70 split for the surface panel is kept.
        assert!((cur.left[0].ratio - 0.7).abs() < 1e-3);
        assert!((cur.left.iter().map(|s| s.ratio).sum::<f32>() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn rebuild_drops_folded_panels() {
        let mut saved = DockStacks::default();
        saved.dock_to("left", "sidebar");
        saved.dock_to("left", "quick");
        let mut cur = DockStacks::default();
        cur.rebuild_from(&saved, &expanded_none);
        assert!(cur.left.is_empty());
        assert!(cur.edge_of("sidebar").is_none());
    }

    #[test]
    fn rebuild_moves_panel_to_its_new_edge() {
        let mut saved = DockStacks::default();
        saved.dock_to("left", "sidebar");
        let expanded = |k: &str| if k == "sidebar" { Some("right") } else { None };
        let mut cur = DockStacks::default();
        cur.rebuild_from(&saved, &expanded);
        assert!(cur.left.is_empty());
        assert_eq!(cur.right.len(), 1);
        assert_eq!(cur.right[0].kind, "sidebar");
    }

    #[test]
    fn area_noise_covers_dpi_rounding_only() {
        assert!(area_is_noise((700.0, 370.0), (701.0, 371.0), 2.0));
        assert!(area_is_noise((700.0, 370.0), (702.0, 368.0), 2.0));
        // Past 2px on either axis the change is real (window drag, snap).
        assert!(!area_is_noise((700.0, 370.0), (703.0, 370.0), 2.0));
        assert!(!area_is_noise((700.0, 370.0), (700.0, 300.0), 2.0));
    }

    #[test]
    fn area_transient_flags_degenerate_sizes() {
        assert!(area_is_transient(1.0, 370.0));
        assert!(area_is_transient(700.0, 1.0));
        assert!(area_is_transient(239.9, 500.0));
        // The smallest real dock area (window min 720x420 minus title bar)
        // stays comfortably above the threshold.
        assert!(!area_is_transient(700.0, 240.0));
        assert!(!area_is_transient(360.0, 384.0));
    }
}