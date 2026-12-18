//! The document key, the registry-to-contract shims and the one placement rule
//! every dashboard backing shares.
//!
//! `normalize_widgets` and `sanitize_widgets` are `pub(crate)` on purpose: a
//! document-format dashboard ([`crate::dashboard_layout_doc`]) saves and renders
//! through the very same functions, so the two backings cannot lay out the same
//! widget list differently.

use ferris_core::ui_extensions::{GridSizeSpec, StyleSpec, find_widgets};
use ferris_schema::contract::{GridSize, Sizing, Stage, WidgetInstance, layout};

/// The identity of one dashboard inside one app: `"{owner}:{dashboard}"`.
///
/// This is the *dashboard's* name, not a row's: since API-10 the saved rows are
/// per user ([`layout_name`] appends the user), so the same dashboard addressed
/// by two people addresses two rows while keeping one identity for logs, error
/// messages and the existence check.
pub(super) fn doc_name(owner: &str, dashboard: &str) -> String {
    format!("{owner}:{dashboard}")
}

/// The document name one user's saved layout of one dashboard lives under:
/// `"{owner}:{dashboard}:{user}"`.
///
/// The layout is per user — a dashboard arrangement is the person's own desk,
/// not a piece of furniture every user shares — so the user belongs in the
/// primary key. The user is kept as written (`trim`med) because it is the
/// caller's resolved id: two spellings of the same account never reach here,
/// the auth layer resolves the account first.
pub(super) fn layout_name(owner: &str, dashboard: &str, user: &str) -> String {
    format!("{}:{}", doc_name(owner, dashboard), user.trim())
}

/// The registry footprint hint as the contract's shape.
///
/// `ferris-core` cannot name `contract::GridSize` (it does not depend on this
/// crate), so the two look-alike structs are converted here, once. Take it as a
/// value and let the call sites `.map(grid_size)`.
pub(super) const fn grid_size(size: GridSizeSpec) -> GridSize {
    GridSize {
        span: size.span,
        rows: size.rows,
    }
}

/// A registry-declared widget style as the contract's shape.
///
/// The structural twin of [`ferris_core::ui_extensions::StyleSpec`] exists only
/// because the registry sits below this crate (feature `native`); the two are
/// kept field-for-field compatible by design, so this is a plain shim. `None`
/// stays `None`: an instance that declares no style keeps inherited defaults.
pub(super) fn style_spec(style: StyleSpec) -> ferris_schema::contract::StyleSpec {
    ferris_schema::contract::StyleSpec {
        background: style.background,
        background_custom: style.background_custom,
        border_color: style.border_color,
        border_width: style.border_width,
        border_radius: style.border_radius,
        padding: style.padding,
        shadow: style.shadow,
    }
}

/// Normalize a widget list in place against the global catalog: clamp the
/// geometry, fill absent cells, and resolve overlaps — with **one** snapshot of
/// the registry, so a dashboard does not clone it once per widget.
///
/// `pub(crate)` for [`crate::dashboard_layout_doc`]: a document-format
/// dashboard displays its bound field through this very rule, so the two
/// backings cannot lay out the same list differently.
/// Stage-cell floors for the host widgets: a KPI is at least 3×3 and an
/// action at least 2×2. They are fixed cells, so a stale catalogue minimum
/// cannot shrink them below these floors.
const HOST_STAT_MIN: (u8, u8) = (3, 3);
const HOST_ACTION_MIN: (u8, u8) = (2, 2);

fn host_min(reference: &str) -> Option<(u8, u8)> {
    match reference {
        "host.stat" => Some(HOST_STAT_MIN),
        "host.action" => Some(HOST_ACTION_MIN),
        _ => None,
    }
}

fn sizing_for(owner: &str, reference: &str, stage: Stage) -> Sizing {
    let found = ferris_core::ui_extensions::find_widget(reference, owner);
    let mut sizing = found.map_or_else(
        || GridSize::resolve(stage, "", None, None),
        |(_, def)| {
            let mobile = stage.columns == Stage::MOBILE.columns;
            GridSize::resolve(
                stage,
                &def.kind,
                if mobile {
                    def.mobile_size
                        .map(grid_size)
                        .or_else(|| def.size.map(grid_size))
                } else {
                    def.size.map(grid_size)
                },
                if mobile {
                    def.mobile_min
                        .map(grid_size)
                        .or_else(|| def.min.map(grid_size))
                } else {
                    def.min.map(grid_size)
                },
            )
        },
    );
    if let Some((min_span, min_rows)) = host_min(reference) {
        let min = GridSize {
            span: min_span.max(sizing.min.span).min(stage.columns),
            rows: min_rows.max(sizing.min.rows).min(stage.rows),
        };
        let size = GridSize {
            span: sizing.size.span.clamp(min.span, stage.columns),
            rows: sizing.size.rows.clamp(min.rows, stage.rows),
        };
        sizing = Sizing { size, min };
    }
    sizing
}

pub(crate) fn normalize_widgets(owner: &str, widgets: &mut Vec<WidgetInstance>, stage: Stage) {
    layout::normalize_nested(
        widgets,
        |reference, target| sizing_for(owner, reference, target),
        |_, _| {},
        stage,
    );
}

/// Normalize a client-provided list to what may be saved: only references that
/// resolve in the global catalog survive, duplicate instance ids collapse to
/// the first occurrence, and the shared layout rule fills in and clamps the
/// geometry.
///
/// `pub(crate)` for [`crate::dashboard_layout_doc`]: a document-format
/// dashboard saves through this same filter, so "which widgets are valid" is
/// decided in exactly one place for both backings.
pub(crate) fn sanitize_widgets(
    owner: &str,
    widgets: &[WidgetInstance],
    stage: Stage,
) -> Vec<WidgetInstance> {
    let mut seen = std::collections::HashSet::new();
    let mut kept = sanitize_level(owner, widgets, &mut seen, 0);
    normalize_widgets(owner, &mut kept, stage);
    kept
}

fn sanitize_level(
    owner: &str,
    widgets: &[WidgetInstance],
    seen: &mut std::collections::HashSet<String>,
    depth: usize,
) -> Vec<WidgetInstance> {
    // Resolve the catalog once for the whole list instead of once per widget.
    let resolved = find_widgets(widgets.iter().map(|widget| widget.widget.as_str()), owner);
    let mut kept: Vec<WidgetInstance> = widgets
        .iter()
        .zip(resolved)
        .filter(|(w, found)| {
            !w.id.trim().is_empty() && !w.widget.trim().is_empty() && found.is_some()
        })
        .filter(|(w, _)| seen.insert(w.id.trim().to_string()))
        .map(|(w, _)| w.clone())
        .collect();
    for widget in &mut kept {
        trim_subtitle(widget);
        if widget.widget.trim() == ferris_schema::contract::layout::CONTAINER_WIDGET
            && depth < ferris_schema::contract::layout::MAX_NESTING_DEPTH
        {
            widget.children = sanitize_level(owner, &widget.children, seen, depth + 1);
        } else {
            widget.children.clear();
        }
    }
    kept
}

/// The subtitle is free text from the editor: a whitespace-only value is
/// "no subtitle", not a blank line. The definition's description is the
/// fallback, resolved by the Desk.
fn trim_subtitle(widget: &mut WidgetInstance) {
    widget.subtitle = widget
        .subtitle
        .take()
        .map(|subtitle| subtitle.trim().to_string())
        .filter(|subtitle| !subtitle.is_empty());
}
