//! Behavioural checks on the placement rule and the shared document key.
//!
//! They exercise the pure functions directly: the HTTP handlers need a router
//! and a signed-in caller, so their contract (the effective answer, the edit
//! gate) is covered by the router tests instead.

use super::layout::doc_name;
use super::seed::registry_seed;
use super::{normalize_widgets, sanitize_widgets};
use ferris_schema::contract;
use ferris_schema::contract::{DashboardConfig, WidgetInstance};

#[test]
fn sanitize_keeps_only_resolvable_unique_widgets_and_clamps_spans() {
    let widgets = vec![
        WidgetInstance {
            id: "a".to_string(),
            widget: "definitely-not-registered.kpi".to_string(),
            ..Default::default()
        },
        WidgetInstance {
            id: "b".to_string(),
            widget: "host.stat".to_string(),
            span: Some(99),
            ..Default::default()
        },
        WidgetInstance {
            id: "c".to_string(),
            widget: "host.stat".to_string(),
            span: Some(0),
            ..Default::default()
        },
        WidgetInstance {
            id: String::new(),
            widget: "host.trend".to_string(),
            ..Default::default()
        },
    ];

    // Register the host catalog so `host.stat`/`host.trend` resolve.
    let _ = ferris_core::ui_extensions::register_host_widgets();
    let sanitized = sanitize_widgets("host", &widgets, contract::Stage::DESKTOP);

    assert_eq!(sanitized.len(), 2, "invalid refs and blank ids are dropped");
    assert_eq!(sanitized[0].id, "b");
    assert_eq!(
        sanitized[0].span,
        Some(64),
        "99 clamps to the 64-column grid"
    );
    assert_eq!(sanitized[1].id, "c");
    assert_eq!(
        sanitized[1].span,
        Some(3),
        "0 is raised to the host.stat 3×3 stage-cell floor"
    );
    // Every kept widget leaves with a resolved cell, so the Desk renders
    // exactly what was stored.
    assert_eq!((sanitized[0].col, sanitized[0].row), (Some(0), Some(0)));
    assert!(sanitized.iter().all(|w| w.col.is_some() && w.row.is_some()));
}

/// The grid is fixed at 64 columns: a span within it survives, a wider one is
/// clamped to it, and `col` keeps the box in reach.
#[test]
fn sanitize_keeps_wide_spans_on_the_fixed_grid() {
    let _ = ferris_core::ui_extensions::register_host_widgets();
    let widgets = vec![WidgetInstance {
        id: "wide".to_string(),
        widget: "host.stat".to_string(),
        span: Some(40),
        col: Some(4),
        ..Default::default()
    }];
    let fixed = sanitize_widgets("host", &widgets, contract::Stage::DESKTOP);
    assert_eq!(fixed[0].span, Some(40), "40 columns fit the 64-column grid");
    assert_eq!(fixed[0].col, Some(4));

    let over = vec![WidgetInstance {
        id: "over".to_string(),
        widget: "host.stat".to_string(),
        span: Some(200),
        col: Some(40),
        ..Default::default()
    }];
    let clamped = sanitize_widgets("host", &over, contract::Stage::DESKTOP);
    assert_eq!(clamped[0].span, Some(64), "a past-grid span clamps to 64");
    assert_eq!(clamped[0].col, Some(0), "and the box stays inside");
}

/// The subtitle is free text from the editor: a real value is trimmed and a
/// whitespace-only one becomes "no subtitle", so the host falls back to the
/// definition's description. The chrome flags travel untouched.
#[test]
fn sanitize_trims_the_subtitle_and_keeps_the_chrome_flags() {
    let _ = ferris_core::ui_extensions::register_host_widgets();
    let widgets = vec![
        WidgetInstance {
            id: "a".to_string(),
            widget: "host.stat".to_string(),
            subtitle: Some("  En vivo  ".to_string()),
            show_title: Some(false),
            show_subtitle: Some(true),
            ..Default::default()
        },
        WidgetInstance {
            id: "b".to_string(),
            widget: "host.stat".to_string(),
            subtitle: Some("   ".to_string()),
            ..Default::default()
        },
    ];

    let sanitized = sanitize_widgets("host", &widgets, contract::Stage::DESKTOP);

    assert_eq!(sanitized.len(), 2);
    assert_eq!(sanitized[0].subtitle.as_deref(), Some("En vivo"));
    assert_eq!(sanitized[0].show_title, Some(false));
    assert_eq!(sanitized[0].show_subtitle, Some(true));
    assert!(sanitized[1].subtitle.is_none());
}

