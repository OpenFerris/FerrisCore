//! The declared seed of a dashboard and its existence check.
//!
//! A dashboard is declared either by a plugin (`ui_extensions`) or by a
//! [`crate::dashboards`] document. Existence and the seed are answered
//! separately because a dashboard with zero widgets is still a dashboard — the
//! distinction that keeps a zero-widget plugin board from being answered by the
//! `Dashboard` `DocType` instead.

use ferris_db::Db;
use ferris_schema::contract::WidgetInstance;
use ferris_schema::contract::layout::Stage;

use super::layout::{normalize_widgets, style_spec};

/// The registry's declared seed of one dashboard, or `None` when no app with
/// that owner declares a dashboard of that id.
///
/// Distinct from "empty": a plugin dashboard may legitimately declare zero
/// widgets, and that must not make [`crate::dashboards`] answer for it.
fn seed_instance(w: ferris_core::ui_extensions::WidgetInstanceSpec) -> WidgetInstance {
    WidgetInstance {
        id: w.id,
        widget: w.widget,
        label: w.label,
        // A seed carries no chrome configuration: the host's defaults apply
        // until the Desk edits the instance. The WIT instance deliberately
        // stays unchanged (the app declares content, the host decides how to
        // frame it).
        show_title: None,
        subtitle: None,
        show_subtitle: None,
        params: w.params,
        // Seed geometry is already expressed in the stage's cells (the
        // desktop list in 64 × 36, the mobile list in 36 × 64).
        span: w.span,
        col: w.col,
        row: w.row,
        rows: w.rows,
        // The seed carries the style the instance declares; an absent one
        // stays absent and the Desk layers the definition's default, then the
        // host's, on top of it.
        style: w.style.map(style_spec),
        children: w.children.into_iter().map(seed_instance).collect(),
    }
}

/// The declared desktop and mobile widget lists of one app dashboard, or
/// `None` when no app with that owner declares a dashboard of that id.
fn registry_declared(
    owner: &str,
    dashboard: &str,
) -> Option<(Vec<WidgetInstance>, Vec<WidgetInstance>)> {
    ferris_core::ui_extensions::registered_ui()
        .into_iter()
        .find(|app| app.owner == owner)
        .and_then(|app| app.dashboards.into_iter().find(|d| d.id == dashboard))
        .map(|declared| {
            (
                declared.widgets.into_iter().map(seed_instance).collect(),
                declared
                    .mobile_widgets
                    .into_iter()
                    .map(seed_instance)
                    .collect(),
            )
        })
}

/// Whether the app/dashboard pair exists at all, for the `PUT` gate: a
/// dashboard is addressable when a plugin declares it **or** a `Dashboard`
/// document defines it. Existence is checked separately from the seed because a
/// dashboard with zero widgets is still a dashboard.
pub(super) async fn dashboard_exists(pool: &Db, owner: &str, dashboard: &str) -> bool {
    if registry_declared(owner, dashboard).is_some() {
        return true;
    }
    let owner = if owner == crate::dashboards::OWNER {
        None
    } else {
        Some(owner)
    };
    crate::dashboards::dashboard_widgets_for(pool, owner, dashboard)
        .await
        .is_some()
}

/// Derive a mobile layout from a desktop list when no explicit mobile list
/// exists. This is the only proportional mapping left: desktop 64 × 36 cells
/// map to mobile 36 × 64 cells. Explicit mobile lists keep their exact cells.
fn derive_mobile(widgets: Vec<WidgetInstance>) -> Vec<WidgetInstance> {
    widgets
        .into_iter()
        .map(|mut widget| {
            let mobile = Stage::MOBILE;
            let desktop = Stage::DESKTOP;
            widget.span = widget
                .span
                .map(|value| mobile.scale_columns_from(&desktop, value));
            widget.col = widget
                .col
                .map(|value| mobile.scale_columns_from(&desktop, value));
            widget.row = widget.row.map(|value| {
                u16::from(mobile.scale_rows_from(&desktop, u8::try_from(value).unwrap_or(u8::MAX)))
            });
            widget.rows = widget
                .rows
                .map(|value| mobile.scale_rows_from(&desktop, value));
            // Container children live in an inner grid whose box scales with
            // the container: map their relative cells by the same axis ratio.
            widget.children = derive_mobile(widget.children);
            widget
        })
        .collect()
}

/// The seed rows for one stage: the stage's own declared list, or the mobile
/// list derived proportionally from desktop when the app declared none.
fn stage_seed(
    desktop: Vec<WidgetInstance>,
    mobile: Vec<WidgetInstance>,
    stage: Stage,
) -> Vec<WidgetInstance> {
    if stage == Stage::MOBILE {
        if mobile.is_empty() {
            derive_mobile(desktop)
        } else {
            mobile
        }
    } else {
        desktop
    }
}

pub(super) fn registry_seed(
    owner: &str,
    dashboard: &str,
    stage: Stage,
) -> Option<Vec<WidgetInstance>> {
    registry_declared(owner, dashboard).map(|(desktop, mobile)| stage_seed(desktop, mobile, stage))
}

/// The declared seed of one dashboard: the registry entry's instances for a
/// plugin dashboard, or the widgets of the `Dashboard` document for the
/// [`crate::dashboards::OWNER`] owner, laid out by the shared placement rule.
/// Empty when neither declares it.
pub(super) async fn seed_widgets(
    pool: &Db,
    owner: &str,
    dashboard: &str,
    stage: Stage,
) -> Vec<WidgetInstance> {
    let mut widgets = if let Some(widgets) = registry_seed(owner, dashboard, stage) {
        widgets
    } else {
        let stored_owner = if owner == crate::dashboards::OWNER {
            None
        } else {
            Some(owner)
        };
        match crate::dashboards::dashboard_widgets_for(pool, stored_owner, dashboard).await {
            Some((desktop, mobile)) => stage_seed(desktop, mobile, stage),
            None => Vec::new(),
        }
    };
    normalize_widgets(owner, &mut widgets, stage);
    widgets
}
