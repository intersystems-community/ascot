use either::Either;
use tygr_objectscript::sql::desugar::Sugar;
use tygr_objectscript::sql::*;

use super::{Walk, Walker};

impl<B: tygr::Grammar + Default + Sugar> Walk for ValueExpressionCore<B> {
    fn walk(&self, w: &mut Walker) {
        self.first.walk(w);
        for (.., operand) in &self.rest {
            operand.walk(w)
        }
    }
}

impl<B: tygr::Grammar + Default + Sugar> Walk for OperandCore<B> {
    fn walk(&self, w: &mut Walker) {
        match self {
            OperandCore::Paren(_, expression) => expression.walk(w),
            OperandCore::Plain(_, term) => term.walk(w),
        }
    }
}

impl Walk for ValueExpressionPrimaryCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            ValueExpressionPrimaryCore::Builtin(f) => f.walk(w),
            ValueExpressionPrimaryCore::WindowFunction(window) => window.walk(w),
            ValueExpressionPrimaryCore::AggregateFunction(agg) => agg.walk(w),
            ValueExpressionPrimaryCore::Unary { term, .. } => term.walk(w),
            ValueExpressionPrimaryCore::ExtrinsicFunction(f) => f.args.walk(w),
            ValueExpressionPrimaryCore::Case(case) => case.walk(w),
            ValueExpressionPrimaryCore::Query(query) => query.walk(w),
            ValueExpressionPrimaryCore::Call(f) => {
                w.function(f);
                f.args.walk(w)
            }
            ValueExpressionPrimaryCore::HostVariable(host_var) => host_var.walk(w),
            ValueExpressionPrimaryCore::Column(column) => w.column(column),
            ValueExpressionPrimaryCore::Macro(..)
            | ValueExpressionPrimaryCore::Literal(_)
            | ValueExpressionPrimaryCore::ParameterMarker(_)
            | ValueExpressionPrimaryCore::SpecialSystemVariable(_)
            | ValueExpressionPrimaryCore::Niladic(..)
            | ValueExpressionPrimaryCore::Null(_) => {}
        }
    }
}

impl<T1: tygr::Grammar + Sugar, T2: tygr::Grammar + Sugar> Walk for RRCore<T1, T2>
where
    T1::Core: Walk,
    T2::Core: Walk,
{
    fn walk(&self, w: &mut Walker) {
        self.arg1.walk(w);
        self.arg2.walk(w)
    }
}

impl<T1: tygr::Grammar + Sugar, T2: tygr::Grammar + Sugar, T3: tygr::Grammar + Sugar> Walk
    for RRRCore<T1, T2, T3>
where
    T1::Core: Walk,
    T2::Core: Walk,
    T3::Core: Walk,
{
    fn walk(&self, w: &mut Walker) {
        self.arg1.walk(w);
        self.arg2.walk(w);
        self.arg3.walk(w)
    }
}

impl<T1: tygr::Grammar + Sugar, T2: tygr::Grammar + Sugar> Walk for ROCore<T1, T2>
where
    T1::Core: Walk,
    T2::Core: Walk,
{
    fn walk(&self, w: &mut Walker) {
        self.arg1.walk(w);
        if let Some((_, arg2)) = &self.arg2 {
            arg2.walk(w)
        }
    }
}

impl<T1: tygr::Grammar + Sugar, T2: tygr::Grammar + Sugar, T3: tygr::Grammar + Sugar> Walk
    for ROOCore<T1, T2, T3>
where
    T1::Core: Walk,
    T2::Core: Walk,
    T3::Core: Walk,
{
    fn walk(&self, w: &mut Walker) {
        self.arg1.walk(w);
        if let Some((_, arg2, arg3)) = &self.rest {
            arg2.walk(w);
            if let Some((_, arg3)) = arg3 {
                arg3.walk(w)
            }
        }
    }
}

impl<T1: tygr::Grammar + Sugar, T2: tygr::Grammar + Sugar, T3: tygr::Grammar + Sugar> Walk
    for RROCore<T1, T2, T3>
where
    T1::Core: Walk,
    T2::Core: Walk,
    T3::Core: Walk,
{
    fn walk(&self, w: &mut Walker) {
        self.arg1.walk(w);
        self.arg2.walk(w);
        if let Some((_, arg3)) = &self.arg3 {
            arg3.walk(w)
        }
    }
}

