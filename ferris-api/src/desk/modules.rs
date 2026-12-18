//! Rendering workspaces and their sidebar links into the `/api/modules` shape.

use std::collections::BTreeMap;

use ferris_core::User;
use ferris_core::workspaces::{WorkspaceItemKind, WorkspaceItemSpec, WorkspaceSpec};
use ferris_schema::contract::{DeskModule, DeskSidebarEntry, pretty_identifier};

use crate::workspace_store::StoredWorkspace;

/// Legacy/module-only rendering: group the reachable DocTypes per module.
pub(super) fn auto_modules() -> Vec<DeskModule> {
    doctype_modules(|_| true)
}

/// One workspace per schema module passing `keep`, listing its reachable
/// DocTypes. Ordering is deterministic (module name, then doctype name).
pub(super) fn doctype_modules(
    keep: impl Fn(&ferris_schema::DoctypeMeta) -> bool,
) -> Vec<DeskModule> {
    let mut by_module: BTreeMap<String, Vec<DeskSidebarEntry>> = BTreeMap::new();
    for meta in ferris_schema::list_doctypes_metas() {
        if meta.hidden || meta.is_child_table || meta.is_single || meta.is_virtual {
            continue;
        }
        if !keep(&meta) {
            continue;
        }
        let name = meta.name.clone();
        let mut entry = DeskSidebarEntry::doctype_link(&name, &meta.module);
        entry.title_field = meta.title_field.clone();
        entry.image_field = meta.image_field.clone();
        // A doctype may declare its own icon; it wins over the generic link.
        if let Some(icon) = meta.icon_field.clone() {
            entry.icon = Some(icon);
        }
        by_module
            .entry(meta.module.clone())
            .or_default()
            .push(entry);
    }
    by_module
        .into_iter()
        .map(|(module, items)| DeskModule {
            name: module.clone(),
            label: pretty_identifier(&module),
            module: module.clone(),
            icon: None,
            items,
            ..Default::default()
        })
        .collect()
}

/// Whether a declared sidebar item can still be rendered.
///
/// A doctype link is reachable only while its DocType is registered; a route or
/// URL needs a target; and a group is reachable when at least one of its
/// children is, so a group whose links all vanished is dropped rather than
/// opening an empty dropdown. `build_layout` uses this to keep dead links out of
/// the sidebar — the start-up message for the same declarations is
/// [`workspace_warnings`].
fn item_reaches_something(item: &WorkspaceItemSpec) -> bool {
    match item.kind() {
        WorkspaceItemKind::Doctype => item.doctype.as_deref().is_some_and(|dt| {
            ferris_schema::get_doctype(dt).is_some_and(|meta| !meta.is_child_table)
        }),
        WorkspaceItemKind::Route => item
            .route
            .as_deref()
            .is_some_and(|route| !route.trim().is_empty()),
        WorkspaceItemKind::Url => item
            .href
            .as_deref()
            .is_some_and(|href| !href.trim().is_empty()),
        WorkspaceItemKind::Group => item.children.iter().any(item_reaches_something),
    }
}

/// Declared doctype links whose DocType is not registered.
///
/// `build_layout` hides those items, so this is the start-up diagnostic the host
/// logs once (rather than on every request): a workspace declares a link the
/// desk cannot draw — a typo, or a DocType not yet implemented by its crate.
/// Resolution happens here rather than in `ferris-core` because the registry
/// lives in `ferris-schema`, which `ferris-core` cannot depend on
///.
pub fn workspace_warnings() -> Vec<String> {
    let mut warnings = Vec::new();
    for ws in ferris_core::workspaces::registered_workspaces() {
        collect_unresolved(&ws.name, &ws.items, &mut warnings);
    }
    warnings
}

