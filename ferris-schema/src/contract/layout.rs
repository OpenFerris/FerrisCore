//! Grid placement rules for dashboard layouts, shared by server and Desk.
//!
//! A dashboard is a fixed **stage**: 64 × 36 square cells on desktop (16:9) and
//! 36 × 64 on mobile (9:16). Each [`WidgetInstance`] has a footprint (`span`
//! columns × `rows` rows) and a top-left cell (`col`, `row`). The stage is
//! rendered at a fixed logical size and scaled uniformly to the view, so the
//! same layout is coherent on 720p, 1080p and 1440p; the cell count never
//! follows the screen.
//!
//! Neither side may act on impossible geometry — the server sanitizes what a
//! client `PUT`s and the Desk normalizes both what it renders and what it saves
//! — and both must agree, or the layout a user saves would come back with a
//! widget shifted or stacked on `(0,0)`. A widget that does not fit the stage
//! is not rendered; the stage is never expanded to make it fit.
//!
//! Every footprint and coordinate is expressed directly in **stage cells**:
//! desktop placements use the 64 × 36 grid and mobile placements use the
//! 36 × 64 grid. There is no intermediate declared unit and no scaling; a
//! widget definition may declare a desktop and a mobile default footprint,
//! and each dashboard list keeps its own exact coordinates.

use std::collections::HashSet;

use super::ui::{GridSize, WidgetInstance};

/// Instances one dashboard may hold; anything past it is dropped.
pub const MAX_ITEMS: usize = 64;
/// Nesting levels of widget containers allowed; deeper children are dropped.
pub const MAX_NESTING_DEPTH: usize = 8;
/// The one host widget that may carry `children`: the inner-grid container.
pub const CONTAINER_WIDGET: &str = "host.container";
/// Row height, in CSS pixels, of the historical fixed-step layout. Retained for
/// callers that still read it; the stage now owns its logical cell size.
pub const CELL_HEIGHT_PX: u16 = 72;
/// Historical default separation, retained for the board style's fallback. The
/// stage owns the gap actually used by the tiles.
pub const DEFAULT_GAP_PX: u8 = 4;

/// One of the two fixed dashboard stages.
///
/// `width_px`/`height_px` are the **logical** stage size; the Desk renders it at
/// that size and scales it to the view. `columns`/`rows` are the cell counts;
/// `gap_px` is the logical separation between tiles. The cell is square by
/// construction (`width_px / columns == height_px / rows`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stage {
    pub columns: u8,
    pub rows: u8,
    pub width_px: u16,
    pub height_px: u16,
    pub gap_px: u8,
}

impl Stage {
    /// Desktop / landscape: 1280 × 720, 64 × 36, 20 px cells, 4 px gap.
    pub const DESKTOP: Self = Self {
        columns: 64,
        rows: 36,
        width_px: 1280,
        height_px: 720,
        gap_px: 4,
    };

    /// Mobile / portrait: 360 × 640, 36 × 64, 10 px cells, 2 px gap.
    pub const MOBILE: Self = Self {
        columns: 36,
        rows: 64,
        width_px: 360,
        height_px: 640,
        gap_px: 2,
    };

    /// Logical square cell size, in pixels (20 desktop, 10 mobile).
    #[must_use]
    pub const fn cell_px(&self) -> u16 {
        self.width_px / self.columns as u16
    }

    /// The grid a container's children occupy: one inner cell per stage cell
    /// of the container's placed box, with the same logical cell size and gap
    /// as `self`. `columns`/`rows` are the container's placed span/footprint.
    #[must_use]
    pub const fn inner(&self, columns: u8, rows: u8) -> Self {
        let columns = if columns == 0 { 1 } else { columns };
        let rows = if rows == 0 { 1 } else { rows };
        let cell = self.cell_px();
        Self {
            columns,
            rows,
            width_px: (columns as u16).saturating_mul(cell),
            height_px: (rows as u16).saturating_mul(cell),
            gap_px: self.gap_px,
        }
    }

    /// Map a coordinate authored for the desktop 64 × 36 grid into this
    /// stage's cells. Used only for the legacy convenience of deriving a mobile
    /// layout from a dashboard that declared no mobile list; explicit layouts
    /// keep their exact cells.
    #[must_use]
    pub const fn scale_columns_from(&self, source: &Self, value: u8) -> u8 {
        scale_axis(value, source.columns, self.columns)
    }

