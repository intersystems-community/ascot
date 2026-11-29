use tygr_objectscript::sql::desugar::Sugar;
use tygr_objectscript::sql::*;

use super::{SqlProcedureUse, Walk, Walker, name_of};

// The CTEs are tables of every query under the `WITH`.
impl<T: tygr::Grammar + Sugar> Walk for WithStatementCore<T>
where
    T::Core: Walk,
{
    fn walk(&self, w: &mut Walker) {
        w.push_frame();
        if let Some((with, _)) = &self.with_clause {
            with.walk(w)
        }
        self.body.walk(w);
        w.pop_frame()
    }
}

impl Walk for WithListElementCore {
    fn walk(&self, w: &mut Walker) {
        let cte = super::text(&self.name);
        w.current().ctes.push(cte);
        self.query.walk(w)
    }
}

// The CTEs are tables of every query under the `WITH`; the statement around its branches, whose
// `ORDER BY` and row limit see the first branch's names.
impl Walk for QueryExpressionCore {
    fn walk(&self, w: &mut Walker) {
        w.push_frame();
        if let Some((with, _)) = &self.with_clause {
            with.walk(w)
        }
        w.push_frame();
        w.current().branches = true;
        self.query.walk(w);
        self.order.walk(w);
        self.limit.walk(w);
        w.pop_frame();
        w.pop_frame()
    }
}

impl Walk for QueryExpressionBodyCore {
    fn walk(&self, w: &mut Walker) {
        self.first.walk(w);
        for (_, _, term) in &self.rest {
            term.walk(w)
        }
    }
}

impl<B: tygr::Grammar + Default + Sugar> Walk for QueryTermCore<B> {
    fn walk(&self, w: &mut Walker) {
        match self {
            QueryTermCore::Paren(_, query) => query.walk(w),
            QueryTermCore::Plain(_, query) => query.walk(w),
        }
    }
}

impl Walk for QuerySpecificationCore {
    // In the order SQL evaluates the clauses, so that each name is bound before it is used.
    fn walk(&self, w: &mut Walker) {
        w.push_frame();
        let (clauses, tail): (_, &dyn Walk) = match &self.top_or_limit {
            TopOrLimitCore::Top { clauses, order, .. } => (clauses, order),
            TopOrLimitCore::Limit { clauses, limit } => (clauses, limit),
        };
        clauses.from.walk(w);
        clauses.where_clause.walk(w);
        clauses.group.walk(w);
        clauses.having.walk(w);
        for (option, _) in &self.options {
            option.walk(w)
        }
        self.quantifier.walk(w);
        clauses.select_list.walk(w);
        clauses.into.walk(w);
        tail.walk(w);
        w.pop_frame()
    }
}

impl Walk for SelectOptionCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            SelectOptionCore::RowLimit(_, value) | SelectOptionCore::RowOffset(_, value) => {
                value.walk(w)
            }
            _ => {}
        }
    }
}

impl Walk for SelectItemCore {
    fn walk(&self, w: &mut Walker) {
        if let SelectItemCore::Expr { expr, alias } = self {
            expr.walk(w);
            if let Some(alias) = alias {
                w.alias(&alias.name)
            }
        }
    }
}

impl Walk for FromClauseCore {
    fn walk(&self, w: &mut Walker) {
        self.tables.walk(w)
    }
}

impl<B: tygr::Grammar + Default + Sugar> Walk for TableReferenceListCore<B> {
    fn walk(&self, w: &mut Walker) {
        self.first.walk(w)
    }
}

impl<B: tygr::Grammar + Default + Sugar> Walk for TableReferenceCore<B> {
    fn walk(&self, w: &mut Walker) {
        let TableReferenceCore::Join(table) = self;
        table.walk(w)
    }
}

impl<B: tygr::Grammar + Default + Sugar> Walk for JoinedTableCore<B> {
    fn walk(&self, w: &mut Walker) {
        self.primary.walk(w);
        for (_, join) in &self.joins {
            join.walk(w)
        }
    }
}

impl Walk for JoinCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            JoinCore::Cross { table, .. } | JoinCore::Natural { table, .. } => table.walk(w),
            JoinCore::Qualified { table, spec, .. } => {
                table.walk(w);
                if let (_, JoinSpecificationCore::On { condition, .. }) = spec {
                    condition.walk(w)
                }
            }
        }
    }
}

impl<B: tygr::Grammar + Default + Sugar> Walk for TablePrimaryCore<B> {
    fn walk(&self, w: &mut Walker) {
        match self {
            TablePrimaryCore::Plain(_, table) => table.walk(w),
            TablePrimaryCore::Paren(_, table) => table.walk(w),
        }
    }
}

impl Walk for NamedTableCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            NamedTableCore::TableValuedFunction(function, alias) => {
                let args = (function.args.wrapped.as_ref()).map_or(0, |(args, _)| args.items.len());
                w.call(&function.table.0, args, SqlProcedureUse::Table);
                w.table(None, alias.as_ref());
                if let Some((args, _)) = &function.args.wrapped {
                    args.walk(w)
                }
            }
            NamedTableCore::Lateral(_, _, query, alias) => {
                w.table(None, alias.as_ref());
                query.walk(w)
            }
            NamedTableCore::JSONTable(_, alias) => w.table(None, alias.as_ref()),
            NamedTableCore::Table(name, alias) => w.table(Some(name_of(&name.0)), alias.as_ref()),
        }
    }
}

impl Walk for ParenthesizedTableCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            // The query first: a derived table is not in its own scope.
            ParenthesizedTableCore::Query(query, alias) => {
                query.walk(w);
                w.table(None, alias.as_ref())
            }
            ParenthesizedTableCore::JoinedTable(joined) => joined.walk(w),
        }
    }
}

impl Walk for TopOrderCore {
    fn walk(&self, w: &mut Walker) {
        let TopOrderCore::By(_, order) = self;
        order.walk(w)
    }
}

impl Walk for RowLimitCore {
    fn walk(&self, w: &mut Walker) {
        let RowLimitCore::OffsetFetch { offset, fetch } = self;
        offset.walk(w);
        fetch.walk(w)
    }
}

impl Walk for FetchFirstClauseCore {
    fn walk(&self, w: &mut Walker) {
        self.count.walk(w)
    }
}

// The query a statement reads, whose `ORDER BY` sees the first branch's names.
impl Walk for SourceQueryCore {
    fn walk(&self, w: &mut Walker) {
        w.push_frame();
        w.current().branches = true;
        self.query.walk(w);
        self.order.walk(w);
        w.pop_frame()
    }
}

impl Walk for CountCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            CountCore::HostVariable(host_var) => host_var.walk(w),
            CountCore::Literal(_) | CountCore::Marker(_) => {}
        }
    }
}

impl Walk for ResultOffsetClauseCore {
    fn walk(&self, w: &mut Walker) {
        self.count.walk(w)
    }
}