/// A host action keeps the fixed 2×2 stage-cell floor on both stages but can
/// grow taller than its minimum like any other widget.
#[test]
fn a_host_action_keeps_a_2x2_floor_and_can_grow_taller() {
    let _ = ferris_core::ui_extensions::register_host_widgets();
    let widgets = vec![WidgetInstance {
        id: "act".to_string(),
        widget: "host.action".to_string(),
        span: Some(1),
        rows: Some(6),
        ..Default::default()
    }];
    let desktop = sanitize_widgets("host", &widgets, contract::Stage::DESKTOP);
    assert_eq!(desktop[0].rows, Some(6), "height above the floor is kept");
    assert_eq!(desktop[0].span, Some(2), "raised to the 2-cell floor");
    let mobile = sanitize_widgets("host", &widgets, contract::Stage::MOBILE);
    assert_eq!(mobile[0].rows, Some(6), "height above the floor is kept");
    assert_eq!(mobile[0].span, Some(2), "raised to the 2-cell floor");

    let small = vec![WidgetInstance {
        id: "act".to_string(),
        widget: "host.action".to_string(),
        span: Some(1),
        rows: Some(1),
        ..Default::default()
    }];
    let kept = sanitize_widgets("host", &small, contract::Stage::DESKTOP);
    assert_eq!(kept[0].rows, Some(2), "height floors at 2 cells");
    assert_eq!(kept[0].span, Some(2), "width floors at 2 cells");

    // A button placed inside a container can grow past 2 inner cells too.
    let nested = vec![WidgetInstance {
        id: "box".to_string(),
        widget: "host.container".to_string(),
        span: Some(32),
        rows: Some(18),
        children: vec![WidgetInstance {
            id: "button".to_string(),
            widget: "host.action".to_string(),
            span: Some(4),
            rows: Some(5),
            ..Default::default()
        }],
        ..Default::default()
    }];
    let nested = sanitize_widgets("host", &nested, contract::Stage::DESKTOP);
    let button = &nested[0].children[0];
    assert_eq!((button.span, button.rows), (Some(4), Some(5)));
}

/// The host KPI keeps a 3×3 stage-cell floor on both stages even when the
/// catalogue carries no minimum or an old layout stored one cell.
#[test]
fn a_host_stat_keeps_a_3x3_minimum() {
    let _ = ferris_core::ui_extensions::register_host_widgets();
    let widgets = vec![WidgetInstance {
        id: "kpi".to_string(),
        widget: "host.stat".to_string(),
        span: Some(1),
        rows: Some(1),
        ..Default::default()
    }];
    let desktop = sanitize_widgets("host", &widgets, contract::Stage::DESKTOP);
    assert_eq!((desktop[0].span, desktop[0].rows), (Some(3), Some(3)));
    let mobile = sanitize_widgets("host", &widgets, contract::Stage::MOBILE);
    assert_eq!((mobile[0].span, mobile[0].rows), (Some(3), Some(3)));
}

