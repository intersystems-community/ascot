use either::Either;
use tygr::{Grammar, Print};
use tygr_objectscript::sql::desugar::Sugar;
use tygr_objectscript::sql::*;

use super::{Source, SqlProcedureUse, Walk, Walker, name_of, subquery};

impl Walk for StatementCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            StatementCore::SelectStatement(statement) => statement.walk(w),
            StatementCore::Insert(statement) => statement.walk(w),
            StatementCore::Update(statement) => statement.walk(w),
            StatementCore::Delete(statement) => statement.walk(w),
            StatementCore::ThroughStatement(thr) => w.unchecked(&thr.remote_statement.1),
            StatementCore::DDL(ddl) => w.unchecked(ddl),
            StatementCore::Declare(decl) => decl.walk(w),
            StatementCore::CursorStatement(ofc) => ofc.walk(w),
            StatementCore::TransactionStatement(tp) => tp.walk(w),
            StatementCore::Call(call) => call.walk(w),
            StatementCore::ExplainStatement(explain) => explain.walk(w),
            StatementCore::Truncate(truncate) => {
                w.each_once(truncate.options.iter().map(|(_, option)| option))
            }
            StatementCore::SetOption(_)
            | StatementCore::GrantStatement(_)
            | StatementCore::RevokeStatement(_)
            | StatementCore::SetMlConfigurationStatement(_)
            | StatementCore::CheckPrivilegeStatement(_)
            | StatementCore::Savepoint(_)
            | StatementCore::Lock(_)
            | StatementCore::Unlock(_) => {}
        }
    }
}

// The target table is the frame of the column list, the values, the `SET` and the `WHERE`: IRIS
// resolves a name in a VALUES list against it as in a SET (measured on 2026.2).
impl Walk for InsertStatementCore {
    fn walk(&self, w: &mut Walker) {
        w.push_frame();
        self.target.1.walk(w);
        self.values.1.walk(w);
        w.pop_frame()
    }
}

impl Walk for UpdateStatementCore {
    fn walk(&self, w: &mut Walker) {
        w.push_frame();
        match &self.body {
            UpdateStatementBodyCore::Update {
                target,
                assignment,
                from,
                where_clause,
                ..
            } => {
                target.walk(w);
                from.walk(w);
                where_clause.walk(w);
                assignment.1.walk(w)
            }
            UpdateStatementBodyCore::UpdateStats { table, .. } => {
                w.table(Source::Table(name_of(&table.0)), None)
            }
        }
        w.pop_frame()
    }
}

impl Walk for DeleteStatementCore {
    fn walk(&self, w: &mut Walker) {
        w.push_frame();
        self.target.1.walk(w);
        self.from.walk(w);
        self.where_clause.walk(w);
        w.pop_frame()
    }
}

impl Walk for TargetTableCore {
    fn walk(&self, w: &mut Walker) {
        let alias = self.alias.as_ref();
        match &self.target {
            TableOrSubqueryCore::Table(name) => w.table(Source::Table(name_of(&name.0)), alias),
            // The query first, as for a derived table.
            TableOrSubqueryCore::Subquery(query) => {
                query.walk(w);
                w.table(subquery(query), alias)
            }
        }
    }
}

impl Walk for InsertColumnsAndSourceCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            InsertColumnsAndSourceCore::ColumnList(list) => list.walk(w),
            InsertColumnsAndSourceCore::Query { columns, query } => {
                w.columns(columns);
                w.outside(query)
            }
            InsertColumnsAndSourceCore::DefaultValues { columns, .. } => w.columns(columns),
        }
    }
}

impl Walk for ColumnListCore {
    fn walk(&self, w: &mut Walker) {
        let ColumnListCore::Columns { columns, values } = self;
        w.columns(columns);
        values.walk(w)
    }
}

impl Walk for SetClauseCore {
    fn walk(&self, w: &mut Walker) {
        w.column(&self.column);
        self.value.walk(w)
    }
}

