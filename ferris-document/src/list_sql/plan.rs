use super::render::*;
use super::types::*;
use crate::filters::ListFilter;
use ferris_core::{Result, ValidationError, Value};
use ferris_db::sql::Ident;
use ferris_db::{Dialect, Stmt};
use ferris_schema::FieldMeta;

impl Plan {
    /// Build a plan from the column-backed part of a query.
    ///
    /// `columns` are the DocType's declared fields that own a physical column
    /// (the engine's effective shape). The value is bound with the type the
    /// column takes (`BIGINT`, `DOUBLE`, `BOOLEAN` or text), and ordering by one
    /// becomes a plain `ORDER BY` the column index can serve. Every other field
    /// stays in Rust and is returned as a [`Residual`].
    ///
    /// `dialect` is load-bearing for exact decimals: PostgreSQL/MySQL store
    /// `NUMERIC`/`DECIMAL` and can answer a range or `ORDER BY` exactly, while a
    /// new SQLite table stores canonical `TEXT` and must keep both in Rust
    /// ([`ResidualReason::DecimalNotOrderedInSqlite`]).
    ///
    /// Returns the plan plus every filter it could not represent, so the caller
    /// can keep evaluating those in Rust and log them.
    pub fn build(
        dialect: Dialect,
        filters: &std::collections::HashMap<String, Value>,
        filter_ops: &[ListFilter],
        search: Option<&str>,
        order_by: Option<&str>,
        columns: &[FieldMeta],
    ) -> (Self, Vec<Residual>) {
        let mut plan = Self {
            projection: SELECT_COLUMNS
                .iter()
                .map(|column| Projection::Column((*column).to_string()))
                .collect(),
            ..Self::default()
        };
        for field in columns {
            let already = plan
                .projection
                .iter()
                .any(|item| matches!(item, Projection::Column(name) if name == &field.fieldname));
            if !already {
                plan.projection
                    .push(Projection::Column(field.fieldname.clone()));
            }
        }
        let mut residual = Vec::new();

        for (field, value) in filters {
            // A declared field's column is authoritative.
            if let Some(declared) = declared_column(columns, field) {
                match declared_equality(declared, value) {
                    Ok(converted) => plan.predicates.push(Predicate::Eq {
                        column: field.clone(),
                        value: converted,
                    }),
                    Err(reason) => residual.push(Residual {
                        field: field.clone(),
                        reason,
                    }),
                }
                continue;
            }
            if let Some(converted) = represented_equality(field, value) {
                plan.predicates.push(Predicate::Eq {
                    column: field.clone(),
                    value: converted,
                });
                continue;
            }
            match pushdown_reason(field) {
                None => plan.predicates.push(Predicate::Eq {
                    column: field.clone(),
                    value: value.clone(),
                }),
                Some(reason) => residual.push(Residual {
                    field: field.clone(),
                    reason,
                }),
            }
        }

        // `matches_filters` ANDs the filters inside a group and ORs the groups
        // together, splitting whenever a filter carries `or`. Only a single
        // group is a plain conjunction, and only a plain conjunction can be
        // appended to a `WHERE` with `AND` — pushing one term of a disjunction
        // would turn "A OR B" into "A AND B" and drop every row that matched
        // only through the other side.
        let groups = group_count(filter_ops);
        if groups > 1 {
            for f in filter_ops {
                residual.push(Residual {
                    field: f.field.clone(),
                    reason: ResidualReason::Disjunction,
                });
            }
        } else {
            for f in filter_ops {
                // Declared fields have a real column, so the operator path can
                // push typed equality/in/range and text `LIKE`; a field with
                // no column stays in Rust.
                if let Some(declared) = declared_column(columns, &f.field) {
                    match declared_filter_predicate(declared, f, dialect) {
                        Ok(Some(predicate)) => plan.predicates.push(predicate),
                        Ok(None) => residual.push(Residual {
                            field: f.field.clone(),
                            reason: ResidualReason::UnsupportedOperator,
                        }),
                        Err(reason) => residual.push(Residual {
                            field: f.field.clone(),
                            reason,
                        }),
                    }
                    continue;
                }
                if let Some(predicates) = represented_filter(f) {
                    plan.predicates.extend(predicates);
                    continue;
                }
                match sql_predicate(f) {
                    Ok(Some(p)) => plan.predicates.push(p),
                    Ok(None) => residual.push(Residual {
                        field: f.field.clone(),
                        reason: ResidualReason::UnsupportedOperator,
                    }),
                    Err(reason) => residual.push(Residual {
                        field: f.field.clone(),
                        reason,
                    }),
                }
            }
        }

        // A substring search walks every string leaf of the document, so it is
        // a document predicate by construction and can never be pushed down.
        // It is recorded so the reason is visible rather than inferred.
        if let Some(needle) = search {
            if !needle.trim().is_empty() {
                residual.push(Residual {
                    field: "<search>".to_string(),
                    reason: ResidualReason::NotAColumn,
                });
            }
        }

        match order_by {
            Some(expr) if !expr.trim().is_empty() => {
                let mut tokens = expr.split_whitespace();
                let field = tokens.next().unwrap_or_default();
                let desc = tokens
                    .next()
                    .map(|t| t.eq_ignore_ascii_case("desc"))
                    .unwrap_or(false);
                if let Some(declared) = declared_column(columns, field)
                    && is_decimal_column(declared)
                    && dialect == Dialect::SQLite
                {
                    // A decimal stored as SQLite TEXT sorts lexicographically.
                    // PostgreSQL/MySQL answer it numerically from the native
                    // `NUMERIC`/`DECIMAL` column, so only SQLite keeps the
                    // order in Rust.
                    plan.order_in_rust = true;
                    residual.push(Residual {
                        field: field.to_string(),
                        reason: ResidualReason::DecimalNotOrderedInSqlite,
                    });
                } else if is_column_field(field) || declared_column(columns, field).is_some() {
                    plan.order_by = Some((OrderKey::Column(field.to_string()), desc));
                } else {
                    plan.order_in_rust = true;
                    residual.push(Residual {
                        field: field.to_string(),
                        reason: ResidualReason::OrderByNotAColumn,
                    });
                }
            }
            // No `order_by`: newest first, which is what the Desk expects and
            // what the engine used to hard-code as `ORDER BY modified DESC`.
            // `modified` is a column, so the default order is one SQL can serve
            // — and one `idx_modified` can use, which the previous unpaged
            // `SELECT` could not exploit because it sorted after materializing
            // every row.
            _ => {}
        }
        if plan.order_by.is_none() && !plan.order_in_rust {
            plan.order_by = Some((OrderKey::Column("modified".to_string()), true));
        }

        plan.residual = residual.len();
        (plan, residual)
    }