#[test]
fn registry_seed_mirrors_the_registry_contract() {
    // The registry conversion is a plain field shim; prove it round-trips
    // the instance shape a seed carries.
    ferris_core::ui_extensions::register_app_ui(
        "example",
        ferris_core::ui_extensions::AppUiSpec {
            dashboards: vec![ferris_core::ui_extensions::DashboardSpec {
                id: "board".to_string(),
                route: "/example/board".to_string(),
                widgets: vec![ferris_core::ui_extensions::WidgetInstanceSpec {
                    id: "w1".to_string(),
                    widget: "example.kpi".to_string(),
                    label: None,
                    params: vec![("doctype".to_string(), "ToDo".to_string())],
                    span: Some(4),
                    col: Some(8),
                    row: Some(2),
                    rows: Some(3),
                    style: None,
                    children: Vec::new(),
                }],
                ..Default::default()
            }],
            widgets: vec![ferris_core::ui_extensions::WidgetDefSpec {
                name: "kpi".to_string(),
                component: "example-kpi".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );

    let mut seed =
        registry_seed("example", "board", contract::Stage::DESKTOP).expect("the app declares it");
    normalize_widgets("example", &mut seed, contract::Stage::DESKTOP);
    assert_eq!(seed.len(), 1);
    assert_eq!(seed[0].id, "w1");
    assert_eq!(
        seed[0].params[0],
        ("doctype".to_string(), "ToDo".to_string())
    );
    assert_eq!(seed[0].span, Some(4), "stage cells are declared directly");
    // The declared cell survives normalization unchanged.
    assert_eq!((seed[0].col, seed[0].row), (Some(8), Some(2)));
    assert_eq!(seed[0].rows, Some(3), "stage rows are declared directly");

    // Unknown owner/dashboard has no seed at all — distinct from "empty",
    // which is what lets a zero-widget plugin dashboard keep its own name.
    assert!(registry_seed("other", "board", contract::Stage::DESKTOP).is_none());
    assert!(registry_seed("example", "nope", contract::Stage::DESKTOP).is_none());
}

#[test]
fn doc_name_is_the_shared_primary_key() {
    // The row is shared by every user on purpose (plan C4): the name keys
    // the `(owner, dashboard)` pair, so two users editing the same
    // dashboard address the *same* row rather than two colliding ones.
    assert_eq!(doc_name("solmecbox", "planta"), "solmecbox:planta");
    // Distinct dashboards keep distinct names; the app owner is part of the
    // key, so two apps may each declare a dashboard called `planta`.
    assert_ne!(
        doc_name("solmecbox", "planta"),
        doc_name("solmecbox", "almacen")
    );
    assert_ne!(
        doc_name("solmecbox", "planta"),
        doc_name("otra-app", "planta")
    );
    let _ = contract::DashboardLayout::default();
}

/// A saved config is clamped on the way in, exactly like the geometry, and
/// an absent field survives as absent ("inherit") rather than becoming a
/// zero the Desk would draw.
///
/// There are two guards, deliberately: the fields are `u8`, so a value the
/// type cannot hold is rejected when the body parses (a loud 422), and
/// [`DashboardConfig::clamped`] caps the values the type *can* hold at the
/// semantic ceiling the grid can actually draw.
#[test]
fn a_saved_config_clamps_numbers_and_keeps_absent_fields_absent() {
    let raw: DashboardConfig = serde_json::from_value(serde_json::json!({
        "style": {
            "gap_px": 200,
            "columns": 200,
            "row_height_px": 200,
            "max_rows": 200,
            "background": "muted",
        },
    }))
    .expect("the config parses");
    let clamped = raw.clamped();
    assert_eq!(clamped.style.gap_px, Some(contract::MAX_GAP));
    assert_eq!(clamped.style.columns, Some(24));
    assert_eq!(clamped.style.row_height_px, Some(200));
    assert_eq!(clamped.style.max_rows, Some(200));
    // The fields the override did not declare stay absent — "inherit",
    // not "zero".
    assert_eq!(clamped.style.title_full_screen, None);
    assert_eq!(clamped.style.background.as_deref(), Some("muted"));
}

/// The seed carries the style the instance declares, so the layout answer
/// is self-contained: an instance with a declared style keeps it, and one
/// without stays without (the Desk layers the definition's default on top).
#[test]
fn the_seed_carries_declared_instance_styles() {
    ferris_core::ui_extensions::register_app_ui(
        "stylish",
        ferris_core::ui_extensions::AppUiSpec {
            dashboards: vec![ferris_core::ui_extensions::DashboardSpec {
                id: "board".to_string(),
                route: "/stylish/board".to_string(),
                widgets: vec![
                    ferris_core::ui_extensions::WidgetInstanceSpec {
                        id: "styled".to_string(),
                        widget: "stylish.kpi".to_string(),
                        style: Some(ferris_core::ui_extensions::StyleSpec {
                            background: Some("accent".to_string()),
                            padding: Some(20),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    ferris_core::ui_extensions::WidgetInstanceSpec {
                        id: "plain".to_string(),
                        widget: "stylish.kpi".to_string(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            widgets: vec![ferris_core::ui_extensions::WidgetDefSpec {
                name: "kpi".to_string(),
                component: "stylish-kpi".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );

    let seed =
        registry_seed("stylish", "board", contract::Stage::DESKTOP).expect("the app declares it");
    let styled = seed
        .iter()
        .find(|w| w.id == "styled")
        .expect("the styled instance");
    let style = styled.style.as_ref().expect("its style is copied");
    assert_eq!(style.background.as_deref(), Some("accent"));
    assert_eq!(style.padding, Some(20));
    assert!(
        style.background_custom.is_none(),
        "absent fields stay absent"
    );

    let plain = seed
        .iter()
        .find(|w| w.id == "plain")
        .expect("the plain instance");
    assert!(
        plain.style.is_none(),
        "an instance with no style keeps none"
    );
}

#[test]
fn sanitize_normalizes_container_children_and_drops_unknown_ones() {
    let _ = ferris_core::ui_extensions::register_host_widgets();
    let widgets = vec![WidgetInstance {
        id: "box".to_string(),
        widget: "host.container".to_string(),
        span: Some(32),
        col: Some(0),
        row: Some(0),
        rows: Some(16),
        children: vec![
            WidgetInstance {
                id: "kpi".to_string(),
                widget: "host.stat".to_string(),
                span: Some(1),
                rows: Some(1),
                ..Default::default()
            },
            WidgetInstance {
                id: "lost".to_string(),
                widget: "not.registered".to_string(),
                ..Default::default()
            },
            WidgetInstance {
                id: "plain".to_string(),
                widget: "host.stat".to_string(),
                children: vec![WidgetInstance {
                    id: "nested".to_string(),
                    widget: "host.stat".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        ],
        ..Default::default()
    }];
    let sanitized = sanitize_widgets("host", &widgets, contract::Stage::DESKTOP);
    assert_eq!(sanitized.len(), 1);
    let boxed = &sanitized[0];
    assert_eq!(boxed.id, "box");
    assert_eq!(boxed.span, Some(32));
    assert_eq!(boxed.rows, Some(16));
    assert_eq!(boxed.children.len(), 2);
    assert_eq!(boxed.children[0].id, "kpi");
    assert_eq!(
        (boxed.children[0].span, boxed.children[0].rows),
        (Some(3), Some(3)),
        "host.stat keeps its 3 × 3 floor on the inner stage"
    );
    assert_eq!(boxed.children[1].id, "plain");
    assert!(boxed.children[1].children.is_empty());
    assert!(
        boxed
            .children
            .iter()
            .all(|child| child.col.is_some() && child.row.is_some())
    );
}

/// An app dashboard can declare an independent mobile arrangement in exact
/// 36 × 64 cells while desktop keeps its 64 × 36 list; an empty mobile list
/// derives proportionally from desktop.
#[test]
fn independent_mobile_seed_uses_exact_cells_and_falls_back_to_desktop() {
    ferris_core::ui_extensions::register_app_ui(
        "mobile-seed",
        ferris_core::ui_extensions::AppUiSpec {
            dashboards: vec![ferris_core::ui_extensions::DashboardSpec {
                id: "board".to_string(),
                route: "/mobile-seed/board".to_string(),
                widgets: vec![ferris_core::ui_extensions::WidgetInstanceSpec {
                    id: "desktop".to_string(),
                    widget: "mobile-seed.kpi".to_string(),
                    span: Some(6),
                    col: Some(0),
                    row: Some(0),
                    rows: Some(2),
                    ..Default::default()
                }],
                mobile_widgets: vec![ferris_core::ui_extensions::WidgetInstanceSpec {
                    id: "mobile".to_string(),
                    widget: "mobile-seed.kpi".to_string(),
                    span: Some(12),
                    col: Some(0),
                    row: Some(0),
                    rows: Some(6),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            widgets: vec![ferris_core::ui_extensions::WidgetDefSpec {
                name: "kpi".to_string(),
                component: "mobile-seed-kpi".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let desktop = registry_seed("mobile-seed", "board", contract::Stage::DESKTOP)
        .expect("the app declares it");
    assert_eq!(desktop.len(), 1);
    assert_eq!(desktop[0].id, "desktop");
    assert_eq!(desktop[0].span, Some(6), "exact desktop cells");

    let mobile = registry_seed("mobile-seed", "board", contract::Stage::MOBILE)
        .expect("the app declares it");
    assert_eq!(mobile.len(), 1);
    assert_eq!(mobile[0].id, "mobile");
    assert_eq!(mobile[0].span, Some(12), "exact mobile cells");
    assert_eq!(mobile[0].rows, Some(6), "exact mobile rows");

    // Without an explicit mobile list the desktop rows are scaled to mobile.
    ferris_core::ui_extensions::register_app_ui(
        "mobile-fallback",
        ferris_core::ui_extensions::AppUiSpec {
            dashboards: vec![ferris_core::ui_extensions::DashboardSpec {
                id: "board".to_string(),
                route: "/mobile-fallback/board".to_string(),
                widgets: vec![ferris_core::ui_extensions::WidgetInstanceSpec {
                    id: "desktop".to_string(),
                    widget: "mobile-fallback.kpi".to_string(),
                    span: Some(32),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let fallback = registry_seed("mobile-fallback", "board", contract::Stage::MOBILE)
        .expect("the app declares it");
    assert_eq!(fallback[0].id, "desktop");
    assert_eq!(fallback[0].span, Some(18), "desktop 32 maps to mobile 18");
}
