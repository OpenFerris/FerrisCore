//! The host-owned reusable widget catalog.

use super::registry::{Registration, register_app_ui};
use super::specs::{AppUiSpec, GridSizeSpec, StyleSpec, WidgetDefSpec, WidgetParamSpec};

/// Build a [`WidgetParamSpec`] concisely (used by [`host_widget_defs`] and tests).
///
/// `group` is the properties-dialog section the parameter belongs to; the
/// builder renders the form grouped by it, so a widget with three data
/// parameters and two presentation ones reads as two sections instead of one
/// flat list.
#[allow(clippy::too_many_arguments)] // a spec literal, not a callable API
pub(super) fn param(
    name: &str,
    label: &str,
    group: &str,
    value_type: &str,
    default: Option<&str>,
    options: &[&str],
    required: bool,
) -> WidgetParamSpec {
    WidgetParamSpec {
        name: name.into(),
        label: Some(label.into()),
        value_type: value_type.into(),
        default: default.map(str::to_string),
        options: options.iter().map(ToString::to_string).collect(),
        required,
        description: None,
        group: Some(group.into()),
        placeholder: None,
        depends_on: None,
        read_only: false,
        hidden: false,
    }
}

/// Same as [`param`] plus a help hint; the hint may itself be a catalogue key.
#[allow(clippy::too_many_arguments)]
fn param_described(
    name: &str,
    label: &str,
    group: &str,
    value_type: &str,
    default: Option<&str>,
    options: &[&str],
    required: bool,
    description: &str,
) -> WidgetParamSpec {
    let mut spec = param(name, label, group, value_type, default, options, required);
    spec.description = Some(description.into());
    spec
}

/// A footprint hint a host widget declares alongside its parameters, in exact
/// stage cells (desktop 64 × 36 or mobile 36 × 64).
const fn size(span: u8, rows: u8) -> GridSizeSpec {
    GridSizeSpec { span, rows }
}

/// The appearance a host widget declares as its default: **no surface**.
///
/// The host widgets are sections of the dashboard, not cards on top of it.
/// Only the inner padding is declared; the background, border, radius and
/// shadow stay absent, so the tile paints on the board itself. A user can
/// still override any of those fields per instance.
fn style(padding: u8) -> StyleSpec {
    StyleSpec {
        padding: Some(padding),
        ..StyleSpec::default()
    }
}