    /// Whether the plan narrows the row set at all.
    ///
    /// Ordering does not count: a plan with no predicates still carries the
    /// default `modified DESC` so SQL can serve the sort.
    pub fn filters_nothing(&self) -> bool {
        self.predicates.is_empty()
    }

    /// Whether ordering still has to happen in Rust.
    pub fn orders_in_rust(&self) -> bool {
        self.order_in_rust
    }

    /// Whether SQL saw *every* filter in the request.
    ///
    /// `false` whenever anything was left in [`Residual`]. Callers must not
    /// trust `COUNT(*)` for `total` in that case, because the count is over the
    /// pushed-down subset only. The leftover count is carried on the plan
    /// rather than recomputed from the [`Residual`] list so the two can never
    /// disagree.
    pub fn is_complete(&self) -> bool {
        self.residual == 0
    }

    /// How many filters stayed in Rust.
    pub fn residual_count(&self) -> usize {
        self.residual
    }

    /// Project the requested SQL-backed virtual fields.
    ///
    /// The expression is trusted Rust code (`register_virtual_field_sql`), not
    /// a caller value; the alias is the declared fieldname, so the row
    /// reconstructs through [`DocShape::row_to_document`]. A field the caller
    /// did not project is not added, which keeps an unrequested virtual out of
    /// the query.
    #[must_use]
    pub fn with_sql_virtuals(mut self, sql_virtuals: &[(FieldMeta, String)]) -> Self {
        for (field, expression) in sql_virtuals {
            let already = self.projection.iter().any(|item| match item {
                Projection::Column(name) => name == &field.fieldname,
                Projection::Expr { alias, .. } => alias == &field.fieldname,
            });
            if !already {
                self.projection.push(Projection::Expr {
                    sql: expression.clone(),
                    alias: field.fieldname.clone(),
                });
            }
        }
        self
    }