    /// Map a row coordinate or height from `source` to this stage.
    #[must_use]
    pub const fn scale_rows_from(&self, source: &Self, value: u8) -> u8 {
        scale_axis(value, source.rows, self.rows)
    }
}

const fn scale_axis(value: u8, from: u8, to: u8) -> u8 {
    if from == 0 {
        return 0;
    }
    let scaled = round_div(value as u16 * to as u16, from as u16);
    if scaled > u8::MAX as u16 {
        u8::MAX
    } else {
        #[allow(clippy::cast_possible_truncation)]
        let value = scaled as u8;
        value
    }
}

/// Integer division rounded to the nearest unit.
const fn round_div(numerator: u16, denominator: u16) -> u16 {
    (numerator + denominator / 2) / denominator
}

/// A resolved grid box: where one instance sits and how much it covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Placement {
    /// 0-based column of the top-left cell.
    pub col: u8,
    /// 0-based row of the top-left cell.
    pub row: u16,
    /// Width in columns.
    pub span: u8,
    /// Height in rows.
    pub rows: u8,
}

/// A widget definition's effective sizing: the footprint a new instance gets
/// and the floor the builder clamps it to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sizing {
    /// Default footprint when an instance declares none.
    pub size: GridSize,
    /// Smallest footprint the builder allows.
    pub min: GridSize,
}

impl GridSize {
    /// The fallback footprint for a widget `kind` on `stage`: stats are small,
    /// tables own the row, anything else (charts included) takes half the grid.
    ///
    /// These are stage cells directly (desktop: stat 16 × 9, table 64 × 9,
    /// rest 32 × 9; mobile: stat 9 × 16, table 36 × 16, rest 18 × 16).
    #[must_use]
    pub const fn for_kind(stage: Stage, kind: &str) -> Self {
        if stage.columns == Stage::MOBILE.columns {
            Self {
                span: match kind.as_bytes() {
                    b"stat" => 9,
                    b"table" => 36,
                    _ => 18,
                },
                rows: 16,
            }
        } else {
            Self {
                span: match kind.as_bytes() {
                    b"stat" => 16,
                    b"table" => 64,
                    _ => 32,
                },
                rows: 9,
            }
        }
    }

    /// Resolve a definition's `size`/`min` into the effective pair on `stage`.
    ///
    /// Both values are already expressed in `stage` cells: the declared `size`
    /// wins over the `kind` default, the declared `min` (else one cell) floors
    /// it, and both are clamped inside the stage.
    #[must_use]
    pub fn resolve(stage: Stage, kind: &str, size: Option<Self>, min: Option<Self>) -> Sizing {
        let one = Self { span: 1, rows: 1 };
        let min = min.map_or(one, |value| Self {
            span: value.span.clamp(1, stage.columns),
            rows: value.rows.clamp(1, stage.rows),
        });
        let size = size.unwrap_or_else(|| Self::for_kind(stage, kind));
        Sizing {
            size: Self {
                span: size.span.clamp(min.span, stage.columns),
                rows: size.rows.clamp(min.rows, stage.rows),
            },
            min,
        }
    }
}

/// The placement one instance asks for on `stage`, with absent fields filled
/// in, the footprint clamped to the stage, and `col` kept inside the span's
/// reach.
///
/// This does *not* resolve overlaps or drop a row that falls past the stage —
/// that is [`normalize`]'s job, and only the whole list can see them.
#[must_use]
pub fn placement_of(widget: &WidgetInstance, sizing: Sizing, stage: Stage) -> Placement {
    // The floor is the definition's minimum, but a stage narrower than that
    // minimum still has to place the widget: the stage wins, never a panic.
    let floor_span = sizing.min.span.clamp(1, stage.columns);
    let floor_rows = sizing.min.rows.clamp(1, stage.rows);
    let span = widget
        .span
        .unwrap_or(sizing.size.span)
        .clamp(floor_span, stage.columns);
    let rows = widget
        .rows
        .unwrap_or(sizing.size.rows)
        .clamp(floor_rows, stage.rows);
    let col = widget
        .col
        .unwrap_or(0)
        .min(stage.columns.saturating_sub(span));
    Placement {
        col,
        row: widget.row.unwrap_or(0),
        span,
        rows,
    }
}