impl Walk for BuiltinCore {
    fn walk(&self, w: &mut Walker) {
        use BuiltinCore::*;
        match self {
            XmlConcat(x) => x.walk(w),
            XmlElement(x) => x.walk(w),
            XmlForest(x) => x.walk(w),
            Cast(_, cast) => cast.walk(w),
            DateAdd(_, a) | DateDiff(_, a) => a.walk(w),
            DateName(_, a) | DateTrunc(_, a) => a.walk(w),
            DatePart(_, a) => a.walk(w),
            JSONArray(_, a) => {
                if let Some((items, _)) = &a.1.wrapped {
                    items.walk(w)
                }
            }
            JSONObject(_, a) => {
                if let Some((pairs, _)) = &a.1.wrapped {
                    pairs.walk(w)
                }
            }
            Predict(_, a) => with(w, &a.1.wrapped.with_clause),
            Probability(_, a) => {
                a.1.wrapped.for_clause.walk(w);
                with(w, &a.1.wrapped.with_clause)
            }
            SearchIndex(_, a) => {
                for (_, expression) in &a.1.wrapped.scalx_list {
                    expression.walk(w)
                }
            }
            TimestampAdd(_, a) => a.walk(w),
            TimestampDiff(_, a) => a.walk(w),
            ToVector(_, a) => a.walk(w),
            Trim(_, a) => a.walk(w),
            Odbc(a) => a.walk(w),
            CurrentTimestamp(_, a) | CurrentTime(_, a) => a.walk(w),
        }
    }
}

impl Walk for ODBCOnlyFunctionCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            ODBCOnlyFunctionCore::Convert(_, a) => a.walk(w),
            ODBCOnlyFunctionCore::IfNull(_, a) => a.walk(w),
            ODBCOnlyFunctionCore::User(..) => {}
        }
    }
}

impl Walk for DatePartCore {
    fn walk(&self, w: &mut Walker) {
        if let DatePartCore::HostVariable(host_var) = self {
            host_var.walk(w)
        }
    }
}

impl Walk for ExtendedDatePartCore {
    fn walk(&self, w: &mut Walker) {
        if let ExtendedDatePartCore::HostVariable(host_var) = self {
            host_var.walk(w)
        }
    }
}

impl Walk for JSONKeyValuePairsCore {
    fn walk(&self, w: &mut Walker) {
        for (key, _, value) in &self.0.items {
            key.walk(w);
            value.walk(w)
        }
    }
}

fn with<K>(w: &mut Walker, clause: &Option<(K, PredictWithCore)>) {
    if let Some((_, with)) = clause {
        with.walk(w)
    }
}

impl Walk for PredictWithCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            PredictWithCore::Unnamed(list) => list.walk(w),
            PredictWithCore::Named(assignments) => assignments.walk(w),
        }
    }
}

impl Walk for PredictAssignmentCore {
    fn walk(&self, w: &mut Walker) {
        self.expression.walk(w)
    }
}

impl Walk for TrimArgsCore {
    fn walk(&self, w: &mut Walker) {
        let TrimArgsCore::Full(_, chars, _, _, expr) = self;
        chars.walk(w);
        expr.walk(w)
    }
}

impl Walk for CastArgsCore {
    fn walk(&self, w: &mut Walker) {
        use CastTargetCore::*;
        self.expr.walk(w);
        match &self.cast_type {
            Binary(_, a)
            | Char(_, a)
            | Nchar(_, a)
            | Nvarchar(_, a)
            | Varbinary(_, a)
            | Varchar(_, a) => a.walk(w),
            Decimal(_, a) | Numeric(_, a) => {
                if let Some(a) = a {
                    a.wrapped.0.walk(w);
                    if let Some((_, scale)) = &a.wrapped.1 {
                        scale.walk(w)
                    }
                }
            }
            Bigint(_) | Bit(_) | Datetime(_) | Date(_) | Double(_) | Float(_) | Guid(_)
            | Integer(_) | Money(_) | Posixtime(_) | Real(_) | Smalldatetime(_) | Smallint(_)
            | Smallmoney(_) | Timestamp(_) | Time(_) | Tinyint(_) => {}
        }
    }
}

impl Walk for XMLElementCore {
    fn walk(&self, w: &mut Walker) {
        for (_, value) in &self.args.1.wrapped.1 {
            value.walk(w)
        }
    }
}

impl Walk for XMLValueCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            XMLValueCore::Concat(concat) => concat.walk(w),
            XMLValueCore::Attributes(attrs) => attrs.attrs.walk(w),
            XMLValueCore::Expr(expression) => expression.walk(w),
            XMLValueCore::Value2(value) => value.walk(w),
        }
    }
}

impl Walk for XMLContentCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            XMLContentCore::Element(element) => element.walk(w),
            XMLContentCore::Forest(forest) => forest.walk(w),
            XMLContentCore::Comment(..) => {}
        }
    }
}

impl Walk for XMLAttributeCore {
    fn walk(&self, w: &mut Walker) {
        self.expr.walk(w)
    }
}

impl Walk for XMLForestCore {
    fn walk(&self, w: &mut Walker) {
        self.items.walk(w)
    }
}

impl Walk for XMLConcatCore {
    fn walk(&self, w: &mut Walker) {
        self.values.walk(w)
    }
}

impl Walk for AggregateFunctionCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            AggregateFunctionCore::AggFuncArgs { arg, .. } => arg.walk(w),
            AggregateFunctionCore::CountStar(..) => {}
        }
    }
}

impl Walk for AggregateFunctionArgsCore {
    fn walk(&self, w: &mut Walker) {
        self.quantifier.walk(w);
        self.expr.walk(w);
        self.foreach.walk(w)
    }
}

impl Walk for SetQuantifierCore {
    fn walk(&self, w: &mut Walker) {
        if let SetQuantifierCore::Distinct { by, .. } = self {
            by.walk(w)
        }
    }
}