    /// Add an extra `WHERE` term the caller supplies, already trusted.
    ///
    /// Used for the engine's own `owner` narrowing when the policy reduces to
    /// "rows this caller owns". The column name is validated here rather than
    /// at the call site so there is one place that can emit it.
    pub fn with_equality(mut self, column: &str, value: Value) -> Result<Self> {
        Ident::new(column)?;
        self.predicates.push(Predicate::Eq {
            column: column.to_string(),
            value,
        });
        Ok(self)
    }

    /// Record the keyset boundary of a cursor page.
    ///
    /// `value` is the ordering field's value on the last row of the previous
    /// page, in the **document's** representation (RFC 3339 for a timestamp, a
    /// word for `docstatus`); [`order_column_value`] converts it to the column's
    /// domain here, so the SQL predicate binds a comparable value.
    ///
    /// A plan whose ordering still happens in Rust (the field has no column)
    /// keeps no SQL boundary: the engine applies the cursor after sorting the
    /// reconstructed documents, where the document representation is correct.
    ///
    /// # Errors
    ///
    /// Returns the `cursor` validation error when the value cannot be
    /// represented in the order column, instead of binding a value from another
    /// domain that would page the wrong rows.
    #[allow(clippy::result_large_err)]
    pub fn with_keyset(
        mut self,
        value: &Value,
        name: String,
        columns: &[FieldMeta],
    ) -> Result<Self> {
        if self.order_in_rust {
            return Ok(self);
        }
        let Some((OrderKey::Column(field), desc)) = &self.order_by else {
            return Ok(self);
        };
        if matches!(value, Value::Null) {
            return Err(invalid_cursor(
                "cursor row has no value for the ordering field",
            ));
        }
        let converted = order_column_value(field, value, columns)
            .ok_or_else(|| invalid_cursor("cursor value cannot be bound to the ordering column"))?;
        self.keyset = Some(KeyCursor {
            column: field.clone(),
            value: converted,
            name,
            desc: *desc,
        });
        Ok(self)
    }

    /// Add `column IN (values)`, for a predicate the caller resolved elsewhere.
    ///
    /// [`crate::ListQuery::only_names`] is the case that exists for: an API
    /// layer that keeps its own side table (`only_liked`) hands the engine a
    /// decision it cannot express as a document filter, and the engine turns it
    /// into a column predicate instead of re-filtering in Rust.
    pub fn with_in(mut self, column: &str, values: Vec<String>) -> Result<Self> {
        Ident::new(column)?;
        self.predicates.push(Predicate::In {
            column: column.to_string(),
            values: values.into_iter().map(Value::string).collect(),
        });
        Ok(self)
    }

    /// Add the `owner = ? OR name IN (...)` disjunction.
    ///
    /// This is the SQL spelling of "the rows I own **or** the documents shared
    /// with me", the shape `ReadScope::Owner` takes once `tab_share` adds names.
    /// It is pushed as one parenthesised OR group so the rest of the `WHERE`
    /// still ANDs with it; appending `owner = ?` and `name IN (...)` as two
    /// separate predicates would turn the union into an intersection and drop
    /// every shared document.
    ///
    /// The caller must keep the fallback path when the set exceeds the backend's
    /// bind ceiling; [`crate::engine::DocumentEngine::list_page`] decides that
    /// before calling here.
    pub fn with_owner_or_names(
        mut self,
        owner: &str,
        names: impl IntoIterator<Item = String>,
    ) -> Result<Self> {
        Ident::new("owner")?;
        Ident::new("name")?;
        self.or_group.push(Predicate::Eq {
            column: "owner".to_string(),
            value: Value::string(owner),
        });
        self.or_group.push(Predicate::In {
            column: "name".to_string(),
            values: names.into_iter().map(Value::string).collect(),
        });
        Ok(self)
    }