/// Normalize a widget list **in place** so no rule of the stage can be broken.
///
/// Drop entries with no reference, dedupe ids, cap the count, clamp each
/// footprint, and re-place every box that overlaps or falls past the bottom at
/// the first free cell of `stage`. A box with no free cell is dropped: the stage
/// never grows to make it fit.
///
/// `sizing` resolves a reference (`owner.name`) to its definition's hints; use
/// [`GridSize::resolve`] there so both callers apply one rule. Idempotent:
/// running it on its own output leaves the list unchanged, which is what lets
/// the Desk normalize after every gesture and the server normalize again
/// without the layout crawling.
///
/// A `host.container` instance also normalizes its `children` on the inner
/// grid of its placed footprint (one cell per outer cell, see [`Stage::inner`]),
/// recursively up to [`MAX_NESTING_DEPTH`]. Other widgets never keep children.
pub fn normalize(widgets: &mut Vec<WidgetInstance>, sizing: impl Fn(&str) -> Sizing, stage: Stage) {
    normalize_nested(
        widgets,
        |reference, _stage| sizing(reference),
        |_, _| {},
        stage,
    );
}

/// Stage-aware form of [`normalize`]: `sizing` receives the grid stage of each
/// list (the outer board or a container's inner grid) and `adjust` may clamp a
/// widget's requested geometry before placement. Used by the host so the fixed
/// host floors apply at every nesting level and saved containers agree with the
/// Desk.
pub fn normalize_nested(
    widgets: &mut Vec<WidgetInstance>,
    sizing: impl Fn(&str, Stage) -> Sizing,
    adjust: impl Fn(&mut WidgetInstance, Stage),
    stage: Stage,
) {
    let mut seen: HashSet<String> = HashSet::new();
    normalize_level(widgets, &sizing, &adjust, stage, 0, &mut seen);
}

fn normalize_level(
    widgets: &mut Vec<WidgetInstance>,
    sizing: &impl Fn(&str, Stage) -> Sizing,
    adjust: &impl Fn(&mut WidgetInstance, Stage),
    stage: Stage,
    depth: usize,
    seen: &mut HashSet<String>,
) {
    let source = std::mem::take(widgets);
    let cap = source.len().min(MAX_ITEMS);
    let mut out: Vec<WidgetInstance> = Vec::with_capacity(cap);
    let mut placed: Vec<Placement> = Vec::with_capacity(cap);

    for (index, mut widget) in source.into_iter().take(MAX_ITEMS).enumerate() {
        let reference = widget.widget.trim().to_string();
        if reference.is_empty() {
            continue;
        }
        widget.widget = reference;

        let mut id = widget.id.trim().to_string();
        if id.is_empty() {
            id = format!("item-{}", index + 1);
        }
        if !seen.insert(id.clone()) {
            // Ids are the instance key: two widgets sharing one would make the
            // palette, the properties dialog and the DOM anchors ambiguous.
            let mut n = index + 1;
            loop {
                let candidate = format!("{id}-{n}");
                if seen.insert(candidate.clone()) {
                    id = candidate;
                    break;
                }
                n += 1;
            }
        }
        widget.id = id;

        adjust(&mut widget, stage);
        let hints = sizing(&widget.widget, stage);
        let requested = placement_of(&widget, hints, stage);
        let fits = requested.row + u16::from(requested.rows) <= u16::from(stage.rows);
        let placement = if fits && !placed.iter().any(|other| overlaps(requested, *other)) {
            requested
        } else {
            let Some((col, row)) = first_free_slot(&placed, requested.span, requested.rows, stage)
            else {
                // No cell left: the widget is not rendered, and the stage is
                // not expanded. This is the same rule the Desk applies.
                continue;
            };
            Placement {
                col,
                row,
                span: requested.span,
                rows: requested.rows,
            }
        };

        widget.col = Some(placement.col);
        widget.row = Some(placement.row);
        widget.span = Some(placement.span);
        widget.rows = Some(placement.rows);

        if widget.widget == CONTAINER_WIDGET && depth < MAX_NESTING_DEPTH {
            let inner = stage.inner(placement.span, placement.rows);
            let mut children = std::mem::take(&mut widget.children);
            normalize_level(&mut children, sizing, adjust, inner, depth + 1, seen);
            widget.children = children;
        } else {
            widget.children.clear();
        }

        placed.push(placement);
        out.push(widget);
    }

    *widgets = out;
}

/// Whether two grid boxes share at least one cell.
fn overlaps(a: Placement, b: Placement) -> bool {
    a.col < b.col + b.span
        && b.col < a.col + a.span
        && a.row < b.row + u16::from(b.rows)
        && b.row < a.row + u16::from(a.rows)
}

