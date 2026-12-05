//! `GET /api/search` — bounded, permission-aware global search.

use axum::{
    Json,
    extract::{Query, State},
    response::{IntoResponse, Response},
};
use ferris_core::{Error, Value};
use serde::Deserialize;

use crate::ApiState;

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    #[serde(default)]
    pub q: String,
}

const SEARCH_PER_DOCTYPE: u32 = 4;
pub(super) const SEARCH_MAX_TOTAL: usize = 40;

/// Hard ceiling on `Global Search Settings.max_results`.
///
/// The stored value is operator input, and one keystroke must not be able to
/// turn a global search into an unbounded response. A configured value above
/// this is clamped, not trusted.
pub(super) const SEARCH_MAX_TOTAL_CAP: usize = 200;

/// Hard ceiling on the number of DocTypes one query walks.
///
/// The search term is never pushed into SQL: `DocumentEngine::list` filters the
/// term in Rust, so every candidate DocType costs a table read (bounded by
/// [`SEARCH_PER_DOCTYPE`] only after the page is materialised). An install with
/// hundreds of searchable DocTypes must not pay for all of them per keystroke.
const SEARCH_MAX_DOCTYPES: usize = 32;

/// DocTypes the palette always includes, even when their declaration did not
/// opt into `Global Search`.
///
/// Pages and saved reports are navigation targets in Frappe's Awesomebar, not
/// only documents somebody tagged as searchable. They still go through the
/// engine as the caller, so `Permission::Read` is what decides whether a row
/// appears.
const CATEGORY_DOCTYPES: &[&str] = &["Page", "Web Page", "Report"];

/// The kind the client groups one hit under.
pub(super) fn search_kind(doctype: &str) -> &'static str {
    match doctype {
        "Page" | "Web Page" => "page",
        "Report" => "report",
        _ => "document",
    }
}

/// Where a hit opens.
///
/// Every stored row opens the generic document form. That is the only route
/// the Desk SPA always serves for a row: a `Web Page`'s public URL is rendered
/// by the website server on a full load, not by the client router, and its form
/// carries the "view on site" link.
pub(super) fn search_route(meta: &ferris_schema::DoctypeMeta, name: &str) -> String {
    format!("/desk/{}/{}/{}", meta.module, meta.name, name)
}

/// Whether a DocType contributes hits to this endpoint.
pub(super) fn is_searchable(meta: &ferris_schema::DoctypeMeta) -> bool {
    !meta.hidden
        && !meta.is_child_table
        && !meta.is_virtual
        && !meta.is_single
        && (meta.in_global_search || CATEGORY_DOCTYPES.contains(&meta.name.as_str()))
}

/// `GET /api/search?q=...` — case-insensitive search across the DocTypes that
/// opt in with `in_global_search`, returning name/title/route hits grouped by
/// the client.
///
/// This is a **bounded SQL scan, not an index**: the term is matched by the
/// document engine's residual filter (`ferris-document`'s list plan keeps a
/// substring search in Rust because it walks every string leaf), and the
/// response is capped by `Global Search Settings.max_results`,
/// [`SEARCH_MAX_TOTAL_CAP`] and [`SEARCH_MAX_DOCTYPES`]. The framework does not
/// maintain a search index, so a hit set is always consistent with the live
/// documents and honours `Permission::Read`.
///
/// Each DocType is read as the ambient caller, with its metadata attached to the
/// context so field-level redaction applies to anything the engine returns; a
/// DocType the caller cannot read is skipped silently (indistinguishable from
/// "no match", which leaks nothing), while any other engine failure aborts the
/// request instead of pretending there were no results.
pub async fn search(
    State(state): State<std::sync::Arc<ApiState>>,
    Query(qs): Query<SearchQuery>,
) -> Response {
    match run_search(&state.pool, &qs.q, None).await {
        Ok(rows) => Json(rows).into_response(),
        Err(error) => crate::router::error_response(error),
    }
}