fn collect_unresolved(workspace: &str, items: &[WorkspaceItemSpec], out: &mut Vec<String>) {
    for item in items {
        if !item.children.is_empty() {
            collect_unresolved(workspace, &item.children, out);
            continue;
        }
        if let Some(doctype) = item.doctype.as_deref() {
            match ferris_schema::get_doctype(doctype) {
                None => out.push(format!(
                    "workspace `{workspace}`: DocType `{doctype}` is not registered — \
                     the link is hidden"
                )),
                // A child table has no standalone list: its rows belong to a
                // parent document, so a sidebar link to one can only open an
                // empty/broken list. It is hidden like an unregistered link.
                Some(meta) if meta.is_child_table => out.push(format!(
                    "workspace `{workspace}`: DocType `{doctype}` is a child table — \
                     the link is hidden"
                )),
                Some(_) => {}
            }
        }
    }
}

/// Render one declared workspace into the `/api/modules` shape.
///
/// Only the sidebar items that still resolve are drawn: a declared link to a
/// DocType this install does not have would otherwise open an empty list (or, on
/// a Single, a form with no meta). The workspace itself stays even when every
/// item is dropped — it is still the app's grid tile and its module.
pub(super) fn workspace_module(ws: &WorkspaceSpec) -> DeskModule {
    let items: Vec<DeskSidebarEntry> = ws
        .items
        .iter()
        .filter(|item| item_reaches_something(item))
        .map(|item| workspace_item_json(item, &ws.name, &ws.module))
        .collect();
    DeskModule {
        name: ws.name.clone(),
        label: ws.label.clone(),
        module: ws.module.clone(),
        icon: ws.icon.clone(),
        dashboard: ws.dashboard.clone(),
        items: with_dashboard_first(items, &ws.name),
        ..Default::default()
    }
}

/// The first sidebar destination of every workspace: its native dashboard.
///
/// The link is derived, not stored: the workspace page is a fact of the routing
/// model (one board per workspace), so an app cannot forget it and an operator
/// cannot remove it from the links table. A declaration that already starts
/// with it is left untouched.
fn with_dashboard_first(items: Vec<DeskSidebarEntry>, workspace: &str) -> Vec<DeskSidebarEntry> {
    let route = format!("/desk/workspace/{workspace}");
    let already_first = items
        .first()
        .is_some_and(|item| item.kind == "route" && item.route.as_deref() == Some(route.as_str()));
    if already_first {
        return items;
    }
    let mut out = Vec::with_capacity(items.len() + 1);
    out.push(DeskSidebarEntry {
        kind: "route".to_string(),
        // The identifier stays English before the locale pass: a user's
        // sidebar preferences key on `name`, so a translated label must not
        // move the hidden/reordered row when the UI language changes.
        name: Some("Dashboard".to_string()),
        label: "Dashboard".to_string(),
        icon: Some("LayoutDashboard".to_string()),
        route: Some(route),
        ..DeskSidebarEntry::default()
    });
    out.extend(items);
    out
}

/// Render a stored page: the sidebar module plus the flags and blocks the page
/// endpoints serve.
///
/// The links go through the same dead-link filter as [`workspace_module`], so a
/// page does not grow a link the sidebar would have hidden merely because it was
/// fetched by name. Blocks are data, not schema: a chart that no longer exists
/// is still shown (its card says so) rather than silently dropped.
pub fn workspace_module_page(page: &StoredWorkspace) -> DeskModule {
    workspace_module_page_for(page, None)
}

/// [`workspace_module_page`] as `viewer` sees it: links behind a role the viewer
/// does not hold are removed, and the page carries the route it should open on
/// entry ([`crate::workspace_store::default_link_for`]).
pub fn workspace_module_page_for(page: &StoredWorkspace, viewer: Option<&User>) -> DeskModule {
    let spec = crate::workspace_store::spec_for_viewer(page, viewer);
    let mut module = workspace_module(&spec);
    module.standard = page.flags.standard;
    module.public = page.flags.public;
    module.for_user = page.flags.for_user.clone();
    module.sequence_id = page.flags.sequence_id;
    module.hidden = page.flags.hidden;
    module.parent_page = page.flags.parent_page.clone();
    module.kind = page.flags.kind.clone();
    module.roles = page.flags.roles.clone();
    module.dashboard = page.spec.dashboard.clone();
    module.default_route = default_route_for(page, &module.items, viewer);
    module.blocks = page.blocks.clone();
    module
}