impl Walk for ValuesClauseCore {
    fn walk(&self, w: &mut Walker) {
        self.spec.walk(w)
    }
}

impl Walk for WhereConditionCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            WhereConditionCore::BooleanValueExpression(condition) => condition.walk(w),
            WhereConditionCore::CurrentOf { condition, .. } => condition.walk(w),
        }
    }
}

impl Walk for DeclareCursorCore {
    fn walk(&self, w: &mut Walker) {
        w.hosts.declares = Some(self.cursor_name.1.print());
        match &self.statement {
            DeclaredStatementCore::ExplainStatement(statement) => statement.walk(w),
            DeclaredStatementCore::SelectStatement(statement) => statement.walk(w),
        }
    }
}

impl Walk for CursorStatementCore {
    fn walk(&self, w: &mut Walker) {
        if let CursorStatementCore::Fetch { cursor, into, .. } = self {
            w.hosts.fetches = Some(cursor.print());
            into.walk(w)
        } else if let CursorStatementCore::Open { cursor, .. } = self {
            w.hosts.opens = Some(cursor.print())
        }
    }
}

impl Walk for CallStatementCore {
    fn walk(&self, w: &mut Walker) {
        let args = self
            .args
            .1
            .wrapped
            .as_ref()
            .map_or(0, |args| args.items.len());
        w.call(&self.routine.1, args, SqlProcedureUse::Call);
        w.call_args = true;
        self.args.walk(w);
        w.call_args = false;
        if let Some((.., names)) = &self.using {
            for name in &names.items {
                if let Either::Left(host) = name {
                    w.read(host)
                }
            }
        }
        if let Some((Either::Left(host), ..)) = &self.output {
            w.written(host)
        }
    }
}

impl Walk for ExplainStatementCore {
    fn walk(&self, w: &mut Walker) {
        for (_, option) in &self.options {
            if let ExplainOptionCore::Into(_, _, params) = option {
                for param in &params.items {
                    w.written(param)
                }
            }
        }
        self.statement.1.walk(w)
    }
}

impl Walk for TransactionStatementCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            TransactionStatementCore::StartTransaction(StartTransactionStatementCore {
                modes,
                ..
            })
            | TransactionStatementCore::SetTransaction(SetTransactionStatementCore {
                modes, ..
            }) => {
                if let Some((_, modes)) = modes {
                    modes.walk(w)
                }
            }
            TransactionStatementCore::Rollback(_)
            | TransactionStatementCore::TransactionOption(_) => {}
        }
    }
}

impl Walk for TransactionModeCore {
    fn walk(&self, w: &mut Walker) {
        if let TransactionModeCore::DiagnosticsSize { size, .. } = self {
            size.walk(w)
        }
    }
}

impl Walk for DDLCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            DDLCore::Create { what, .. } => what.walk(w),
            DDLCore::Collect {
                sample: Some((_, share)),
                ..
            } => w.sample_percent(share),
            DDLCore::TuneTable { options, .. } => {
                for (_, option) in options {
                    if let TuneOptionCore::SamplePercent(_, (_, share)) = option {
                        w.sample_percent(share)
                    }
                }
            }
            DDLCore::Alter {
                what: AlteredCore::View(definition),
                ..
            } => definition.walk(w),
            DDLCore::CancelQuery {
                id,
                cancel_scope,
                timeout,
                ..
            } => {
                id.walk(w);
                if let Some((_, scope)) = cancel_scope {
                    scope.walk(w)
                }
                if let Some((.., timeout)) = timeout {
                    timeout.walk(w)
                }
            }
            DDLCore::TrainModel {
                with_clause,
                source,
                ..
            }
            | DDLCore::ValidateModel {
                with_clause,
                source,
                ..
            } => {
                if let Some((_, with)) = with_clause {
                    with.walk(w)
                }
                if let Some((_, source)) = source {
                    source.walk(w)
                }
            }
            DDLCore::Load {
                spec:
                    LoadSpecificationCore::Data {
                        hints: Some(LoadHintsCore::Set(hints)),
                        ..
                    },
                ..
            } => w.each_once(hints.0.iter().map(|(hint, _)| hint)),
            _ => {}
        }
    }
}