impl Walk for WindowFunctionCore {
    fn walk(&self, w: &mut Walker) {
        self.call.walk(w);
        let (partition, order, _) = &self.spec.wrapped;
        partition.walk(w);
        order.walk(w)
    }
}

impl Walk for WindowFunctionTypeCore {
    fn walk(&self, w: &mut Walker) {
        use WindowFunctionTypeCore::*;
        match self {
            RowNumber(..) | Rank(..) | DenseRank(..) | PercentRank(..) | CumeDist(..) => {}
            NTile(_, a)
            | FirstValue(_, a)
            | LastValue(_, a)
            | Sum(_, a)
            | Avg(_, a)
            | Min(_, a)
            | Max(_, a) => a.walk(w),
            NthValue(_, a) => a.walk(w),
            Lead(_, a) | Lag(_, a) => a.walk(w),
            Count(_, a) => {
                if let Either::Right(arg) = &a.1.wrapped {
                    arg.walk(w)
                }
            }
        }
    }
}

impl Walk for SortSpecificationCore {
    fn walk(&self, w: &mut Walker) {
        if let SortKeyCore::ValueExpression(expression) = &self.expr {
            expression.walk(w)
        }
    }
}

impl Walk for CaseCore {
    fn walk(&self, w: &mut Walker) {
        match &self.body {
            CaseBodyCore::Searched(whens) => whens.walk(w),
            CaseBodyCore::Simple(operand, whens) => {
                operand.walk(w);
                whens.walk(w)
            }
        }
        self.else_clause.walk(w)
    }
}

impl<T: tygr::Grammar + Sugar> Walk for WhenCore<T>
where
    T::Core: Walk,
{
    fn walk(&self, w: &mut Walker) {
        self.operand.walk(w);
        self.result.walk(w)
    }
}

impl Walk for ElseClauseCore {
    fn walk(&self, w: &mut Walker) {
        self.result.walk(w)
    }
}

impl<B: tygr::Grammar + Default + Sugar> Walk for BooleanValueExpressionCore<B> {
    fn walk(&self, w: &mut Walker) {
        self.first.walk(w);
        for OrBooleanTermCore::Or(_, _, and) in &self.rest {
            and.walk(w)
        }
    }
}

impl<B: tygr::Grammar + Default + Sugar> Walk for BooleanTermCore<B> {
    fn walk(&self, w: &mut Walker) {
        self.first.walk(w);
        for AndBooleanFactorCore::And(_, _, cond) in &self.rest {
            cond.walk(w)
        }
    }
}

impl<B: tygr::Grammar + Default + Sugar> Walk for BooleanFactorCore<B> {
    fn walk(&self, w: &mut Walker) {
        match self {
            BooleanFactorCore::Paren(_, condition) => condition.walk(w),
            BooleanFactorCore::Plain(_, factor) => factor.walk(w),
        }
    }
}

impl Walk for FactorCore {
    fn walk(&self, w: &mut Walker) {
        use FactorCore::*;
        match self {
            Not(_, condition) => condition.walk(w),
            Exists(_, _, _, query) => query.walk(w),
            ForSomeElement {
                column, predicate, ..
            } => {
                w.column(&column.wrapped);
                w.unchecked(&predicate.1)
            }
            ForSome {
                tables, condition, ..
            } => {
                w.push_frame();
                tables.walk(w);
                if let Some((_, condition)) = condition {
                    condition.walk(w)
                }
                w.pop_frame()
            }
            StarEq(_, lhs, _, _, _, rhs)
            | EqStar(_, lhs, _, _, _, rhs)
            | Compare(_, lhs, _, _, _, rhs) => {
                lhs.walk(w);
                rhs.walk(w)
            }
            IsNull(_, lhs, ..) | IsJSON(_, lhs, ..) => lhs.walk(w),
            Between(_, lhs, _, _, lower, _, _, upper) => {
                lhs.walk(w);
                lower.walk(w);
                upper.walk(w)
            }
            Like(_, lhs, _, _, pattern, escape) => {
                lhs.walk(w);
                pattern.walk(w);
                escape.walk(w)
            }
            In(_, lhs, _, _, _, list) => {
                lhs.walk(w);
                list.walk(w)
            }
            InList(_, lhs, _, _, expr, _)
            | Find(_, lhs, _, _, expr, _)
            | Pattern(_, lhs, _, _, expr) => {
                lhs.walk(w);
                expr.walk(w)
            }
            Contains(_, lhs, _, _, list) => {
                lhs.walk(w);
                list.walk(w)
            }
            Quantified(_, lhs, _, _, _, _, _, query) => {
                lhs.walk(w);
                query.walk(w)
            }
        }
    }
}

impl Walk for ForSomeConditionCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            ForSomeConditionCore::BooleanValueExpression(predicate) => predicate.walk(w),
            ForSomeConditionCore::GroupHaving(group, having) => {
                if let Some((group, _)) = group {
                    group.walk(w)
                }
                having.walk(w)
            }
        }
    }
}