    /// Render every `WHERE` term with its parameters.
    ///
    /// The predicates are ANDed and the caller's optional or-group is appended
    /// as one parenthesised term, which is the only way to mix the two without
    /// changing the meaning of the user's filters.
    fn where_terms(&self, dialect: Dialect, params: &mut Vec<Value>) -> Result<Vec<String>> {
        let mut terms =
            Vec::with_capacity(self.predicates.len() + usize::from(!self.or_group.is_empty()));
        for predicate in &self.predicates {
            terms.push(render_predicate(predicate, dialect, params)?);
        }
        if !self.or_group.is_empty() {
            let mut group = Vec::with_capacity(self.or_group.len());
            for predicate in &self.or_group {
                group.push(render_predicate(predicate, dialect, params)?);
            }
            terms.push(format!("({})", group.join(" OR ")));
        }
        Ok(terms)
    }

    /// Render the `WHERE` body with its parameters, or `None` when empty.
    fn where_clause(&self, dialect: Dialect, params: &mut Vec<Value>) -> Result<Option<String>> {
        let terms = self.where_terms(dialect, params)?;
        if terms.is_empty() {
            return Ok(None);
        }
        Ok(Some(format!(" WHERE {}", terms.join(" AND "))))
    }

    /// The keyset boundary as a `WHERE` term, or `None` on the first page.
    ///
    /// The total order is `(column, name)` with `name` ascending even when the
    /// primary key is descending, so the term is
    /// `(column {<|>} ? OR (column = ? AND name > ?))`. It is written as an
    /// explicit disjunction rather than a row comparison because MySQL has no
    /// row constructors and SQLite's support is newer than the minimum the
    /// project targets.
    #[allow(clippy::result_large_err)]
    fn keyset_term(&self, dialect: Dialect) -> Result<Option<String>> {
        let Some(cursor) = &self.keyset else {
            return Ok(None);
        };
        let column = Ident::new(&cursor.column)?.quote(dialect);
        let name = Ident::new("name")?.quote(dialect);
        if cursor.column == "name" {
            // The ordering key already *is* the tiebreaker; a second pair would
            // only restate the same comparison.
            let operator = if cursor.desc { "<" } else { ">" };
            return Ok(Some(format!("{name} {operator} ?")));
        }
        let operator = if cursor.desc { "<" } else { ">" };
        Ok(Some(format!(
            "({column} {operator} ? OR ({column} = ? AND {name} > ?))"
        )))
    }

    /// Bind the keyset parameters in the order [`Self::keyset_term`] emits
    /// them.
    fn bind_keyset(&self, params: &mut Vec<Value>) {
        let Some(cursor) = &self.keyset else {
            return;
        };
        if cursor.column == "name" {
            params.push(Value::string(&cursor.name));
            return;
        }
        params.push(cursor.value.clone());
        params.push(cursor.value.clone());
        params.push(Value::string(&cursor.name));
    }

