//! The desugaring into the core form of the SQL grammar: a node a rule synthesizes stands at the source
//! of the node it replaces, and a leaf keeps its own.

use either::Either;
use tygr::{Parse, Print, Ranged};
use tygr_objectscript::sql::desugar::Desugar;
use tygr_objectscript::sql::*;

fn core_query(text: &str) -> QuerySpecificationCore {
    let sql = SQL::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
    let StatementCore::SelectStatement(statement) = sql.desugar().statement.ranged else {
        panic!("{text}")
    };
    let Some(QueryTermCore::QuerySpecification(query)) = statement.query.0.items.into_iter().next()
    else {
        panic!("{text}")
    };
    query.ranged
}

fn term_of(expr: &ValueExpressionCore) -> &Ranged<ValueExpressionPrimaryCore> {
    let Either::Right(term) = &expr.first else {
        panic!("parentheses")
    };
    term
}

fn clauses(query: &QuerySpecificationCore) -> &SelectClausesCore {
    let TopOrLimitCore::Limit { clauses, .. } = &query.top_or_limit else {
        panic!("TOP")
    };
    clauses
}

fn item_term(query: &QuerySpecificationCore, i: usize) -> &Ranged<ValueExpressionPrimaryCore> {
    let SelectItemCore::Expr { expr, .. } = &clauses(query).select_list.items[i].ranged else {
        panic!("a star")
    };
    term_of(expr)
}

/// A call's name and TRIM's blank stand at their term, a lifted NOT and its parenthesized condition at
/// the condition, and a comma's CROSS JOIN at the table entry.
#[test]
fn synthesized_nodes_stand_at_the_source_they_replace() {
    let text = "SELECT TRIM(b), %SQLUPPER c FROM t, u WHERE d NOT IN (1, 2)";
    let query = core_query(text);
    let at = |node: &Ranged<ValueExpressionPrimaryCore>| &text[node.range()];
    let ValueExpressionPrimaryCore::Builtin(trim) = &item_term(&query, 0).ranged else {
        panic!("{text}")
    };
    let BuiltinCore::Trim(_, (_, args)) = &**trim else {
        panic!("{text}")
    };
    let TrimArgsCore::Full(_, _, chars, ..) = &args.wrapped;
    assert_eq!(at(term_of(chars)), "TRIM(b)");
    let ValueExpressionPrimaryCore::Call(call) = &item_term(&query, 1).ranged else {
        panic!("{text}")
    };
    assert_eq!(&text[call.name.name.range()], "%SQLUPPER c");
    let clauses = clauses(&query);
    let TableReferenceCore::Join(tables) = &clauses.from.as_ref().unwrap().1.tables.first;
    assert_eq!(&text[tables.joins[0].1.range()], "u");
    let condition = &clauses
        .where_clause
        .as_ref()
        .unwrap()
        .1
        .prefixed
        .first
        .first;
    let Either::Right(not) = condition else {
        panic!("{text}")
    };
    let FactorCore::Not(_, _, inner) = &not.ranged else {
        panic!("{text}")
    };
    let Either::Left(paren) = &**inner else {
        panic!("{text}")
    };
    let Either::Right(factor) = &paren.wrapped.first.first else {
        panic!("{text}")
    };
    assert_eq!(&text[factor.range()], "d NOT IN (1, 2)");
}

/// The FETCH a row limit becomes stands at the LIMIT or TOP it replaces, the count and the WHERE at their
/// own, and an ODBC escape's literal at the literal.
#[test]
fn leaves_keep_their_source() {
    let limit = |text: &str| {
        let query = core_query(text);
        let TopOrLimitCore::Limit { clauses, limit } = query.top_or_limit else {
            panic!("{text}")
        };
        let RowLimitCore::OffsetFetch { fetch, .. } = limit;
        (clauses, fetch.unwrap().1)
    };
    let text = "SELECT {d '2020-01-01'} FROM t WHERE a = 1 LIMIT 10";
    let (clauses, fetch) = limit(text);
    assert_eq!(&text[fetch.keyword.range()], "LIMIT");
    let NestedCore::Bare(count) = &fetch.count;
    let CountCore::Literal(count) = count else {
        panic!("{text}")
    };
    assert_eq!(&text[count.range()], "10");
    assert_eq!(
        &text[clauses.where_clause.as_ref().unwrap().1.prefix.0.range()],
        "WHERE"
    );
    let SelectItemCore::Expr { expr, .. } = &clauses.select_list.items[0].ranged else {
        panic!("{text}")
    };
    let ValueExpressionPrimaryCore::Builtin(cast) = &term_of(expr).ranged else {
        panic!("{text}")
    };
    let BuiltinCore::Cast(_, (_, args)) = &**cast else {
        panic!("{text}")
    };
    assert_eq!(&text[term_of(&args.wrapped.expr).range()], "'2020-01-01'");

    let text = "SELECT TOP 2 a FROM t";
    assert_eq!(&text[limit(text).1.keyword.range()], "TOP");
}

/// A word printed to one text parts no words of another: the blanks before SELECT stay three.
#[test]
fn a_word_of_another_text_parts_none() {
    assert_eq!(Ident::simple("abc").print(), "abc");
    let text = "   SELECT a FROM t";
    assert_eq!(SQL::parse(text).unwrap().print(), text);
}

// On a wide stack: a parenthesis recurses a frame per level, past a test thread's 2 MiB.
#[test]
fn malformed_nested_parens_fail_fast() {
    let sql = format!(
        "SELECT a FROM t WHERE {}a = = 1{}",
        "(".repeat(20),
        ")".repeat(20)
    );
    let start = std::time::Instant::now();
    let parse = move || drop(SQL::parse(&sql));
    let thread = std::thread::Builder::new().stack_size(8 << 20);
    thread.spawn(parse).unwrap().join().unwrap();
    assert!(start.elapsed() < std::time::Duration::from_secs(1));
}