/// Run the global search as the ambient caller.
///
/// `limit` overrides the stored `Global Search Settings.max_results`; both are
/// still clamped to [`SEARCH_MAX_TOTAL_CAP`], so a caller can ask for fewer
/// hits but never for an unbounded response. The HTTP route and the
/// `search.query` base method share this runner, so both walk the same
/// DocTypes under the same `Permission::Read` policy.
///
/// # Errors
///
/// A storage, validation or serialization failure from a DocType the caller
/// may read. A DocType the caller cannot read is skipped as "no match".
pub async fn run_search(
    pool: &ferris_db::Db,
    q: &str,
    limit: Option<usize>,
) -> ferris_core::Result<Vec<Value>> {
    let q = q.trim().to_string();
    if q.is_empty() {
        return Ok(Vec::new());
    }

    // `Global Search Settings` (Build) is the install-wide switch for this
    // route: `enabled` turns the whole search off and `max_results` caps the
    // total hits returned. Read with the read check bypassed — it is the same
    // setting for everyone, so a caller without `Read` on it must still feel
    // its effect. A missing row simply means "use the compiled defaults".
    // A search is a GET: never materialise the settings row here.
    let settings = crate::store::DocStore::read_single_system(pool, "Global Search Settings")
        .await
        .ok();
    if settings
        .as_ref()
        .and_then(|s| s.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return Ok(Vec::new());
    }
    let max_total = match limit {
        Some(limit) => limit.clamp(1, SEARCH_MAX_TOTAL_CAP),
        None => resolve_max_total(settings.as_ref()),
    };

    let mut out: Vec<Value> = Vec::new();
    let mut scanned = 0usize;
    // Sequential on purpose: `ferris-api` does not depend on `futures` (and
    // adding a crate for one call site is not justified), while a `JoinSet`
    // would need the ambient user re-scoped into every spawned task and would
    // lose the early-exit budget (`out.len() >= max_total`) the loop relies on.
    // The DocType ceiling above is what bounds the work.
    // Pages and reports are navigation targets, so the bounded scan visits them
    // before it can spend its budget on ordinary documents.
    let mut doctypes = ferris_schema::list_doctypes();
    doctypes.sort_by_key(|name| (!CATEGORY_DOCTYPES.contains(&name.as_str()), name.clone()));
    for name in doctypes {
        if out.len() >= max_total || scanned >= SEARCH_MAX_DOCTYPES {
            break;
        }
        let Some(meta) = ferris_schema::get_doctype(&name) else {
            continue;
        };
        if !is_searchable(&meta) {
            continue;
        }
        scanned += 1;
        let params = ferris_document::ListQuery {
            search: Some(q.clone()),
            limit: Some(SEARCH_PER_DOCTYPE),
            ..Default::default()
        };
        // Search reads as the ambient caller so the engine's `Permission::Read`
        // check applies (§C2). This route iterates *every* searchable DocType,
        // so without it a single query returned matches from the whole
        // installation to anyone authenticated. A DocType the caller cannot
        // read simply yields no hits, which is indistinguishable from "no
        // match" and leaks nothing.
        //
        // The identity comes from the ambient task user, which
        // `bind_ambient_user` scopes on this router. It is absent only if the
        // route is reached without that layer, and then every row is refused —
        // fail closed, which is the right way round for a search endpoint.
        let mut read_ctx = ferris_document::EngineContext::new(name.clone(), "");
        // Attach the DocType metadata so `redact_read` masks `Password`/`Secret`
        // fields (and drops fields the caller may not read) on everything the
        // engine hands back. The hit response only exposes name/title, but the
        // engine's intermediate documents must still be redacted.
        read_ctx.meta = Some(meta.as_ref());
        read_ctx.user = ferris_document::current_user();
        let docs = match ferris_document::DocumentEngine::new(pool.clone())
            .list(&read_ctx, &params)
            .await
        {
            Ok((docs, _)) => docs,
            // A denied DocType is "no match"; leaking that it exists is worse.
            Err(Error::Authz(_)) => continue,
            // A storage/validation failure is not "no results": report it.
            Err(e) => return Err(e),
        };
        for doc in docs {
            if out.len() >= max_total {
                break;
            }
            let rec_name = doc
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let title = search_title(&meta, &doc, &rec_name);
            let route = search_route(&meta, &rec_name);
            out.push(Value::from(serde_json::json!({
                "kind": search_kind(&name),
                "doctype": name.clone(),
                "name": rec_name,
                "title": title,
                "module": meta.module.clone(),
                "route": route,
            })));
        }
    }
    Ok(out)
}

fn search_title(meta: &ferris_schema::DoctypeMeta, doc: &Value, name: &str) -> String {
    if let Some(field) = &meta.title_field {
        if let Some(v) = doc.get(field).and_then(|v| v.as_str()) {
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    for field in &meta.search_fields {
        if let Some(v) = doc.get(field).and_then(|v| v.as_str()) {
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    name.to_string()
}

/// Apply the stored cap and the hard ceiling to `Global Search Settings`.
pub(super) fn resolve_max_total(settings: Option<&Value>) -> usize {
    settings
        .and_then(|s| s.get("max_results"))
        .and_then(Value::as_i64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
        .unwrap_or(SEARCH_MAX_TOTAL)
        .min(SEARCH_MAX_TOTAL_CAP)
}