/// The topmost, then leftmost, cell where a `span × rows` box fits without
/// overlapping any placed box, inside `stage`. `None` when the stage has no
/// free slot left.
fn first_free_slot(placed: &[Placement], span: u8, rows: u8, stage: Stage) -> Option<(u8, u16)> {
    let max_col = stage.columns.saturating_sub(span);
    let max_row = stage.rows.saturating_sub(rows);
    for row in 0..=u16::from(max_row) {
        for col in 0..=max_col {
            let candidate = Placement {
                col,
                row,
                span,
                rows,
            };
            if !placed.iter().any(|other| overlaps(candidate, *other)) {
                return Some((col, row));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(id: &str, widget: &str) -> WidgetInstance {
        WidgetInstance {
            id: id.to_string(),
            widget: widget.to_string(),
            label: None,
            show_title: None,
            subtitle: None,
            show_subtitle: None,
            params: Vec::new(),
            span: None,
            col: None,
            row: None,
            rows: None,
            style: None,
            children: Vec::new(),
        }
    }

    /// Every widget resolves through this: no declaration means the generic
    /// half-stage default.
    fn generic(stage: Stage) -> impl Fn(&str) -> Sizing {
        move |_reference: &str| GridSize::resolve(stage, "chart", None, None)
    }

    #[test]
    fn kind_defaults_match_the_documented_footprints() {
        let desktop = Stage::DESKTOP;
        assert_eq!(
            GridSize::for_kind(desktop, "stat"),
            GridSize { span: 16, rows: 9 }
        );
        assert_eq!(
            GridSize::for_kind(desktop, "table"),
            GridSize { span: 64, rows: 9 }
        );
        assert_eq!(
            GridSize::for_kind(desktop, "chart"),
            GridSize { span: 32, rows: 9 }
        );
        assert_eq!(
            GridSize::for_kind(desktop, "whatever"),
            GridSize { span: 32, rows: 9 }
        );

        let mobile = Stage::MOBILE;
        assert_eq!(
            GridSize::for_kind(mobile, "stat"),
            GridSize { span: 9, rows: 16 }
        );
        assert_eq!(
            GridSize::for_kind(mobile, "table"),
            GridSize { span: 36, rows: 16 }
        );
        assert_eq!(
            GridSize::for_kind(mobile, "chart"),
            GridSize { span: 18, rows: 16 }
        );
    }

    #[test]
    fn declared_size_wins_over_kind_and_min_floors_it() {
        // Sizes and minimums are stage cells directly: desktop 64 × 36.
        let sizing = GridSize::resolve(
            Stage::DESKTOP,
            "stat",
            Some(GridSize { span: 8, rows: 5 }),
            Some(GridSize { span: 4, rows: 2 }),
        );
        assert_eq!(sizing.size, GridSize { span: 8, rows: 5 });
        assert_eq!(sizing.min, GridSize { span: 4, rows: 2 });

        // A declared size below the minimum is raised to it, not kept.
        let sizing = GridSize::resolve(
            Stage::DESKTOP,
            "chart",
            Some(GridSize { span: 2, rows: 1 }),
            Some(GridSize { span: 4, rows: 2 }),
        );
        assert_eq!(sizing.size, GridSize { span: 4, rows: 2 });

        // Mobile uses its own direct cells (36 × 64), never a scale factor.
        let sizing = GridSize::resolve(
            Stage::MOBILE,
            "stat",
            Some(GridSize { span: 24, rows: 27 }),
            Some(GridSize { span: 12, rows: 11 }),
        );
        assert_eq!(sizing.size, GridSize { span: 24, rows: 27 });
        assert_eq!(sizing.min, GridSize { span: 12, rows: 11 });
    }

    #[test]
    fn an_absent_minimum_is_one_grid_cell() {
        let sizing = GridSize::resolve(Stage::DESKTOP, "stat", None, None);
        assert_eq!(sizing.min, GridSize { span: 1, rows: 1 });
        let sizing = GridSize::resolve(Stage::MOBILE, "action", None, None);
        assert_eq!(sizing.min, GridSize { span: 1, rows: 1 });
    }

    #[test]
    fn deriving_mobile_from_desktop_scales_by_stage() {
        // The legacy fallback maps a desktop 64 × 36 box proportionally into the
        // 36 × 64 mobile stage; explicit mobile layouts never call this.
        assert_eq!(Stage::MOBILE.scale_columns_from(&Stage::DESKTOP, 32), 18);
        assert_eq!(Stage::MOBILE.scale_rows_from(&Stage::DESKTOP, 6), 11);
        assert_eq!(Stage::MOBILE.scale_columns_from(&Stage::DESKTOP, 64), 36);
        assert_eq!(Stage::MOBILE.scale_columns_from(&Stage::DESKTOP, 255), 143);
    }

    #[test]
    fn placement_clamps_impossible_geometry() {
        let mut widget = instance("a", "acme.chart");
        widget.span = Some(99);
        widget.col = Some(50);
        widget.rows = Some(200);
        let placement = placement_of(&widget, generic(Stage::DESKTOP)(""), Stage::DESKTOP);
        assert_eq!(
            placement,
            Placement {
                col: 0,
                row: 0,
                span: 64,
                rows: 36,
            }
        );

        let placement = placement_of(&widget, generic(Stage::MOBILE)(""), Stage::MOBILE);
        assert_eq!(
            placement,
            Placement {
                col: 0,
                row: 0,
                span: 36,
                rows: 64,
            }
        );
    }

    #[test]
    fn a_widthful_span_within_the_fixed_grid_is_kept() {
        // A 40-column widget on the 64-column stage keeps its span and column.
        let mut widget = instance("wide", "acme.chart");
        widget.span = Some(40);
        widget.col = Some(4);
        let placement = placement_of(&widget, generic(Stage::DESKTOP)(""), Stage::DESKTOP);
        assert_eq!(placement.span, 40);
        assert_eq!(placement.col, 4);

        let mut widgets = vec![widget];
        normalize(&mut widgets, generic(Stage::DESKTOP), Stage::DESKTOP);
        assert_eq!(widgets[0].span, Some(40));
        assert_eq!(widgets[0].col, Some(4));
    }

    #[test]
    fn a_wide_minimum_on_a_narrow_stage_clamps_instead_of_panicking() {
        let stage = Stage {
            columns: 6,
            rows: 6,
            width_px: 60,
            height_px: 60,
            gap_px: 0,
        };
        let sizing = GridSize::resolve(
            stage,
            "chart",
            Some(GridSize { span: 20, rows: 3 }),
            Some(GridSize { span: 20, rows: 1 }),
        );
        let widget = instance("a", "acme.chart");
        let placement = placement_of(&widget, sizing, stage);
        assert_eq!(placement.span, 6);
    }

    #[test]
    fn absent_cells_flow_left_to_right_then_down() {
        let mut widgets = vec![
            instance("a", "acme.one"),
            instance("b", "acme.two"),
            instance("c", "acme.three"),
        ];
        normalize(&mut widgets, generic(Stage::DESKTOP), Stage::DESKTOP);
        assert_eq!(widgets[0].col, Some(0));
        assert_eq!(widgets[1].col, Some(32));
        assert_eq!(widgets[2].col, Some(0));
        assert_eq!(widgets[2].row, Some(9));

        let mut mobile = vec![
            instance("a", "acme.one"),
            instance("b", "acme.two"),
            instance("c", "acme.three"),
        ];
        normalize(&mut mobile, generic(Stage::MOBILE), Stage::MOBILE);
        assert_eq!(mobile[0].col, Some(0));
        assert_eq!(mobile[1].col, Some(18));
        assert_eq!(mobile[2].col, Some(0));
        assert_eq!(mobile[2].row, Some(16));
    }

    #[test]
    fn overlapping_boxes_are_pushed_to_the_first_free_slot() {
        let mut widgets = vec![instance("a", "acme.one"), instance("b", "acme.two")];
        widgets[0].col = Some(0);
        widgets[0].row = Some(0);
        widgets[1].col = Some(0);
        widgets[1].row = Some(0);
        normalize(&mut widgets, generic(Stage::DESKTOP), Stage::DESKTOP);
        assert_eq!((widgets[0].col, widgets[0].row), (Some(0), Some(0)));
        assert_eq!((widgets[1].col, widgets[1].row), (Some(32), Some(0)));
    }

    #[test]
    fn normalize_is_idempotent() {
        let mut once = vec![
            instance("a", "acme.one"),
            instance("a", "acme.two"),
            instance("", "acme.three"),
        ];
        normalize(&mut once, generic(Stage::DESKTOP), Stage::DESKTOP);
        let mut twice = once.clone();
        normalize(&mut twice, generic(Stage::DESKTOP), Stage::DESKTOP);
        assert_eq!(once, twice);
        assert_eq!(once[0].col, Some(0));
        assert_eq!(once[1].id, "a-2");
        assert_eq!(once[2].id, "item-3");
    }

    #[test]
    fn entries_without_a_reference_are_dropped() {
        let mut widgets = vec![instance("a", "   "), instance("b", "acme.one")];
        normalize(&mut widgets, generic(Stage::DESKTOP), Stage::DESKTOP);
        assert_eq!(widgets.len(), 1);
        assert_eq!(widgets[0].id, "b");
    }

    #[test]
    fn a_full_stage_drops_the_widgets_that_do_not_fit() {
        // The desktop generic is 32×9: eight fill the 64×36 stage, the ninth
        // has no cell left and is dropped instead of expanding the stage.
        let mut widgets = (0..9)
            .map(|index| instance(&format!("w{index}"), "acme.one"))
            .collect::<Vec<_>>();
        normalize(&mut widgets, generic(Stage::DESKTOP), Stage::DESKTOP);
        assert_eq!(widgets.len(), 8);
    }

    #[test]
    fn the_instance_count_is_capped() {
        let mut widgets = (0..MAX_ITEMS + 4)
            .map(|index| instance(&format!("w{index}"), "acme.one"))
            .collect::<Vec<_>>();
        normalize(&mut widgets, generic(Stage::DESKTOP), Stage::DESKTOP);
        assert!(widgets.len() <= MAX_ITEMS);
    }

    #[test]
    fn container_children_normalize_on_the_inner_stage() {
        let mut widgets = vec![WidgetInstance {
            id: "box".into(),
            widget: CONTAINER_WIDGET.into(),
            span: Some(32),
            col: Some(0),
            row: Some(0),
            rows: Some(16),
            children: vec![
                WidgetInstance {
                    id: "kpi".into(),
                    widget: "host.chart".into(),
                    span: Some(4),
                    col: Some(40),
                    row: Some(40),
                    rows: Some(4),
                    children: vec![instance("orphan", "host.stat")],
                    ..Default::default()
                },
                WidgetInstance {
                    id: "kpi".into(),
                    widget: "host.chart".into(),
                    span: Some(10),
                    col: Some(0),
                    row: Some(0),
                    rows: Some(5),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }];
        let sizing = |stage: Stage| GridSize::resolve(stage, "chart", None, None);
        normalize(&mut widgets, |_| sizing(Stage::DESKTOP), Stage::DESKTOP);
        let boxed = &widgets[0];
        assert_eq!(boxed.span, Some(32));
        assert_eq!(boxed.rows, Some(16));
        let children = &boxed.children;
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].id, "kpi");
        assert_eq!(
            (
                children[0].col,
                children[0].row,
                children[0].span,
                children[0].rows
            ),
            (Some(0), Some(0), Some(4), Some(4))
        );
        assert!(
            children[0].children.is_empty(),
            "non-container clears children"
        );
        assert_eq!(children[1].id, "kpi-2");
        assert_eq!(
            (
                children[1].col,
                children[1].row,
                children[1].span,
                children[1].rows
            ),
            (Some(4), Some(0), Some(10), Some(5))
        );

        let inner = Stage::DESKTOP.inner(32, 16);
        assert_eq!(inner.columns, 32);
        assert_eq!(inner.rows, 16);
        assert_eq!(inner.cell_px(), Stage::DESKTOP.cell_px());
    }

    #[test]
    fn nested_normalization_can_size_by_stage() {
        let mut widgets = vec![WidgetInstance {
            id: "box".into(),
            widget: CONTAINER_WIDGET.into(),
            span: Some(24),
            col: Some(0),
            row: Some(0),
            rows: Some(12),
            children: vec![WidgetInstance {
                id: "kid".into(),
                widget: "acme.chart".into(),
                ..Default::default()
            }],
            ..Default::default()
        }];
        normalize_nested(
            &mut widgets,
            |_, stage| GridSize::resolve(stage, "chart", None, None),
            |_, _| {},
            Stage::DESKTOP,
        );
        let kid = &widgets[0].children[0];
        assert_eq!((kid.col, kid.row), (Some(0), Some(0)));
        assert_eq!(
            (kid.span, kid.rows),
            (Some(24), Some(9)),
            "the child is sized against its container's 24 × 12 inner stage, not the 64 × 36 outer board"
        );
    }
}