    /// Page with a keyset boundary instead of `LIMIT`/`OFFSET`.
    ///
    /// Used for migration-style paging (exports and any caller that supplies a
    /// cursor): a row inserted or removed while the walk runs cannot shift the
    /// page, because the next page starts *after a key*, not after N rows.
    /// `count` still ignores the boundary, so `total` stays the size of the
    /// filtered set.
    ///
    /// # Errors
    ///
    /// Returns an error when the plan has no keyset boundary or the SQL cannot
    /// be rendered.
    #[allow(clippy::result_large_err)]
    pub fn select_keyset(&self, table: &str, dialect: Dialect, limit: u32) -> Result<Stmt> {
        if self.keyset.is_none() {
            return Err(invalid_cursor("no keyset boundary was set"));
        }
        let mut params = Vec::new();
        let quoted = Ident::new(table)?.quote(dialect);
        let mut terms = self.where_terms(dialect, &mut params)?;
        terms.reserve(1);
        if let Some(term) = self.keyset_term(dialect)? {
            self.bind_keyset(&mut params);
            terms.push(term);
        }
        let where_sql = if terms.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", terms.join(" AND "))
        };
        let order = self.paging_order_clause(dialect)?;
        let sql = format!(
            "SELECT {} FROM {quoted}{where_sql}{order} LIMIT ?",
            self.projection_sql(dialect)?,
        );
        params.push(Value::from(i64::from(limit)));
        Ok(Stmt::new(sql, params))
    }

    /// The ordering field and direction SQL will apply, or `None` when ordering
    /// happens in Rust.
    ///
    /// The engine uses this to build the response cursor from the last row and
    /// to reject a cursor issued for another ordering.
    #[must_use]
    pub const fn sql_order(&self) -> Option<(&str, bool)> {
        match &self.order_by {
            Some((OrderKey::Column(field), desc)) if !self.order_in_rust => {
                Some((field.as_str(), *desc))
            }
            _ => None,
        }
    }

    /// Render the `ORDER BY` body, or `None` to leave the database's order.
    fn order_clause(&self, dialect: Dialect) -> Result<Option<String>> {
        let Some((key, desc)) = &self.order_by else {
            return Ok(None);
        };
        let direction = if *desc { "DESC" } else { "ASC" };
        Ok(Some(match key {
            OrderKey::Column(field) => {
                let column = Ident::new(field)?.quote(dialect);
                format!(" ORDER BY {column} {direction}")
            }
        }))
    }

    /// The quoted projection: the system columns plus every declared column.
    fn projection_sql(&self, dialect: Dialect) -> Result<String> {
        self.projection
            .iter()
            .map(|item| match item {
                Projection::Column(column) => Ident::new(column).map(|ident| ident.quote(dialect)),
                Projection::Expr { sql, alias } => {
                    // The expression is trusted Rust code; the alias is quoted
                    // exactly like a column so a declared fieldname with odd
                    // characters cannot break the statement.
                    let alias = Ident::new(alias)?.quote(dialect);
                    Ok(format!("({sql}) AS {alias}"))
                }
            })
            .collect::<Result<Vec<_>>>()
            .map(|quoted| quoted.join(", "))
    }

    /// The `ORDER BY` for a paging query: the requested order (or the engine's
    /// default) with `name` appended as the final key so the order is total.
    ///
    /// `LIMIT`/`OFFSET` has no notion of a set, so without a total order two
    /// identical requests over unchanged data can return the same row twice or
    /// skip one. The tiebreaker has to be the `name` **column** of the doctype,
    /// not the table identifier: the table name is not a column of the projected
    /// relation, so PostgreSQL rejects it (`column "tabX" does not exist`) and
    /// SQLite/MySQL treat the double-quoted token as a string constant, leaving
    /// the order partial on both. When the caller already ordered by `name`,
    /// that single key is total and appending it again would only read as if
    /// there were two.
    fn paging_order_clause(&self, dialect: Dialect) -> Result<String> {
        if matches!(&self.order_by, Some((OrderKey::Column(field), _)) if field == "name") {
            return Ok(self.order_clause(dialect)?.unwrap_or_default());
        }
        let tiebreaker = Ident::new("name")?.quote(dialect);
        match self.order_clause(dialect)? {
            Some(order) => Ok(format!("{order}, {tiebreaker} ASC")),
            None => Ok(format!(" ORDER BY {tiebreaker} ASC")),
        }
    }

    /// The paged `SELECT` for a plan whose every filter reached SQL.
    ///
    /// `LIMIT`/`OFFSET` are bound, not interpolated: they arrive as `u32` from
    /// a request body, and an interpolated integer would still be a value
    /// spliced into SQL text by a route that has been wrong about bodies before.
    ///
    /// Call this only when [`Plan::is_complete`] is `true`. With a residual
    /// filter outstanding it would page over the wrong row set and report a
    /// `total` that counts rows the caller cannot see.
    pub fn select_page(
        &self,
        table: &str,
        dialect: Dialect,
        limit: u32,
        offset: u32,
    ) -> Result<Stmt> {
        let mut params = Vec::new();
        let quoted = Ident::new(table)?.quote(dialect);
        let where_sql = self.where_clause(dialect, &mut params)?;
        // `name` breaks ties so paging is stable: without a total order two
        // requests over unchanged data can return the same row twice or skip
        // one, because `LIMIT`/`OFFSET` has no notion of a set.
        let order = self.paging_order_clause(dialect)?;
        let sql = format!(
            "SELECT {} FROM {quoted}{where_sql}{order} LIMIT ? OFFSET ?",
            self.projection_sql(dialect)?,
            where_sql = where_sql.unwrap_or_default(),
        );
        params.push(Value::from(i64::from(limit)));
        params.push(Value::from(i64::from(offset)));
        Ok(Stmt::new(sql, params))
    }

    /// The unpaged `SELECT` for a plan that must still be filtered in Rust.
    ///
    /// No `LIMIT`: the engine is going to drop rows it may not read, so a limit
    /// applied here would shorten a page that the Rust filter then shrinks
    /// further. This is the honest shape for that case and it is why
    /// [`Plan::is_complete`] has to be answered before paging.
    ///
    /// It does carry the `ORDER BY`, and it has to: the Rust path filters and
    /// then takes a page, so the rows it is handed must arrive in a defined
    /// order — without one, two identical requests over unchanged data page
    /// differently, which is the same class of bug as an unstable `LIMIT`.
    pub fn select_all(&self, table: &str, dialect: Dialect) -> Result<Stmt> {
        let mut params = Vec::new();
        let quoted = Ident::new(table)?.quote(dialect);
        let where_sql = self.where_clause(dialect, &mut params)?;
        let order = self.paging_order_clause(dialect)?;
        let sql = format!(
            "SELECT {} FROM {quoted}{where_sql}{order}",
            self.projection_sql(dialect)?,
            where_sql = where_sql.unwrap_or_default()
        );
        Ok(Stmt::new(sql, params))
    }

    /// [`Self::select_all`] with a hard ceiling on the rows it may materialise.
    ///
    /// The fallback list path filters in Rust, so it cannot push `LIMIT` into
    /// the page itself without shortening it. It can still bound the scan: this
    /// asks for `cap + 1` rows, and one extra row is the overflow signal the
    /// caller turns into a typed validation error before it reads any child
    /// table. Without the cap a single request over a large table materialised
    /// every row in memory.
    pub fn select_all_bounded(&self, table: &str, dialect: Dialect, cap: u32) -> Result<Stmt> {
        let mut params = Vec::new();
        let quoted = Ident::new(table)?.quote(dialect);
        let where_sql = self.where_clause(dialect, &mut params)?;
        let order = self.paging_order_clause(dialect)?;
        let sql = format!(
            "SELECT {} FROM {quoted}{where_sql}{order} LIMIT ?",
            self.projection_sql(dialect)?,
            where_sql = where_sql.unwrap_or_default()
        );
        // `cap + 1`: one row past the ceiling proves the scan would have been
        // larger. Saturating at `u32::MAX` keeps the extra row from wrapping.
        params.push(Value::from(i64::from(cap.saturating_add(1))));
        Ok(Stmt::new(sql, params))
    }

    /// The total row count for a plan whose every filter reached SQL.
    pub fn count(&self, table: &str, dialect: Dialect) -> Result<Stmt> {
        let mut params = Vec::new();
        let quoted = Ident::new(table)?.quote(dialect);
        let where_sql = self.where_clause(dialect, &mut params)?;
        let sql = format!(
            "SELECT COUNT(*) AS n FROM {quoted}{where_sql}",
            where_sql = where_sql.unwrap_or_default()
        );
        Ok(Stmt::new(sql, params))
    }
}