/// The host's own reusable widget catalog.
///
/// The parametrized replacements for the dashboards that used to be hardcoded
/// views (`/` landing and `/dashboard/:name`). Registered under owner `"host"`
/// by `ferris-server::build_router`; rendered natively by the Desk — they
/// never travel the `/plugins/*` asset or SSR channels.
#[must_use]
pub fn host_widget_defs() -> Vec<WidgetDefSpec> {
    vec![
        WidgetDefSpec {
            name: "stat".into(),
            label: "Stat".into(),
            component: "host-stat".into(),
            kind: "stat".into(),
            params: vec![
                param("doctype", "DocType", "Data", "doctype", None, &[], true),
                param("title", "Title", "Presentation", "string", None, &[], false),
                param_described(
                    "docstatus",
                    "views.widget.param.docstatus",
                    "Data",
                    "string",
                    Some("all"),
                    &["all", "draft", "submitted", "cancelled"],
                    false,
                    "views.widget.param.docstatus_description",
                ),
                param_described(
                    "filters",
                    "views.widget.param.filters",
                    "Data",
                    "JSON",
                    Some("[]"),
                    &[],
                    false,
                    "views.widget.param.filters_description",
                ),
                param_described(
                    "aggregate",
                    "views.widget.param.aggregate",
                    "Data",
                    "string",
                    Some("count"),
                    &["count", "sum", "avg", "min", "max"],
                    false,
                    "views.widget.param.aggregate_description",
                ),
                param_described(
                    "field",
                    "views.widget.param.field",
                    "Data",
                    "string",
                    None,
                    &[],
                    false,
                    "views.widget.param.field_description",
                ),
            ],
            description: Some(
                "Count or aggregate a numeric field of a DocType, optionally filtered, as a stat card.".into(),
            ),
            requires: None,
            events: Vec::new(),
            icon: Some("hash".into()),
            category: Some("Metrics".into()),
            preview: Some("/static/previews/stat.svg".into()),
            size: Some(size(16, 3)),
            // No declared minimum: the dashboard layout floors a host KPI at
            // 3 × 3 stage cells.
            min: None,
            mobile_size: Some(size(9, 5)),
            mobile_min: None,
            style: Some(style(6)),
            visible_in_editor: None,
            renderer: Some("stat".into()),
            version: Some("1".into()),
            code_path: None,
            script: None,
            stylesheet: None,
            ssr: None,
        },
        WidgetDefSpec {
            name: "trend".into(),
            label: "Trend".into(),
            component: "host-trend".into(),
            kind: "chart".into(),
            params: vec![
                param("doctype", "DocType", "Data", "doctype", None, &[], true),
                param("title", "Title", "Presentation", "string", None, &[], false),
                param("days", "Days", "Data", "number", Some("30"), &[], false),
                param_described(
                    "date_field",
                    "views.widget.param.date_field",
                    "Data",
                    "string",
                    Some("creation"),
                    &[],
                    false,
                    "views.widget.param.date_field_description",
                ),
                param_described(
                    "filters",
                    "views.widget.param.filters",
                    "Data",
                    "JSON",
                    Some("[]"),
                    &[],
                    false,
                    "views.widget.param.filters_description",
                ),
                param_described(
                    "aggregate",
                    "views.widget.param.aggregate",
                    "Data",
                    "string",
                    Some("count"),
                    &["count", "sum", "avg", "min", "max"],
                    false,
                    "views.widget.param.aggregate_description",
                ),
                param_described(
                    "field",
                    "views.widget.param.field",
                    "Data",
                    "string",
                    None,
                    &[],
                    false,
                    "views.widget.param.field_description",
                ),
            ],
            description: Some(
                "A daily trend of counts or numeric aggregates over a date field, as a chart.".into(),
            ),
            requires: None,
            events: Vec::new(),
            icon: Some("chart-line".into()),
            category: Some("Charts".into()),
            preview: Some("/static/previews/chart.svg".into()),
            size: Some(size(32, 6)),
            min: Some(size(16, 6)),
            mobile_size: Some(size(18, 11)),
            mobile_min: Some(size(9, 11)),
            style: Some(style(6)),
            visible_in_editor: None,
            renderer: Some("trend".into()),
            version: Some("1".into()),
            code_path: None,
            script: None,
            stylesheet: None,
            ssr: None,
        },
        WidgetDefSpec {
            name: "table".into(),
            label: "Recent rows".into(),
            component: "host-table".into(),
            kind: "table".into(),
            params: vec![
                param("doctype", "DocType", "Data", "doctype", None, &[], true),
                param("title", "Title", "Presentation", "string", None, &[], false),
                param("limit", "Rows", "Data", "number", Some("10"), &[], false),
                param(
                    "order",
                    "Order",
                    "Data",
                    "string",
                    Some("desc"),
                    &["asc", "desc"],
                    false,
                ),
                param_described(
                    "filters",
                    "views.widget.param.filters",
                    "Data",
                    "JSON",
                    Some("[]"),
                    &[],
                    false,
                    "views.widget.param.filters_description",
                ),
                param_described(
                    "columns",
                    "views.widget.param.columns",
                    "Presentation",
                    "JSON",
                    Some("[]"),
                    &[],
                    false,
                    "views.widget.param.columns_description",
                ),
            ],
            description: Some(
                "The most recent documents of a DocType, newest first, optionally filtered and with declared visible columns.".into(),
            ),
            requires: None,
            events: Vec::new(),
            icon: Some("table-2".into()),
            category: Some("Data".into()),
            preview: Some("/static/previews/table.svg".into()),
            size: Some(size(64, 6)),
            min: Some(size(32, 6)),
            mobile_size: Some(size(36, 11)),
            mobile_min: Some(size(18, 11)),
            style: Some(style(6)),
            visible_in_editor: None,
            renderer: Some("table".into()),
            version: Some("1".into()),
            code_path: None,
            script: None,
            stylesheet: None,
            ssr: None,
        },
        WidgetDefSpec {
            name: "action".into(),
            label: "Action".into(),
            component: "host-action".into(),
            kind: "action".into(),
            params: vec![
                param(
                    "label",
                    "views.widget.param.label",
                    "Presentation",
                    "string",
                    Some("Action"),
                    &[],
                    false,
                ),
                param_described(
                    "title",
                    "views.widget.param.title",
                    "Presentation",
                    "string",
                    None,
                    &[],
                    false,
                    "views.widget.param.action_title_description",
                ),
                param(
                    "action",
                    "Action",
                    "Data",
                    "string",
                    Some("navigate"),
                    &["navigate", "url", "method"],
                    false,
                ),
                param("route", "Route", "Data", "string", None, &[], false),
                param("href", "URL", "Data", "string", None, &[], false),
                param("method", "Method", "Data", "string", None, &[], false),
                param("args", "Arguments", "Data", "JSON", Some("{}"), &[], false),
                param_described(
                    "disabled",
                    "views.widget.param.disabled",
                    "Presentation",
                    "bool",
                    None,
                    &[],
                    false,
                    "views.widget.param.disabled_description",
                ),
                param(
                    "icon",
                    "Icon",
                    "Presentation",
                    "string",
                    Some(""),
                    &[],
                    false,
                ),
                param(
                    "variant",
                    "Variant",
                    "Presentation",
                    "string",
                    Some("default"),
                    &[
                        "default",
                        "primary",
                        "outline",
                        "secondary",
                        "ghost",
                        "destructive",
                        "danger",
                        "accent",
                        "warning",
                        "success",
                        "info",
                        "muted",
                        "bordered",
                        "link",
                    ],
                    false,
                ),
                param_described(
                    "conditions",
                    "views.widget.param.conditions",
                    "Data",
                    "JSON",
                    None,
                    &[],
                    false,
                    "views.widget.param.conditions_description",
                ),
            ],
            description: Some(
                "A button that fills the tile and runs one action: navigate to a Desk route, \
                 open a URL, or call a server method."
                    .into(),
            ),
            requires: None,
            events: Vec::new(),
            icon: Some("zap".into()),
            category: Some("Actions".into()),
            preview: None,
            size: Some(size(16, 3)),
            // No declared minimum: the dashboard layout floors a host action
            // at 2 × 2 stage cells like every host widget.
            min: None,
            mobile_size: Some(size(9, 5)),
            mobile_min: None,
            style: Some(style(0)),
            visible_in_editor: None,
            renderer: Some("action".into()),
            version: Some("1".into()),
            code_path: None,
            script: None,
            stylesheet: None,
            ssr: None,
        },
        WidgetDefSpec {
            name: "links".into(),
            label: "Links".into(),
            component: "host-links".into(),
            kind: "links".into(),
            params: vec![
                param("workspace", "Workspace", "Data", "string", None, &[], true),
                param("title", "Title", "Presentation", "string", None, &[], false),
            ],
            description: Some(
                "The workspace navigation: its grouped links, routes and URLs as a card.".into(),
            ),
            requires: None,
            events: Vec::new(),
            icon: Some("link".into()),
            category: Some("Navigation".into()),
            preview: None,
            size: Some(size(64, 6)),
            min: Some(size(32, 6)),
            mobile_size: Some(size(36, 11)),
            mobile_min: Some(size(18, 11)),
            style: Some(style(6)),
            visible_in_editor: None,
            renderer: Some("links".into()),
            version: Some("1".into()),
            code_path: None,
            script: None,
            stylesheet: None,
            ssr: None,
        },
        WidgetDefSpec {
            name: "container".into(),
            label: "Container".into(),
            component: "host-container".into(),
            kind: "container".into(),
            params: Vec::new(),
            description: Some("views.widget.container.description".into()),
            requires: None,
            events: Vec::new(),
            icon: Some("grid".into()),
            category: Some("Layout".into()),
            preview: None,
            size: Some(size(32, 12)),
            min: Some(size(11, 6)),
            mobile_size: Some(size(18, 21)),
            mobile_min: Some(size(6, 11)),
            style: Some(style(8)),
            visible_in_editor: None,
            renderer: Some("container".into()),
            version: Some("1".into()),
            code_path: None,
            script: None,
            stylesheet: None,
            ssr: None,
        },
    ]
}

/// Register the host's widget catalog (owner `"host"`). Called on every
/// `build_router`; idempotent, like `register_core_doctypes`.
#[must_use]
pub fn register_host_widgets() -> Registration {
    register_app_ui(
        "host",
        AppUiSpec {
            widgets: host_widget_defs(),
            ..AppUiSpec::default()
        },
    )
}