/// The route a workspace opens for `viewer`, resolved against the entries it may
/// actually see. An unknown target falls back to the workspace dashboard, so a
/// stale default never strands the user on a dead route.
fn default_route_for(
    page: &StoredWorkspace,
    entries: &[DeskSidebarEntry],
    viewer: Option<&User>,
) -> Option<String> {
    let key = crate::workspace_store::default_link_for(page, viewer)?;
    let dashboard = format!("/desk/workspace/{}", page.spec.name);
    if key.eq_ignore_ascii_case("dashboard") {
        return Some(dashboard);
    }
    Some(find_entry_target(entries, &key).unwrap_or(dashboard))
}

/// The target of the entry matching `key`, by route/URL first and by stable
/// name/label after that. Group children are searched too.
fn find_entry_target(entries: &[DeskSidebarEntry], key: &str) -> Option<String> {
    fn by_target(entries: &[DeskSidebarEntry], key: &str) -> Option<String> {
        for entry in entries {
            if entry.route.as_deref() == Some(key) || entry.href.as_deref() == Some(key) {
                return entry.route.clone().or_else(|| entry.href.clone());
            }
            if !entry.children.is_empty() {
                if let Some(found) = by_target(&entry.children, key) {
                    return Some(found);
                }
            }
        }
        None
    }
    fn by_name(entries: &[DeskSidebarEntry], key: &str) -> Option<String> {
        for entry in entries {
            if entry.name.as_deref() == Some(key) || entry.label == key {
                if let Some(target) = entry.route.clone().or_else(|| entry.href.clone()) {
                    return Some(target);
                }
            }
            if !entry.children.is_empty() {
                if let Some(found) = by_name(&entry.children, key) {
                    return Some(found);
                }
            }
        }
        None
    }
    by_target(entries, key).or_else(|| by_name(entries, key))
}

/// Render one sidebar item (recursively for groups) into the API shape. Every
/// item carries a `kind` so the desk can render doctype links, internal
/// routes, external URLs and dropdowns from one contract.
fn workspace_item_json(
    item: &WorkspaceItemSpec,
    workspace: &str,
    module: &str,
) -> DeskSidebarEntry {
    let mut entry = DeskSidebarEntry {
        kind: item.kind().as_str().to_string(),
        // Stable identifier for route/url/group rows; `localize_entry` only
        // rewrites `label`, so the user's sidebar overlay survives a locale
        // switch.
        name: (!item.label.trim().is_empty()).then(|| item.label.clone()),
        label: item.label.clone(),
        icon: item.icon.clone(),
        ..Default::default()
    };

    match item.kind() {
        WorkspaceItemKind::Doctype => {
            let doctype = item.doctype.clone().unwrap_or_default();
            entry.name = Some(doctype.clone());
            entry.doctype = Some(doctype.clone());
            let mut route = item
                .route
                .clone()
                .unwrap_or_else(|| format!("/desk/workspace/{workspace}/{doctype}"));
            if let Some(filters) = item.filters.as_deref()
                && !filters.trim().is_empty()
            {
                route = format!("{route}?filters={}", urlencoding::encode(filters));
            }
            entry.route = Some(route);
            entry.label = if item.label.trim().is_empty() {
                pretty_identifier(&doctype)
            } else {
                item.label.clone()
            };

            let meta = ferris_schema::get_doctype(&doctype);
            entry.title_field = meta.as_ref().and_then(|m| m.title_field.clone());
            entry.image_field = meta.as_ref().and_then(|m| m.image_field.clone());
            if entry.icon.is_none() {
                entry.icon = meta.as_ref().and_then(|m| m.icon_field.clone());
            }
        }
        WorkspaceItemKind::Url => {
            entry.href = item.href.clone();
            entry.open_in_new_tab = item.open_in_new_tab;
        }
        WorkspaceItemKind::Route => {
            entry.route = item.route.clone();
        }
        WorkspaceItemKind::Group => {
            entry.children = item
                .children
                .iter()
                .filter(|child| item_reaches_something(child))
                .map(|child| workspace_item_json(child, workspace, module))
                .collect();
        }
    }

    entry
}