/// The typed failure a bad or stale cursor produces.
fn invalid_cursor(message: &str) -> ferris_core::Error {
    ferris_core::Error::Validation(ValidationError::InvalidValue {
        field: "cursor".to_string(),
        message: message.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::FilterOp;

    /// A `qty` `Int` column, the declared field the keyset tests order by.
    fn qty_columns() -> Vec<FieldMeta> {
        vec![FieldMeta {
            fieldname: "qty".to_string(),
            fieldtype: "Int".to_string(),
            ..Default::default()
        }]
    }

    fn filter(field: &str, op: FilterOp, value: &str) -> ListFilter {
        ListFilter {
            field: field.to_string(),
            op,
            value: Value::string(value),
            or: false,
        }
    }

    /// The owner-or-share union must be one parenthesised OR group ANDed with
    /// the rest; appending the two terms separately would turn the union into an
    /// intersection and drop every shared row.
    #[test]
    fn owner_or_shared_names_is_one_disjunction() {
        let plan = Plan::default()
            .with_equality("docstatus", Value::from(1i64))
            .unwrap()
            .with_owner_or_names(
                "ada@local",
                ["SHARED-1".to_string(), "SHARED-2".to_string()],
            )
            .unwrap();
        let stmt = plan.select_page("tabToDo", Dialect::SQLite, 20, 0).unwrap();
        let sql = stmt.sql();
        assert!(sql.contains("\"docstatus\" = ?"), "{sql}");
        assert!(
            sql.contains("(\"owner\" = ? OR \"name\" IN (?, ?))"),
            "{sql}"
        );
        // AND binds the group to the ordinary predicate; the OR is inside.
        assert!(sql.contains(" AND (\"owner\" = ?"), "{sql}");
        assert_eq!(stmt.params()[0], Value::from(1i64));
        assert_eq!(stmt.params()[1], Value::string("ada@local"));
    }

    /// The bounded fallback fetch carries `LIMIT cap + 1`, so the caller can see
    /// one row past the ceiling without materialising the whole table.
    #[test]
    fn a_bounded_scan_fetches_one_row_past_the_cap() {
        let plan = Plan::default();
        let stmt = plan
            .select_all_bounded("tabToDo", Dialect::SQLite, 5)
            .unwrap();
        assert!(stmt.sql().contains("LIMIT ?"), "{}", stmt.sql());
        assert_eq!(stmt.params().last(), Some(&Value::from(6i64)));
    }

    /// PERF-05: the Desk filter is written in document spelling (`submitted`),
    /// the column stores `1`. Binding the word would return no rows at all.
    #[test]
    fn a_docstatus_filter_is_bound_as_the_smallint() {
        let (plan, residual) = Plan::build(
            Dialect::SQLite,
            &std::collections::HashMap::new(),
            &[filter("docstatus", FilterOp::Equals, "submitted")],
            None,
            None,
            &[],
        );
        assert!(residual.is_empty(), "{residual:?}");
        let stmt = plan.select_page("tabToDo", Dialect::SQLite, 20, 0).unwrap();
        assert!(stmt.sql().contains("\"docstatus\" = ?"), "{}", stmt.sql());
        assert_eq!(stmt.params()[0], Value::from(1i64));
    }

    /// Case matters: the evaluator compares the stored word exactly, so a
    /// `Draft` filter matches nothing in Rust and must not become a hit here.
    #[test]
    fn a_docstatus_filter_with_other_case_stays_in_rust() {
        let (plan, residual) = Plan::build(
            Dialect::SQLite,
            &std::collections::HashMap::new(),
            &[filter("docstatus", FilterOp::Equals, "Draft")],
            None,
            None,
            &[],
        );
        assert_eq!(residual.len(), 1);
        assert!(!plan.is_complete());
    }

    /// A lifecycle range stays in Rust: the words' order is alphabetical, the
    /// column's is numeric, and the two answers differ.
    #[test]
    fn a_docstatus_range_is_not_pushed_as_a_number() {
        let (plan, residual) = Plan::build(
            Dialect::SQLite,
            &std::collections::HashMap::new(),
            &[filter("docstatus", FilterOp::Gt, "draft")],
            None,
            None,
            &[],
        );
        assert_eq!(residual.len(), 1);
        assert!(!plan.is_complete());
    }

    /// A keyset page is `WHERE` + the boundary and `LIMIT`, never `OFFSET`:
    /// that is the whole point of the cursor, and every dialect must render the
    /// same shape (only identifier quoting changes).
    #[test]
    fn a_keyset_page_binds_the_boundary_and_never_offsets() {
        let (plan, _) = Plan::build(
            Dialect::SQLite,
            &std::collections::HashMap::new(),
            &[],
            None,
            Some("qty asc"),
            &qty_columns(),
        );
        let plan = plan
            .with_keyset(&Value::from(42i64), "TODO-9".to_string(), &qty_columns())
            .expect("keyset");
        for dialect in [Dialect::SQLite, Dialect::Postgres, Dialect::MySQL] {
            let stmt = plan.select_keyset("tabToDo", dialect, 10).unwrap();
            assert!(stmt.sql().contains("qty"), "{}", stmt.sql());
            assert!(stmt.sql().contains("name"), "{}", stmt.sql());
            assert!(!stmt.sql().contains("OFFSET"), "{}", stmt.sql());
            // three boundary values plus the page length
            assert_eq!(stmt.params().len(), 4, "{}", stmt.sql());
            assert_eq!(stmt.params()[0], Value::from(42i64));
            assert_eq!(stmt.params()[2], Value::string("TODO-9"));
            assert_eq!(stmt.params()[3], Value::from(10i64));
        }
    }

    /// Descending is the mirror image: the row after the cursor is the one with
    /// a *smaller* key, while `name` still ascends as the tiebreaker.
    #[test]
    fn a_descending_keyset_pages_toward_smaller_keys() {
        let (plan, _) = Plan::build(
            Dialect::SQLite,
            &std::collections::HashMap::new(),
            &[],
            None,
            Some("qty desc"),
            &qty_columns(),
        );
        let plan = plan
            .with_keyset(&Value::from(42i64), "TODO-9".to_string(), &qty_columns())
            .expect("keyset");
        let stmt = plan.select_keyset("tabToDo", Dialect::SQLite, 10).unwrap();
        assert!(stmt.sql().contains("qty\" < ?"), "{}", stmt.sql());
        assert!(stmt.sql().contains("name\" > ?"), "{}", stmt.sql());
    }

    /// A cursor row with no ordering value cannot be keyed; that is a typed
    /// error instead of a page that silently restarts or stops.
    #[test]
    fn a_null_keyset_value_is_refused() {
        let (plan, _) = Plan::build(
            Dialect::SQLite,
            &std::collections::HashMap::new(),
            &[],
            None,
            Some("qty asc"),
            &qty_columns(),
        );
        let error = plan
            .with_keyset(&Value::Null, "TODO-9".to_string(), &qty_columns())
            .expect_err("null cannot key a page");
        assert!(matches!(
            error,
            ferris_core::Error::Validation(ferris_core::ValidationError::InvalidValue {
                ref field,
                ..
            }) if field == "cursor"
        ));
    }

    /// The default order is `modified desc`, whose column stores epoch seconds;
    /// the cursor carries RFC 3339 from the document and must be converted, or
    /// PostgreSQL binds text against `BIGINT`.
    #[test]
    fn a_timestamp_order_key_is_converted_to_epoch_seconds() {
        let (plan, _) = Plan::build(
            Dialect::SQLite,
            &std::collections::HashMap::new(),
            &[],
            None,
            None,
            &[],
        );
        let plan = plan
            .with_keyset(
                &Value::string("2026-01-02T03:04:05+00:00"),
                "TODO-9".to_string(),
                &[],
            )
            .expect("keyset");
        let stmt = plan.select_keyset("tabToDo", Dialect::SQLite, 10).unwrap();
        let expected = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05+00:00")
            .unwrap()
            .timestamp();
        assert_eq!(stmt.params()[0], Value::from(expected));
    }

    /// A date filter names the whole day; the half-open range is the exact SQL
    /// equivalent of the Rust precision-aware comparison.
    #[test]
    fn a_day_filter_becomes_the_exact_bucket_range() {
        let (plan, residual) = Plan::build(
            Dialect::SQLite,
            &std::collections::HashMap::new(),
            &[filter("creation", FilterOp::Equals, "2026-01-01")],
            None,
            None,
            &[],
        );
        assert!(residual.is_empty(), "{residual:?}");
        let stmt = plan.count("tabToDo", Dialect::SQLite).unwrap();
        assert!(stmt.sql().contains("\"creation\" >= ?"), "{}", stmt.sql());
        assert!(stmt.sql().contains("\"creation\" < ?"), "{}", stmt.sql());
        let start = stmt.params()[0].as_i64().unwrap();
        assert_eq!(stmt.params()[1].as_i64().unwrap(), start + 86_400);
    }

    /// `like` over a timestamp has no faithful SQL spelling and must not be
    /// silently dropped: it is reported as residual and stays in Rust.
    #[test]
    fn a_timestamp_like_stays_in_rust() {
        let (plan, residual) = Plan::build(
            Dialect::SQLite,
            &std::collections::HashMap::new(),
            &[filter("modified", FilterOp::Like, "2026-01")],
            None,
            None,
            &[],
        );
        assert_eq!(residual.len(), 1);
        assert!(!plan.is_complete());
    }
}