impl Walk for CreatedCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            CreatedCore::View { definition, .. } => definition.walk(w),
            CreatedCore::Index {
                with_clause: Some((_, with)),
                ..
            } => w.index_options(with),
            CreatedCore::TableAs {
                with_clause, query, ..
            } => {
                if let Some((with, _)) = with_clause {
                    with.walk(w)
                }
                query.walk(w)
            }
            CreatedCore::Trigger { when, body, .. } => {
                if let Some((.., when)) = when {
                    when.walk(w)
                }
                body.1.walk(w)
            }
            CreatedCore::Model {
                source: Some((_, source)),
                ..
            } => source.walk(w),
            CreatedCore::Method(routine) => routine.spec.1.walk(w),
            CreatedCore::Query(routine) => routine.spec.1.walk(w),
            CreatedCore::Routine(routine) => routine.spec.1.walk(w),
            _ => {}
        }
    }
}

impl Walk for ViewDefinitionCore {
    fn walk(&self, w: &mut Walker) {
        if let Some((with, _)) = &self.with_clause {
            with.walk(w)
        }
        self.query.walk(w)
    }
}

impl Walk for TriggerBodyCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            TriggerBodyCore::Code(body) => body.walk(w),
            TriggerBodyCore::Statement { statement, .. } => statement.walk(w),
        }
    }
}

impl Walk for CodeBodyCore {
    fn walk(&self, w: &mut Walker) {
        if let CodeBodyCore::Sql(body) = self {
            body.walk(w)
        }
    }
}

impl Walk for MethodBodyCore {
    fn walk(&self, w: &mut Walker) {
        if let MethodBodyCore::Sql(body) = self {
            body.walk(w)
        }
    }
}

impl Walk for QueryBodyCore {
    fn walk(&self, w: &mut Walker) {
        if let QueryBodyCore::Sql(body) = self {
            body.walk(w)
        }
    }
}

impl Walk for SqlBodyCore {
    fn walk(&self, w: &mut Walker) {
        for (_, statement, _, _) in self.body.wrapped.iter() {
            match statement {
                Either::Left(ret) => ret.value.1.walk(w),
                Either::Right(statement) => statement.walk(w),
            }
        }
    }
}

impl Walk for ReturnValueCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            ReturnValueCore::Paren(value) => value.walk(w),
            ReturnValueCore::HostVariable(host_var) => host_var.walk(w),
            ReturnValueCore::Literal(..) | ReturnValueCore::Marker(_) => {}
        }
    }
}

impl<Body: Grammar + Sugar> Walk for CodeSpecificationCore<Body>
where
    Body::Core: Walk,
{
    fn walk(&self, w: &mut Walker) {
        self.params.walk(w);
        self.body.1.walk(w)
    }
}

impl Walk for ParameterDeclarationCore {
    fn walk(&self, _: &mut Walker) {}
}

impl Walk for ModelSourceCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            ModelSourceCore::Subquery { query, .. } => query.walk(w),
            ModelSourceCore::Inline {
                from,
                where_clause,
                group,
                having,
                order,
                limit,
            } => {
                from.walk(w);
                if let Some((_, condition)) = where_clause {
                    condition.walk(w)
                }
                if let Some((_, group)) = group {
                    group.walk(w)
                }
                if let Some((_, having)) = having {
                    having.walk(w)
                }
                order.walk(w);
                limit.walk(w)
            }
        }
    }
}

impl Walk for TrainWithCore {
    fn walk(&self, w: &mut Walker) {
        if let TrainWithCore::Assignment(assignment) = self {
            for (_, _, value) in &assignment.items {
                value.walk(w)
            }
        }
    }
}

impl Walk for WithExpressionCore {
    fn walk(&self, w: &mut Walker) {
        if let WithExpressionCore::ValueExpression(expression) = self {
            expression.walk(w)
        }
    }
}
