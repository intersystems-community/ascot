//! The type checker. Entry points are `check_cls` (every member of a class) and `check_rtn` (a
//! macro-expanded routine); both return the `Diagnostic`s behind the README's "Diagnostics"
//! feature and collect inlay hints and cross-file references along the way.
//!
//! This file walks commands and expressions (`CheckCommand`/`CheckExprInner`), threading a `Flow`
//! (`flow.rs`) for what each local variable holds on the current path and a `CodeEnv` (`env.rs`)
//! for everything static around it. Submodules:
//! - `types.rs`: the type lattice (`Ty`, `MaybeTy`, `PowerTy`, ...) and signatures.
//! - `env.rs`: workspace/document/code-block environments; class and member resolution.
//! - `flow.rs`: flow-sensitive variable state, branch merging, loop handling.
//! - `builtins.rs`: typing rules for `$`-functions.
//! - `errors.rs`: the catalog of diagnostics (`TypeErrorKind`) and their messages.

// `TypeError`/`QuasiTypeError` carry diagnostic context and are legitimately large; they're
// returned rarely enough that boxing them isn't worth the churn.
#![allow(clippy::result_large_err)]

mod builtins;
mod env;
mod errors;
mod flow;
pub(crate) mod keywords;
mod pattern;
mod similar;
pub(crate) mod sql;
pub mod types;
mod zutil;

pub(crate) use similar::top_similar;

use either::Either::{self, Left, Right};
use env::*;
use flow::*;
use keywords::{Body, Dialect, Foreign, MethodKeywords, evaluate};
use std::collections::HashSet;
use std::{iter::once, ops::Deref};
use tygr::{IntoInner, OLC, Parse, Print, Ranged};
use tygr_objectscript::cos::VecSep;
use tygr_objectscript::cos::{KeywordKind, KeywordUse, Spelled};
use tygr_objectscript::sql::desugar::Desugar;
use types::*;

use crate::diagnostic_filter::Place;

pub(crate) use env::{DocumentEnv, Labels, Outputs, WorkspaceEnv, labels_of};
pub use errors::{
    ArgCount, Declared, Detail, DynamicGet, InRoutine, OverrideDifference, Suggestions,
    SuperclassOf, SyntaxScope, TypeErrorKind, TypeParamHint,
};
pub(crate) use errors::{
    Break, CommaSpace, Expansion, IntoTypeError, IrisLookup, QuasiTypeError, Replacement, TypeError,
};

trait CheckExprInner {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError>;

    fn to_ty<'a>(&self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<Ty, QuasiTypeError>
    where
        Self: Print,
    {
        let ty = self.to_power_ty(env, flow)?;
        flow.value(&ty, || self.print())
    }
}

// So `Ranged<Box<T>>` (boxed for size, ranged for precise error locations) resolves through
// `&Ranged<U>`'s blanket below with `U = Box<T>`, rather than method-call deref skipping straight
// past the `Ranged` to the unranged leaf.
impl<T: CheckExprInner> CheckExprInner for Box<T> {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        (**self).to_power_ty(env, flow)
    }
}

impl<T: CheckExprInner + Grammar> CheckExpr for &Ranged<T> {
    fn to_ranged_power_ty<'a>(
        self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<Ranged<PowerTy>, TypeError> {
        self.as_ref().to_ranged_power_ty(env, flow)
    }

    fn to_power_ty<'a>(self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<PowerTy, TypeError> {
        self.as_ref().to_power_ty(env, flow)
    }

    fn to_maybe_ty<'a>(self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<MaybeTy, TypeError> {
        self.as_ref().to_maybe_ty(env, flow)
    }

    fn to_ty<'a>(self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<Ty, TypeError> {
        self.as_ref().to_ty(env, flow)
    }
}

impl<T: CheckExprInner + Grammar> CheckExpr for Ranged<&T> {
    fn to_ranged_power_ty<'a>(
        self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<Ranged<PowerTy>, TypeError> {
        let ty = check_ranged(&self, env, flow, T::to_power_ty)?;
        Ok(self.map(|_| ty))
    }

    fn to_power_ty<'a>(self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<PowerTy, TypeError> {
        check_ranged(&self, env, flow, T::to_power_ty)
    }

    fn to_maybe_ty<'a>(self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<MaybeTy, TypeError> {
        Ok(self.to_power_ty(env, flow)?.to_maybe_ty(env))
    }

    fn to_ty<'a>(self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<Ty, TypeError> {
        check_ranged(&self, env, flow, T::to_ty)
    }
}

fn check_ranged<'a, T: Grammar, R>(
    expr: &Ranged<&T>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    check: impl FnOnce(&T, &CodeEnv<'a>, &mut Flow<'a>) -> Result<R, QuasiTypeError>,
) -> Result<R, TypeError> {
    flow.with_range(env.range(expr), |flow| {
        check(expr, env, flow).map_err(|err| {
            err.with_expr_text(|| expr.print())
                .into_error(|| env.range(expr))
        })
    })
}

use crate::{
    SourceMap,
    bindings::{self, Diagnostic, DiagnosticRelatedInformation, InlayHint, Location, RefMode},
    cos::{self, *},
    details::{
        self, DefaultValue, MemberDetails, MemberKindSpecificDetails, MemberNs, MethodDetails,
        ParameterDetails, WithRange,
    },
    macro_expand::Fidelity,
};

fn creates_hint(position: bindings::Position, creates: Vec<String>) -> Option<InlayHint> {
    (!creates.is_empty()).then(|| InlayHint {
        position,
        label: format!("[{}]", creates.join(", ")),
        padding_left: true,
        padding_right: true,
    })
}

fn trailing_hint(position: bindings::Position, label: impl Into<String>) -> InlayHint {
    InlayHint {
        position,
        label: label.into(),
        padding_left: true,
        padding_right: false,
    }
}

// Rebases a position between a method's own local text (header + body, starting at 0) and the
// whole document -- round-trips through a byte offset rather than composing (line, character)
// pairs directly, since the two `OLC`s don't share line numbers.
struct Shifter<'a> {
    body_olc: OLC,
    doc_olc: &'a OLC,
    body_start_offset: usize,
}

impl Shifter<'_> {
    fn position(&self, relative: bindings::Position) -> bindings::Position {
        self.doc_olc
            .position(self.body_olc.offset(relative) + self.body_start_offset)
    }

    fn range(&self, relative: bindings::Range) -> bindings::Range {
        relative.map(|position| self.position(position))
    }

    // The inverse of `position`.
    fn unposition(&self, absolute: bindings::Position) -> bindings::Position {
        self.body_olc
            .position(self.doc_olc.offset(absolute) - self.body_start_offset)
    }

    fn unrange(&self, absolute: bindings::Range) -> bindings::Range {
        absolute.map(|position| self.unposition(position))
    }
}

// A method's own text goes by this uri while it is checked. A location under it is relocated as
// `relocate_diagnostic` does; one under the document's, a member's declaration, is not. No host
// answers this uri, as one may an empty one, for an include file say.
const METHOD_LOCAL: &str = "\0";

fn relocate_local(
    range: &mut bindings::Range,
    related_information: &mut Vec<DiagnosticRelatedInformation>,
    source_map: &SourceMap,
    uri: &str,
    shifter: &Shifter,
) -> Option<Fidelity> {
    let expand = |range: &mut bindings::Range| {
        let (relocated, fidelity) = source_map.map_lsp_range(*range)?;
        let mut info = (fidelity == Fidelity::Inexact)
            .then(|| source_map.expansion_info(range.start, uri))
            .flatten();
        *range = shifter.range(relocated);
        if let Some(info) = &mut info
            && info.location.uri == uri
        {
            info.location.range = shifter.range(info.location.range);
        }
        Some((fidelity, info))
    };
    let (fidelity, info) = expand(range).unzip();
    let mut relocated: Vec<_> = info.flatten().into_iter().collect();
    for mut info in std::mem::take(related_information) {
        let hop = if info.location.uri == METHOD_LOCAL {
            info.location.uri = uri.to_string();
            // Not in the document: text an `#include` in the body supplied.
            let Some((_, hop)) = expand(&mut info.location.range) else {
                continue;
            };
            hop
        } else {
            None
        };
        relocated.push(info);
        relocated.extend(hop);
    }
    *related_information = relocated;
    fidelity
}

impl MethodDetails {
    fn check(
        &self,
        name: &str,
        keywords: &MethodKeywords,
        env: &DocumentEnv,
        cls: &ClassDocument,
    ) -> Result<(), TypeError> {
        let block = match &keywords.body {
            Body::Abstract => return Ok(()),
            Body::ObjectScript { block, .. } => block,
            // What is no ObjectScript has no variables to keep private.
            Body::Sql(..) | Body::Foreign(..) => &Some(vec![]),
        };
        if self.body.range.end.line - self.body.range.start.line > 10 {
            let mut position = self.body.range.end;
            position.character += 1;
            let kind = if self.is_class_method { "Class" } else { "" };
            let hint = trailing_hint(position, format!("{kind}Method {name}"));
            env.base.hint(hint);
        }
        // The body isn't ObjectScript, so argument-usage tracking (e.g. "assigned but never
        // read") doesn't apply — nothing below this ever sees the body to mark anything read.
        if let Body::Foreign(Foreign::Python, _) = keywords.body {
            return Ok(());
        }
        // Not a documented value of `Language`; the body is MultiValue Basic, unchecked.
        if let Body::Foreign(Foreign::Mvbasic, _) = keywords.body {
            undocumented_syntax(env.base, "`Language = mvbasic`", self.body.range);
            return Ok(());
        }
        let body_macros = cls.body_macros.borrow().clone();
        let expansion = env.base.workspace.expand_method_body(
            env.uri(),
            name,
            &self.header_text,
            self.body.it.as_str(),
            &cls.macro_definitions,
            &body_macros,
        );
        let (expanded, source_map, definitions, body_macros) = match expansion {
            Ok(result) => result,
            Err(diagnostic) => {
                env.base.add_soft_diagnostic(diagnostic);
                return Ok(());
            }
        };
        *cls.body_macros.borrow_mut() = body_macros;
        env.base.touch_includes(source_map.include_names.clone());
        let expanded_olc = OLC::new(&expanded);
        let method_env =
            DocumentEnv::new(env.base, &expanded_olc, METHOD_LOCAL).with_source_map(&source_map);
        method_env.pinned.set(env.pinned.get());
        let header_len = self.header_text.len();
        let shifter = Shifter {
            body_olc: OLC::new(&format!("{}{}", self.header_text, self.body.it)),
            doc_olc: env.olc(),
            body_start_offset: self.header_start,
        };
        // Measured on IRIS 2026.2: a `#;` line above the body's `{` is refused, one above a `}` on a
        // line of its own gives the routine a line, and a body that is one expression takes none.
        let code = matches!(&keywords.body, Body::ObjectScript { mode, .. }
            if !matches!(mode, Some(cos::CodeMode::Expression(_) | cos::CodeMode::Call(_))));
        let last = self.body.it.trim_end().len();
        if let Some(first) = (self.body.it.find('\n')).filter(|first| code && *first < last) {
            let body = self.header_start + header_len;
            let lines = env.olc().span(body + first + 1, body + last);
            env.places.borrow_mut().push((lines, Place::Code));
        }
        for diagnostic in &source_map.unresolved {
            let mut diagnostic = diagnostic.clone();
            diagnostic.range = shifter.range(diagnostic.range);
            env.base.add_soft_diagnostic(diagnostic);
        }
        let body_range = expanded_olc.span(header_len, expanded.len());
        // The signature's types are written relative to the class: its package and `Import`s.
        let qualified = |mut ty: Option<Ty>| {
            if let Some(ty) = &mut ty {
                env.base.qualify_ty(ty, &cls.class.name);
            }
            ty
        };
        let args = inputs_of(&self.normal_args, &self.variadic_arg);
        let local_args: Vec<WithRange<FormalArg>> = (args.into_iter())
            .map(|mut arg| {
                arg.it.ty = qualified(arg.it.ty.take());
                WithRange::new(arg.it, shifter.unrange(arg.range))
            })
            .collect();
        let out = qualified(self.out.it.clone());
        // `%OnNew` is `%New`'s alone and takes `%New`'s own arguments, so it is no override.
        let overridden = (name != "%OnNew")
            .then(|| env.base.overridden_method(&cls.class.name, name))
            .flatten();
        if let Some((origin, TyProcedureOrAny::Procedure(sup))) = &overridden {
            check_override(env, cls, name, origin, sup, self, &local_args, out.clone());
        }
        // The override check reports against the document; only what follows is relocated.
        let mark = env.base.mark();
        // An override's formal arguments are the superclass's, read or not (A4269).
        let inherited: Vec<(String, bindings::Range)> = match overridden {
            Some(_) => (local_args.iter())
                .map(|arg| (arg.it.name.clone(), arg.range))
                .collect(),
            None => vec![],
        };
        let local_out = WithRange::new(Some(out), shifter.unrange(self.out.range));
        // `?` is deferred until after relocation below, so an early return doesn't skip
        // relocating diagnostics/references/hints already recorded before the error.
        let code_env = method_env.for_member(
            header_len,
            cls,
            !self.is_class_method,
            name,
            &definitions,
            block.is_some(),
        );
        let result = Flow::with_procedure(
            &code_env,
            body_range,
            local_args,
            block.clone(),
            local_out,
            |flow| {
                for (name, range) in &inherited {
                    flow.note_inherited(name.clone(), *range);
                }
                let body = WithRange::new(&expanded[header_len..], self.body.range);
                // In argument order, before the body.
                let header_env = method_env.for_member(
                    0,
                    cls,
                    !self.is_class_method,
                    name,
                    &definitions,
                    block.is_some(),
                );
                for default in &self.brace_defaults {
                    let (DefaultValue::Braces(text) | DefaultValue::Unbraced(text)) =
                        &default.value;
                    let range = shifter.unrange(text.range);
                    flow.with_range(range, |flow| {
                        let ty = match &default.value {
                            DefaultValue::Braces(text) => match <Ranged<Expr>>::parse(&text.it) {
                                Ok(expr) => {
                                    let at = shifter.body_olc.offset(range.start);
                                    let env = header_env.shifted(at);
                                    expr.to_power_ty(&env, flow).unwrap_or_else(|err| {
                                        env.soft_diagnostic(err);
                                        Ty::Any.into()
                                    })
                                }
                                Err(err) => {
                                    header_env.soft_diagnostic(TypeError::syntax_error(
                                        range,
                                        &err,
                                        &text.it,
                                        SyntaxScope::ArgumentDefault,
                                    ));
                                    Ty::Any.into()
                                }
                            },
                            DefaultValue::Unbraced(text) => {
                                header_env.soft_diagnostic(
                                    TypeErrorKind::UnbracedDefaultExpression {
                                        default: text.it.clone(),
                                    }
                                    .at(range),
                                );
                                Ty::Any.into()
                            }
                        };
                        // Set only when the argument wasn't passed, so the incoming value stays
                        // a live alternative.
                        let passed = flow.split_on(PowerTy::from("%Boolean"), true);
                        if let Err(err) =
                            flow.handle_set(Local::bare(default.name.clone()), ty, range)
                        {
                            flow.add_soft_diagnostic(err);
                        }
                        if let Err(err) = flow.merge(passed) {
                            flow.add_soft_diagnostic(err);
                        }
                    });
                }
                check_method_body(&keywords.body, body, &code_env, flow)
            },
            true,
        );
        let relocate = |range: &mut bindings::Range,
                        related: &mut Vec<DiagnosticRelatedInformation>| {
            relocate_local(range, related, &source_map, env.uri(), &shifter)
        };
        let relocated = env.base.outputs_since(mark).relocate(
            &source_map,
            |position| shifter.position(position),
            (METHOD_LOCAL, env.uri()),
            |mut diagnostic| {
                relocate(&mut diagnostic.range, &mut diagnostic.related_information);
                Some(diagnostic)
            },
        );
        env.base.add_outputs(relocated);
        let comments = method_env.comments.into_inner().into_iter();
        let comments = comments.map(|c| self.header_start + c.start..self.header_start + c.end);
        env.comments.borrow_mut().extend(comments);
        // A line break a macro wrote maps to the invocation's lines.
        let continued = method_env.continued.into_inner().into_iter();
        let continued = (continued.filter_map(|range| Some(source_map.map_lsp_range(range)?.0)))
            .chain(source_map.joined())
            .map(|range| shifter.range(range));
        env.continued.borrow_mut().extend(continued);
        env.commands.set(method_env.commands.get());
        let found = method_env.findings.into_inner().into_iter();
        let shifted = found.map(|finding| finding.shifted(self.header_start));
        env.findings.borrow_mut().extend(shifted);
        let creates = result.map_err(|mut err| {
            relocate(&mut err.range, &mut err.related_information);
            err
        })?;
        if let Some(hint) = creates_hint(self.body.range.start, creates) {
            env.base.hint(hint);
        }
        Ok(())
    }
}

trait CheckCommandInner {
    fn inner_check<'a>(&self, env: &CodeEnv<'a>, flow: &mut Flow<'a>)
    -> Result<(), QuasiTypeError>;
}

pub(crate) trait CheckCommand {
    fn check<'a>(&self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<(), TypeError>;
}

impl<T: CheckCommandInner> CheckCommand for Ranged<T> {
    fn check<'a>(&self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<(), TypeError> {
        flow.with_range(env.range(self), |flow| {
            self.inner_check(env, flow).with_range(|| env.range(self))
        })
    }
}

fn check_method_body<'a>(
    written: &Body,
    body: WithRange<&str>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<(), TypeError> {
    match written {
        Body::ObjectScript {
            mode: Option::None | Option::Some(cos::CodeMode::Code(..)),
            ..
        } => {
            let range = body.range;
            let body =
                <cos::ProcedureBody>::parse(&body).map_err(|err| syntax_error(env, err, &body))?;
            env.shape(&body);
            env.continued(&body);
            if flow.is_procedure_block() {
                flow.make_public(sql_publics(&body))
                    .map_err(|err| err.into_error(|| range))?;
            }
            check_block_body(&body, env, flow, true)
        }
        Body::ObjectScript {
            mode: Option::Some(cos::CodeMode::Expression(..)),
            ..
        } => {
            let body_expr = <cos::ExprBody>::parse(&body)
                .map_err(|err| syntax_error(env, err, &body))?
                .into_inner();
            // An empty body compiles; a caller that takes its value raises <COMMAND>, as
            // after a `Quit` without one.
            let Some(body_expr) = body_expr else {
                return flow.handle_return(body.as_ref().map(|_| None));
            };
            let body_type = exit_value(&body_expr, env, flow).with_range(|| body.range)?;
            flow.handle_return(body.as_ref().map(|_| Some(body_type)))
        }
        // todo: check other kinds of ObjectScript methods
        _ => {
            flow.mark_incomplete();
            flow.handle_void()
        }
    }
}

// The type of a read of a parameter: its `As` type's, and without one its value's when that
// is one literal.
fn parameter_ty(env: &WorkspaceEnv, parameter: &ParameterDetails) -> Ty {
    let literal = (parameter.default.as_ref()).and_then(|v| Const::from_literal(&v.it.print()));
    match (&parameter.as_type, literal) {
        (Some(as_type), _) => types::parameter_ty(as_type),
        // IRIS's dictionary reports `""` like no value.
        (None, Some(literal)) if !literal.as_string().is_empty() => {
            PowerTy::constant(literal).to_ty(env).unwrap_or_default()
        }
        _ => Ty::Any,
    }
}

// Whether a parameter declared `as_type` takes `value`, which IRIS keeps as written (measured
// on 2026.2).
fn holds(as_type: &cos::ParameterType, value: &ParameterValue) -> bool {
    use cos::ParameterType as P;
    match (as_type, value) {
        (P::ConfigValue(..), _) => true,
        (P::CosExpression(..), ParameterValue::Literal(cos::Literal::String(text))) => {
            !text.print().trim_matches(['"', ' ']).is_empty()
        }
        (P::CosExpression(..), _) => false,
        (_, ParameterValue::Braces(_)) => true,
        (P::Integer(..), _) => is_integer(value),
        (P::Boolean(..), _) => matches!(&*value.print(), "0" | "1"),
        (_, ParameterValue::Literal(literal)) => matches!(literal, cos::Literal::String(_)),
    }
}

// `5` and `-5`; not `+5`, `5.0` or `5E0`, which stay as written.
fn is_integer(value: &ParameterValue) -> bool {
    use cos::{FormalNumber::FromDigit, PlusMinus::Minus};
    matches!(
        value,
        ParameterValue::Literal(cos::Literal::Number(
            None | Some(Minus(_)),
            FromDigit(_, None, None)
        ))
    )
}

fn declare_dims<'a>(
    bare: &cos::BareDim,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<(), QuasiTypeError> {
    for cos::DimDeclaration { name, as_type } in bare.declarations.items.iter() {
        let declared = match as_type.as_deref() {
            Some(cos::DimType::Simple(ty)) => {
                let name = env.qualify_class_name(&ty.print());
                env.named_class(&name, env.range(as_type));
                Ty::from(name)
            }
            Some(ty) => return Err(unimplemented(format!("Fancy #Dim type `{}`", ty.print()))),
            None => Ty::Any,
        };
        let declared = env.with_range(as_type.as_ref().map(|_| declared));
        for name in name.items(env) {
            flow.handle_dim(name.print(), declared.clone())?
        }
    }
    Ok(())
}

fn syntax_error(env: &CodeEnv<'_>, err: tygr::Error, src: &str) -> TypeError {
    TypeError::syntax_error(
        env.span(err.pos(), err.pos() + 1),
        &err,
        src,
        SyntaxScope::MethodBody,
    )
}

// A method body or routine procedure block, with its own labels (`Set $ZT="Trap"` handlers,
// `Goto` targets, `Do`ne subroutines), checked the way a routine's labels are, falling through
// into one another. A `Goto` target returns for the body; a `Do`ne one for its caller. `is_body`
// is false for a control-flow block (`If {...}`), which a `Goto` may leave.
fn check_block_body<'a>(
    body: &cos::ProcedureBody,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    is_body: bool,
) -> Result<(), TypeError> {
    let subroutines: Vec<_> = body
        .subroutines
        .iter()
        .flat_map(|subs| subs.items.iter())
        .filter_map(|elem| Some((elem, details::routine_element_kind(env, elem)?)))
        .collect();
    if !is_body {
        for (_, details) in &subroutines {
            flow.mark_label_in_block();
            let name = &details.name;
            env.soft_diagnostic(
                TypeErrorKind::LabelInBlock {
                    label: name.it.clone(),
                }
                .at(name.range),
            );
        }
    }
    let is_procedure = is_body && flow.is_procedure_block();
    let mut labels = env::scoped_labels(
        env.uri(),
        &subroutines
            .iter()
            .map(|(elem, d)| (d, matches!(elem, cos::RoutineElement::Procedure(_))))
            .collect::<Vec<_>>(),
    );
    // IRIS reaches a label inside a block from the whole body, so a `Goto` to one resolves; the
    // label itself is reported where its block is checked.
    if is_body {
        let mut inside = vec![];
        labels_in_blocks(body, &mut inside);
        let inside: Vec<_> = (inside.into_iter())
            .filter_map(|elem| details::routine_element_kind(env, elem))
            .collect();
        let inside: Vec<_> = inside.iter().map(|d| (d, false)).collect();
        for (name, entry) in env::scoped_labels(env.uri(), &inside) {
            labels.entry(name).or_insert(entry);
        }
    }
    let parent = env;
    let nested;
    let env = if is_body || !labels.is_empty() {
        nested = parent.with_nested_labels(labels.clone(), is_procedure);
        &nested
    } else {
        env
    };
    // What each nested label assigns, for the body's `Do`s and `$$`s of it (see `call_label`):
    // the labels checked with every report held back, in an env of their own so nothing else of
    // this pass sticks, and again while the sets still grow, since the labels call one another.
    if !subroutines.is_empty() {
        let primed = parent.with_nested_labels(labels, is_procedure);
        primed.quietly(|| {
            for _ in 0..4 {
                let before = primed.label_writes_total();
                for (elem, details) in &subroutines {
                    let _ = check_element_body(&primed, details, elem);
                }
                if primed.label_writes_total() == before {
                    break;
                }
            }
        });
    }
    let checked = body.main.check(env, flow);
    if is_body {
        env.deposit_traps(flow.take_traps());
    }
    checked?;
    if body.subroutines.is_none() {
        return Ok(());
    }
    let first = match subroutines.first() {
        Some((cos::RoutineElement::Subroutine(_), d)) => env.label_entry(&d.name.it),
        _ => None,
    };
    flow.tail_call(first.map(|first| &first.output), flow.range())?;
    // The labels read the body's variables from their own flows, so the deferred
    // "never read"/"never assigned" reports for the main body can't be trusted.
    flow.mark_incomplete();
    for (elem, details) in &subroutines {
        // Each label is checked on its own: one's hard error doesn't hide the next one's.
        if let Err(err) = check_element_body(env, details, elem) {
            env.add_soft_diagnostic(err.into());
        }
    }
    Ok(())
}

fn check_element_body<'a>(
    env: &CodeEnv<'a>,
    details: &details::RoutineElementDetails,
    elem: &cos::RoutineElement,
) -> Result<Vec<String>, TypeError> {
    match elem {
        cos::RoutineElement::Subroutine(sub) => check_label_body(env, details, sub),
        cos::RoutineElement::Procedure(procedure) => {
            check_procedure(procedure, details, env).map(|()| vec![])
        }
    }
}

// The labels inside the blocks of `body`, at any depth.
fn labels_in_blocks<'b>(body: &'b ProcedureBody, out: &mut Vec<&'b cos::RoutineElement>) {
    walk_blocks(body, &mut |it| {
        if let Right(body) = it {
            out.extend(body.subroutines.iter().flat_map(|subs| subs.items.iter()));
        }
    });
}

// IRIS makes SQLCODE and a class method's SQL host variables public, not a routine's (2026.2).
fn sql_publics(body: &ProcedureBody) -> HashSet<String> {
    let mut names = HashSet::new();
    walk_blocks(body, &mut |it| {
        if let Left(command) = it
            && let Command::ESQL(_, statement, _) = &**command
        {
            let hosts = sql::analyze(&(**statement).clone().desugar(), None);
            names.insert("SQLCODE".to_string());
            names.extend(
                (hosts.reads.into_iter().chain(hosts.writes))
                    .map(|(name, _)| name)
                    .filter(|name| !flow::is_percent_variable(name)),
            );
        }
    });
    names
}

// The commands the document writes in `body`, or under a label of the old kind: what one macro
// call expands to counts once, and an include file's code not at all.
fn written_commands(env: &CodeEnv, body: Either<&ProcedureBody, &RoutineMain>) -> usize {
    let mut starts = HashSet::new();
    let mut visit = |it: Either<&Ranged<Command>, &ProcedureBody>| {
        let command = it.left();
        starts.extend(command.and_then(|command| env.source_start(command.start)));
    };
    match body {
        Left(body) => walk_blocks(body, &mut visit),
        Right(lines) => (command_lines(lines).flat_map(commands_of))
            .for_each(|command| walk_command(command, &mut visit)),
    }
    starts.len()
}

// Every command of `body`, its labels' and its blocks' included, and every body a block nests.
fn walk_blocks<'b>(
    body: &'b ProcedureBody,
    visit: &mut dyn FnMut(Either<&'b Ranged<Command>, &'b ProcedureBody>),
) {
    let labels = body.subroutines.iter().flat_map(|subs| subs.items.iter());
    let in_labels = labels.filter_map(|elem| match elem {
        cos::RoutineElement::Subroutine(sub) => Some(command_lines(&sub.body)),
        cos::RoutineElement::Procedure(p) => Some(command_lines(&p.trailer.as_ref()?.lines)),
    });
    let commands =
        (procedure_commands(&body.main)).chain(in_labels.flatten().flat_map(commands_of));
    for command in commands {
        walk_command(command, visit);
    }
}

fn walk_command<'b>(
    command: &'b Ranged<Command>,
    visit: &mut dyn FnMut(Either<&'b Ranged<Command>, &'b ProcedureBody>),
) {
    visit(Left(command));
    walk_nested(command, visit);
}

fn walk_nested<'b>(
    command: &'b Command,
    visit: &mut dyn FnMut(Either<&'b Ranged<Command>, &'b ProcedureBody>),
) {
    let mut blocks: Vec<&'b cos::Block> = vec![];
    let mut bodies: Vec<&'b ProcedureBody> = vec![];
    match command {
        Command::If(cos::IfCommand {
            branches: Some(branches),
            ..
        }) => {
            blocks.push(&branches.thn);
            blocks.extend(branches.eifs.iter().map(|branch| &*branch.thn));
            blocks.extend(
                branches
                    .els
                    .iter()
                    .filter_map(|branch| branch.body.as_deref()),
            );
        }
        Command::ElseIf(branch) => blocks.push(&branch.thn),
        Command::Else(branch) => blocks.extend(branch.body.as_deref()),
        Command::For(cos::ForCommand { bdy: Some(bdy), .. }) => blocks.push(bdy),
        Command::Try(try_command) => {
            blocks.push(&try_command.b1);
            blocks.push(&try_command.b2);
        }
        Command::While(while_command) => bodies.push(&while_command.bdy.block.wrapped),
        Command::DoWhile(do_while) => bodies.push(&do_while.iter.block.wrapped),
        _ => {}
    }
    for block in blocks {
        match block {
            cos::Block::Curry(block) => bodies.push(&block.block.wrapped),
            cos::Block::Command(commands) => {
                for command in &commands.items {
                    walk_command(command, visit);
                }
            }
        }
    }
    for body in bodies {
        visit(Right(body));
        walk_blocks(body, visit);
    }
}

fn check_label_body<'a>(
    env: &CodeEnv<'a>,
    details: &details::RoutineElementDetails,
    sub: &cos::Subroutine,
) -> Result<Vec<String>, TypeError> {
    let Some(entry) = env.label_entry(&details.name.it) else {
        return Ok(vec![]);
    };
    let next = entry.next.as_deref().and_then(|next| env.label_entry(next));
    // No commands at all (an alias label, or comments only) falls through to the next label --
    // nothing to check, and nothing to demand a QUIT from.
    let Some(range) = body_end_range(env, &sub.body) else {
        if let (Some(output), Some(next)) = (entry.output.get(), next) {
            let _ = next.output.set(output.clone());
        }
        return Ok(vec![]);
    };
    let output = entry.output.get_or_init(Default::default);
    let effects = Flow::with_label(
        env,
        range,
        details.args(),
        output.clone(),
        env.take_trap_join(&details.name.it),
        sub,
        next.map(|next| &next.output),
    )?;
    if entry.nested {
        env.record_label_writes(&details.name.it, effects.writes);
    }
    Ok(effects.creates)
}

impl CheckCommand for cos::ProcedureMain {
    fn check<'a>(&self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<(), TypeError> {
        if let Some(line) = &self.line_1 {
            line.check(env, flow)?;
        }
        for line in self.line_n.iter().flat_map(|lines| lines.items.iter()) {
            line.check(env, flow)?;
        }
        Ok(())
    }
}

impl CheckCommand for cos::ProcedureBody {
    fn check<'a>(&self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<(), TypeError> {
        check_block_body(self, env, flow, false)
    }
}

impl<Start> CheckCommand for cos::CommandLine<Start> {
    fn check<'a>(&self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<(), TypeError> {
        // A dotted line is the block of an argumentless `Do`, which isn't modeled (the hint is
        // on the `Do`): skipped unanalyzed.
        if !self.periods.is_empty() {
            return Ok(());
        }
        for command in commands_of(self) {
            command.check(env, flow)?;
            flow.step_traps().with_range(|| env.range(command))?;
        }
        Ok(())
    }
}

fn commands_of<S>(line: &CommandLine<S>) -> impl Iterator<Item = &Ranged<Command>> {
    line.commands.iter().flat_map(|cmds| cmds.items.iter())
}

impl<Gap> CheckCommand for CurryBlock<Gap> {
    fn check<'a>(&self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<(), TypeError> {
        let walked = self.block.check(env, flow);
        flow.dead_end(walked).map(drop)
    }
}

// A comma-separated list: walking its items also holds its commas to the style.
pub(crate) trait CommaList<T> {
    fn check_commas(&self, env: &CodeEnv<'_>);
    fn items(&self, env: &CodeEnv<'_>) -> std::slice::Iter<'_, T>;
}

impl<T: Print, B: Print, A: Print> CommaList<T> for VecSep<T, CommaSep<B, A>> {
    fn check_commas(&self, env: &CodeEnv<'_>) {
        report_style(env, std::iter::empty(), &cos::commas_of(self));
    }

    fn items(&self, env: &CodeEnv<'_>) -> std::slice::Iter<'_, T> {
        self.check_commas(env);
        self.items.iter()
    }
}

// The conditions after the first of an `If` or `While`, each behind its comma.
type Conjuncts = [Conjunct];

impl CheckCommandInner for cos::EntryRefAndArgs {
    fn inner_check<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<(), QuasiTypeError> {
        let mut diverges = false;
        let ret = match self {
            EntryRefAndArgs::Expression(expr_call) => match expr_call {
                cos::MethodOrFuncCallExpr::Method { obj, mem, args } => {
                    let obj = base_property(obj, env, flow)?;
                    diverges = matches!(
                        &obj,
                        ClsOrIns::Cls(cls) | ClsOrIns::Ins(PropertyTy::Value(Ty::OREF(cls)))
                            if never_returns(cls, &mem.id())
                    );
                    check_member_ref(obj, mem.deref(), Some(args), env, flow)?
                }
                cos::MethodOrFuncCallExpr::SelfMethod { member, args } => {
                    check_own_member(member.deref(), Some(args), env, flow)?
                }
                cos::MethodOrFuncCallExpr::Super(sup) => {
                    check_super_call(env, flow, &sup.prefixed)?
                }
                cos::MethodOrFuncCallExpr::Function(call) => {
                    let ty = call.to_power_ty(env, flow)?;
                    ty.to_maybe_ty(env).maybe_defined().cloned()
                }
            },
            EntryRefAndArgs::Legacy { proc, args } => {
                // A block's own label is a name alone to the compiler: `Do Inner+1` within the
                // block fails to compile (IRIS: <NOLINE>), as `Goto Inner+1` does.
                if let LegacyEntryRef::Label(lor) = proc.deref()
                    && lor.routine.is_none()
                    && lor.offset.is_some()
                    && let AllowIndirection::Plain(label) = lor.label.deref()
                    && env
                        .label_entry(&label.print())
                        .is_some_and(|entry| entry.nested)
                {
                    let what = "A DO with a line offset to a label of the block";
                    refused_in_block(env, what, "<NOLINE>", env.range(proc));
                }
                check_legacy_label_call(env, flow, proc, args)?
            }
        };
        warn_if_discarding_status_or_boolean(flow, ret.as_ref());
        if diverges {
            flow.handle_void()?;
        }
        Ok(())
    }
}

// Methods that always throw, so the path ends after `Do`ing them.
fn never_returns(cls: &ClassTy, member: &str) -> bool {
    const NEVER_RETURNS: &[(&str, &str)] = &[("%SYSTEM.Process", "ThrowError")];
    NEVER_RETURNS.iter().any(|(class, method)| {
        cls.name.eq_ignore_ascii_case(class) && member.eq_ignore_ascii_case(method)
    })
}

// `Do` never looks at what its call returns -- fine for a procedure with nothing meaningful to
// report, but a %Status/%Boolean return almost always means the caller is expected to check it
// (e.g. `$$$ISERR`/`If`), so silently dropping it here is usually a real mistake.
// An override is reached through the superclass's signature, so it keeps it: no formal argument
// dropped or required past the superclass's, each in the mode declared (A1841, a warning, IRIS
// compiling it), each of the class declared, or of a subclass where it is `Output`,
// judged as an assignment is so the datatypes are interchangeable, and a return class the caller
// can use as the declared one (A3604, an error: IRIS refuses all but the narrowed argument, which
// fails when run). `args` and `out` carry the types qualified, `method` the ranges.
#[allow(clippy::too_many_arguments)]
fn check_override(
    env: &DocumentEnv,
    cls: &ClassDocument,
    name: &str,
    origin: &str,
    sup: &TyProcedure,
    method: &MethodDetails,
    args: &[WithRange<FormalArg>],
    out: Option<Ty>,
) {
    let warn = |difference, range| {
        let kind = TypeErrorKind::OverrideSignature {
            name: name.into(),
            cls: origin.into(),
            difference,
        };
        env.base.add_soft_diagnostic(kind.at(range).into());
    };
    let refuse = |difference, range| {
        let kind = TypeErrorKind::OverrideRefused {
            name: name.into(),
            cls: origin.into(),
            difference,
        };
        env.base.add_soft_diagnostic(kind.at(range).into());
    };
    let concrete = |ty: &Ty| match ty {
        Ty::This => Ty::OREF(ClassTy::from(cls.class.name.clone())),
        ty => ty.clone(),
    };
    // A value of `from` serves as one of `to`.
    let serves = |from: &Ty, to: &Ty| env.base.assert_compatible(from.clone(), to).is_ok();
    // IRIS holds an override to its own declaration, which the mask's may narrow or widen.
    let masked = crate::mask::declared(origin, name, MemberNs::Method).is_some();
    // `args` ends with the `args...` entry, which has a default: a caller holding the superclass
    // fills what it declares, so the override may drop nothing and require nothing past it.
    let (normal, variadic) = (method.normal_args.len(), method.variadic_arg.is_some());
    let (declared, sup_variadic) = (sup.normal_args.len(), sup.variadic_arg.is_some());
    let drops = !variadic && declared > normal;
    let requires = !sup_variadic && args.iter().skip(declared).any(|arg| arg.it.required());
    if drops || requires {
        let has = normal + usize::from(variadic);
        let declares = declared + usize::from(sup_variadic);
        let olc = env.olc();
        let header = method
            .header_text
            .trim_end_matches(['{', ' ', '\t', '\r', '\n']);
        let range = bindings::Range {
            start: olc.position(method.header_start),
            end: olc.position(method.header_start + header.len()),
        };
        warn(OverrideDifference::Count { has, declares }, range);
    } else {
        for ((arg, ranged), declared) in args.iter().zip(&method.normal_args).zip(&sup.normal_args)
        {
            let arg_name = arg.it.name.clone();
            if arg.it.mode != declared.mode {
                let difference = OverrideDifference::Mode {
                    arg: arg_name,
                    has: arg.it.mode,
                    declares: declared.mode,
                };
                warn(difference, ranged.range);
            } else if let (Some(has), Some(declares)) = (&arg.it.ty, &declared.ty) {
                let (has, declares) = (concrete(has), concrete(declares));
                match env.base.is_class_or_subclass(&has, &declares) {
                    Some(false) => {
                        let difference = OverrideDifference::Wider {
                            arg: arg_name,
                            has,
                            declares,
                        };
                        refuse(difference, ranged.range);
                    }
                    Some(true)
                        if arg.it.mode == Some(RefMode::Output) && serves(&has, &declares) => {}
                    Some(true) if masked => {}
                    Some(true) if !(serves(&declares, &has) && serves(&has, &declares)) => {
                        let difference = OverrideDifference::Narrower {
                            arg: arg_name,
                            has,
                            declares,
                        };
                        refuse(difference, ranged.range);
                    }
                    _ => {}
                }
            }
        }
    }
    if let Some(declares) = &sup.out {
        let declares = concrete(declares);
        let has = out.as_ref().map(concrete);
        let kept = match &has {
            Some(has) => env.base.is_class_or_subclass(has, &declares) != Some(false),
            None => false,
        };
        if !kept {
            let difference = OverrideDifference::Return {
                has,
                declares,
                masked,
            };
            refuse(difference, method.out.range);
        }
    }
}

fn warn_if_discarding_status_or_boolean(flow: &Flow, ty: Option<&Ty>) {
    if let Some(Ty::OREF(cty)) = ty
        && (cty.name.eq_ignore_ascii_case("%Library.Status")
            || cty.name.eq_ignore_ascii_case("%Library.Boolean"))
    {
        flow.add_soft_diagnostic(
            TypeErrorKind::DiscardedReturnValue {
                class: cty.to_string(),
            }
            .into(),
        );
    }
}

fn check_legacy_label_call<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    proc: &Ranged<LegacyEntryRef>,
    args: &Option<MthArgList>,
) -> Result<Option<Ty>, QuasiTypeError> {
    let (label, offset, routine) = match proc.deref() {
        LegacyEntryRef::Label(lor) => (
            Some(&lor.label),
            lor.offset.as_deref(),
            lor.routine.as_ref(),
        ),
        LegacyEntryRef::Routine(rtn) => (None, None, Some(rtn)),
    };
    check_label_call(
        env,
        flow,
        label,
        offset,
        routine,
        args,
        env.range(proc),
        false,
    )
}

// `Goto $CASE(selector, v1:label1, ..., :default)`: every arm names a label of this routine.
// `Do $Case(x, value:entry, ..., :entry)`: the selector and each value are expressions, each
// entry a `Do` argument.
fn check_do_case<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    case: &cos::DoCase,
) -> Result<(), QuasiTypeError> {
    report_style(env, [case.kw.spelled()], &[]);
    let _ = case.target.wrapped.to_ty(env, flow)?;
    for arm in &case.arms {
        let arm = arm.prefixed.wrapped.deref();
        if let Some(value) = &arm.case {
            let _ = value.to_ty(env, flow)?;
        }
        arm.entry_ref.check(env, flow)?;
    }
    Ok(())
}

fn check_goto_case<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    cases: &FunArgList,
) -> Result<(), QuasiTypeError> {
    let goto = |flow: &mut Flow<'a>, target: &Ranged<Expr>| -> Result<(), QuasiTypeError> {
        match target.as_variable() {
            Some(label) => {
                let range = env.range(target);
                call_label(
                    env,
                    flow,
                    Some(label.print()),
                    false,
                    None,
                    &None,
                    range,
                    false,
                )
                .map(|_| ())
            }
            None => target
                .to_power_ty(env, flow)
                .map(|_| ())
                .map_err(Into::into),
        }
    };
    for (i, arg) in cases.items(env).enumerate() {
        match arg.deref() {
            Some(cos::FunArg::Normal { expr: selector, .. }) if i == 0 => {
                let _ = arg.as_ref().map(|_| selector).to_ty(env, flow)?;
            }
            Some(cos::FunArg::ColonNormal(cos::ExpColExp { e1, e2, .. })) if i > 0 => {
                let _ = e1.to_ty(env, flow)?;
                goto(flow, e2)?;
            }
            Some(cos::FunArg::ColonDefault(default)) if i > 0 => goto(flow, default)?,
            _ => return Err(unimplemented("Goto $case argument")),
        }
    }
    Ok(flow.handle_void()?)
}

fn hint_public_list(env: &CodeEnv, names: &[String], position: bindings::Position) {
    if !names.is_empty() {
        let label = format!("Public [{}]", names.join(", "));
        env.hint(trailing_hint(position, label));
    }
}

impl CheckCommandInner for cos::Block {
    fn inner_check<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<(), QuasiTypeError> {
        match self {
            cos::Block::Command(block) => {
                let mut commands = block.items.iter();
                let walked = commands.try_for_each(|command| command.check(env, flow));
                Ok(flow.dead_end(walked).map(drop)?)
            }
            cos::Block::Curry(block) => Ok(block.check(env, flow)?),
        }
    }
}

pub(crate) fn keyword_style(kw: &KeywordUse, expected: &str) -> TypeErrorKind {
    let sigil = match kw.kind {
        KeywordKind::Command => "",
        KeywordKind::Function | KeywordKind::Variable => "$",
    };
    TypeErrorKind::KeywordStyle {
        kind: kw.kind,
        found: format!("{sigil}{}", kw.text),
        expected: format!("{sigil}{expected}"),
    }
}

// What a node spells out, against the style: how its keywords are written, how its commas are
// spaced.
pub(crate) fn report_style(
    env: &CodeEnv,
    keywords: impl IntoIterator<Item = KeywordUse>,
    commas: &[CommaAt],
) {
    let Some(style) = env.style() else {
        return;
    };
    for kw in keywords {
        if let Some(expected) = style.keywords.expected(&kw) {
            let at = kw.start..kw.start + kw.text.len();
            env.finding(keyword_style(&kw, &expected), at.clone(), at, &expected);
        }
    }
    // One space after and none before, or none on either side.
    let Some(space_after) = style.rules.space_after_comma else {
        return;
    };
    for comma in commas {
        if comma.before != 0 || comma.after != usize::from(space_after) {
            let at = comma.start..comma.start + 1;
            let spot = comma.start - comma.before..comma.start + 1 + comma.after;
            let wanted = CommaSpace(space_after);
            let fix = if space_after { ", " } else { "," };
            env.finding(TypeErrorKind::CommaSpacing { wanted }, at, spot, fix);
        }
    }
}

impl CheckCommandInner for cos::Command {
    fn inner_check<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<(), QuasiTypeError> {
        if let Command::For(_) | Command::While(_) | Command::DoWhile(_) = self {
            let mut label = false;
            walk_nested(self, &mut |it| {
                label |= it.is_right_and(|body| body.subroutines.is_some())
            });
            if label {
                flow.add_soft_diagnostic(TypeErrorKind::LabelInLoop.into());
                return flow.forget_all();
            }
        }
        match self {
            cos::Command::Do(cos::DoCommand { pc, args, .. }) => {
                // The current IRIS reference no longer describes an argumentless `Do` and its
                // dotted block, so ascot doesn't model them: a hint, and checking goes on after.
                let Some(args) = args.as_ref() else {
                    flow.add_soft_diagnostic(unimplemented(
                        "Do without arguments and its dotted block",
                    ));
                    return check_pc(pc, env, flow, |flow| flow.forget_all());
                };
                check_pc(pc, env, flow, |flow| {
                    for arg in args.items(env) {
                        check_pc(&arg.pc, env, flow, |flow| match &arg.entry_ref {
                            cos::DoTarget::Plain(entry_ref) => Ok(entry_ref.check(env, flow)?),
                            cos::DoTarget::Case(case) => check_do_case(env, flow, case),
                            cos::DoTarget::Macro(call) => {
                                check_macro_call(call, false, env, flow).map(drop)
                            }
                        })?;
                    }
                    Ok(())
                })
            }
            cos::Command::User(cos::UserCommand { name, pc, args }) => {
                flow.add_soft_diagnostic(TypeErrorKind::UserCommand { name: name.print() }.into());
                check_pc(pc, env, flow, |flow| {
                    for arg in args.iter().flat_map(|args| args.items(env)) {
                        let _ = arg.to_power_ty(env, flow)?;
                    }
                    // Measured: its routine reaches the caller's public variables, no private one.
                    flow.read_write_publics(true)
                })
            }
            cos::Command::DoWhile(cos::DoWhileCommand { iter, cnds, .. }) => {
                let cnds = cnds
                    .as_ref()
                    .ok_or_else(|| unimplemented("do-while without conditions"))?;
                check_do_while(env, flow, env.range(iter.deref()), iter, cnds)
            }
            cos::Command::If(cos::IfCommand { cnds, branches, .. }) => {
                // An argumentless `If` takes commands on its line, not a block (ERROR #1026).
                if cnds.is_none()
                    && let Some(cos::IfBranches { thn, .. }) = branches
                    && let cos::Block::Curry(_) = thn.deref()
                {
                    not_allowed_in(
                        env,
                        "A block in braces",
                        "an argumentless If",
                        "ERROR #1026",
                        env.range(thn),
                    );
                }
                check_if(env, flow, cnds.as_ref(), branches)
            }
            cos::Command::While(cos::WhileCommand { cnds, bdy, .. }) => {
                let cnds = cnds
                    .as_ref()
                    .ok_or_else(|| unimplemented("while without conditions"))?;
                check_while(env, flow, cnds, env.range(bdy.deref()), bdy)?;

                env.hint(trailing_hint(env.position(bdy.as_ref().end), "end while"));

                Ok(())
            }
            cos::Command::For(cos::ForCommand { iter, bdy, .. }) => {
                check_for(env, flow, iter.as_deref(), bdy.as_ref())
            }
            cos::Command::Goto(cos::GotoCommand { pc, args, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    let args = args
                        .as_ref()
                        .ok_or_else(|| unimplemented("Goto without arguments"))?
                        .deref();
                    // Measured: IRIS takes the arguments one by one, each under its own condition.
                    (args.items(env).into_iter()).try_for_each(|GoToArg { location, pc }| {
                        check_pc(pc, env, flow, |flow| match location {
                            AllowCase::Plain(cos::Location(location)) => {
                                // A block's Goto must name a line the compiler can place: a label of
                                // the block, or another routine's entry. An indirect name or an
                                // offset is known only when the line runs.
                                let indirect = ("An indirect GOTO", "ERROR #1049");
                                match location {
                                    AllowIndirection::Plain(location) => {
                                        if let LegacyEntryRef::Label(lor) = location.deref()
                                            && lor.routine.is_none()
                                        {
                                            let refused = match (lor.label.deref(), &lor.offset) {
                                                (AllowIndirection::Indirection(_), _) => {
                                                    Some(indirect)
                                                }
                                                (_, Some(_)) => {
                                                    Some(("A GOTO with a line offset", "<NOLINE>"))
                                                }
                                                _ => None,
                                            };
                                            if let Some((what, iris)) = refused {
                                                refused_in_block(env, what, iris, flow.range());
                                            }
                                            let label = lor.label.print();
                                            if env.goto_leaves_block(&label) {
                                                return Err(TypeErrorKind::GotoOutOfBlock {
                                                    label,
                                                }
                                                .into());
                                            }
                                            // A nested label reached by Goto returns for the body.
                                            if let Some(entry) = env.label_entry(&label)
                                                && entry.nested
                                            {
                                                flow.share_output(&entry.output);
                                            }
                                        }
                                        let _ =
                                            check_legacy_label_call(env, flow, location, &None)?;
                                    }
                                    AllowIndirection::Indirection(indir) => {
                                        let (what, iris) = indirect;
                                        refused_in_block(env, what, iris, flow.range());
                                        let _ = indir.to_ty(env, flow)?;
                                    }
                                }
                                Ok(flow.handle_void()?)
                            }
                            AllowCase::Case(_, kw, cases) => {
                                report_style(env, [kw.spelled()], &[]);
                                check_goto_case(env, flow, cases)
                            }
                        })
                    })
                })
            }
            cos::Command::Break(cos::BreakCommand { pc, exp, .. }) => {
                check_pc(pc, env, flow, |_flow| {
                    if exp.is_some() {
                        Err(unimplemented("Break w/ argument"))
                    } else {
                        Ok(())
                    }
                })
            }
            // What a `Quit`/`Return` hands back: a value that fails to check leaves as `Any`, and
            // the failure is returned once the exit has ended the path, so what follows is checked
            // as unreachable code, not as the continuation of a method that never returned.
            cos::Command::Quit(cos::QuitCommand { pc, exp, .. })
            | cos::Command::Return(cos::ReturnCommand { pc, exp, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    let checked = exp.deref().as_ref().map(|e| exit_value(e, env, flow));
                    let (ty, failed) = match checked.transpose() {
                        Ok(ty) => (ty, None),
                        Err(err) => (Some(PowerTy::plain(Ty::Any)), Some(err)),
                    };
                    let value = env.with_range(exp.as_ref().map(|_| ty));
                    let ended = match self {
                        cos::Command::Quit(_) => flow.handle_quit(value),
                        _ => flow.handle_return(value).map_err(Into::into),
                    };
                    failed.map_or(ended, Err)
                })
            }
            cos::Command::Continue(cos::ContinueCommand { pc, .. }) => {
                check_pc(pc, env, flow, |flow| flow.handle_continue())
            }
            cos::Command::Dim(cos::DimCommand { bare, default }) => {
                declare_dims(bare, env, flow)?;
                let declarations = &bare.declarations;
                if let Some(default) = default {
                    // No per-name range exists in a `#Dim x,y=...` list; anchor on the
                    // default value's range instead.
                    let default_range = env.range(&default.prefixed);
                    let default = default.to_power_ty(env, flow)?;
                    for declaration in declarations.items.iter() {
                        for name in declaration.name.items.iter() {
                            flow.handle_set(
                                Local::bare(name.print()),
                                default.clone(),
                                default_range,
                            )?
                        }
                    }
                }
                Ok(())
            }
            cos::Command::Set(cos::SetCommand {
                pc, assignments, ..
            }) => check_pc(pc, env, flow, |flow: &mut Flow| {
                for assignment in assignments.items(env) {
                    assignment.check(env, flow)?;
                }
                Ok(())
            }),
            cos::Command::Kill(cos::KillCommand { pc, targets, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    // Without arguments, every local goes.
                    if targets.is_none() {
                        return flow.handle_kill_except(&[]);
                    }
                    for target in targets.iter().flat_map(|targets| targets.items(env)) {
                        match target.deref() {
                            cos::AllowMacro::Plain(arg) => match &arg {
                                cos::KillArgument::Single(target) => {
                                    if let cos::SetTarget::Indirection(indir) = target.deref() {
                                        check_indirect_target(indir, true, env, flow)?;
                                    } else if let Some(local) =
                                        kill_target_local(target, env, flow)?
                                    {
                                        flow.handle_kill(local)?;
                                    }
                                }
                                cos::KillArgument::Except(keep) => {
                                    let mut names = Vec::new();
                                    // The one kept by indirection may be any other: each is
                                    // killed or kept.
                                    let mut kept = None;
                                    for target in keep.items(env) {
                                        if let cos::SetTarget::Indirection(indir) = target.deref() {
                                            check_indirect_target(indir, false, env, flow)?;
                                            kept = Some(flow.split());
                                        } else if let Some(local) =
                                            kill_target_local(target, env, flow)?
                                        {
                                            names.push(local.name);
                                        }
                                    }
                                    flow.handle_kill_except(&names)?;
                                    if let Some(kept) = kept {
                                        flow.merge(kept)?;
                                    }
                                }
                            },
                            cos::AllowMacro::Macro(..) => {
                                return Err(unimplemented("Kill macro"));
                            }
                        }
                    }
                    Ok(())
                })
            }
            cos::Command::New(cos::NewCommand { pc, targets, .. }) => {
                check_pc(pc, env, flow, |flow| match targets {
                    None => flow.handle_new_except(&[], flow.range()),
                    Some(targets) => {
                        for target in targets.items(env) {
                            match target.deref() {
                                // A special variable (`New $Namespace`, ...) isn't a local
                                // binding at all -- it's always a deliberate, meaningful
                                // save/restore, never a redundant re-`New` of something the
                                // procedure block already implicitly `New`'d. IRIS allows four.
                                cos::NewArgument::Single(cos::AllowMacro::Plain(
                                    cos::AllowIndirection::Plain(cos::NewTarget::Special(special)),
                                )) => {
                                    report_style(env, cos::special_variable_use(special), &[]);
                                    if !matches!(
                                        special.deref().deref(),
                                        SpecialVariable::ESTACK(_)
                                            | SpecialVariable::ETRAP(_)
                                            | SpecialVariable::NAMESPACE(_)
                                            | SpecialVariable::ROLES(_)
                                    ) {
                                        not_allowed_in(
                                            env,
                                            special.print(),
                                            "a NEW command",
                                            "ERROR #1032; only $ESTACK, $ETRAP, $NAMESPACE and $ROLES can be NEWed",
                                            env.range(target),
                                        );
                                    }
                                }
                                cos::NewArgument::Single(cos::AllowMacro::Plain(
                                    cos::AllowIndirection::Indirection(indir),
                                )) => {
                                    check_indirect_target(indir, true, env, flow)?;
                                }
                                cos::NewArgument::Single(name) => {
                                    flow.handle_new(name.print(), env.range(target))?;
                                }
                                cos::NewArgument::Except(keep) => {
                                    let mut names = Vec::new();
                                    let mut kept = None;
                                    for name in keep.items(env) {
                                        match name {
                                            cos::AllowMacro::Plain(
                                                cos::AllowIndirection::Indirection(indir),
                                            ) => {
                                                check_indirect_target(indir, false, env, flow)?;
                                                kept = Some(flow.split());
                                            }
                                            _ => names.push(name.print()),
                                        }
                                    }
                                    flow.handle_new_except(&names, env.range(target))?;
                                    if let Some(kept) = kept {
                                        flow.merge(kept)?;
                                    }
                                }
                            }
                        }
                        Ok(())
                    }
                })
            }
            cos::Command::Merge(cos::MergeCommand {
                pc,
                merge_arguments,
                ..
            }) => check_pc(pc, env, flow, |flow| {
                for merge_argument in merge_arguments.items(env) {
                    merge_argument.check(env, flow)?;
                }
                Ok(())
            }),
            cos::Command::Try(cos::TryCommand {
                b1,
                dims,
                catch_target,
                b2,
                ..
            }) => check_try(env, flow, b1, dims.as_ref(), catch_target.as_deref(), b2),
            cos::Command::Throw(cos::ThrowCommand { pc, e: exp, .. })
            | cos::Command::ZTrap(cos::ZTrapCommand { pc, exp, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    if let Some(exp) = exp {
                        exp.to_ty(env, flow)?;
                    }
                    flow.raise(env.in_try())
                })
            }
            // Unwinds to a frame that set `$ZTRAP`, or to the bottom of the stack, and goes on
            // with the command after it: no end to this path, though what it finds there is
            // anyone's guess, and no caller is left to return to. IRIS refuses it in a procedure
            // block that has private variables (measured): one without unwinds, by that accident.
            cos::Command::ZQuit(cos::ZQuitCommand { pc, exp, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    if env.in_procedure_block() {
                        match flow.private_variables()? {
                            Some(true) => not_allowed_in(
                                env,
                                "ZQUIT",
                                "a procedure block with private variables",
                                "<COMMAND> at run time",
                                flow.range(),
                            ),
                            Some(false) => env.soft_diagnostic(
                                TypeErrorKind::ZQuitWithoutPrivates.at(flow.range()),
                            ),
                            None => {}
                        }
                    }
                    if let Some(exp) = exp {
                        let clears_stack = |value: String, range| {
                            env.soft_diagnostic(TypeErrorKind::ZQuitArgument { value }.at(range));
                        };
                        match exp.to_power_ty(env, flow)?.as_const() {
                            // Truncated: 1.5 unwinds like 1; 0, 0.5, a negative or a non-number
                            // act as a bare ZQUIT (measured).
                            Some(c) => {
                                let n = match c {
                                    Const::Integer(n) => f64::from(*n),
                                    Const::String(s) => numeric_prefix(s).parse().unwrap_or(0.0),
                                };
                                if n < 1.0 {
                                    clears_stack(c.to_string(), flow.range());
                                }
                            }
                            // A negative or decimal literal is no `Const`, but a literal still.
                            _ => {
                                let text = exp.print();
                                let text = text.trim();
                                if numeric_prefix(text) == text {
                                    if text.parse::<f64>().is_ok_and(|n| n < 1.0) {
                                        clears_stack(text.to_string(), flow.range());
                                    }
                                } else {
                                    not_checked(env, "A non-literal ZQUIT argument", flow.range());
                                }
                            }
                        }
                    }
                    flow.detach()
                })
            }
            cos::Command::Write(cos::WriteCommand { pc, args, .. }) => {
                check_each(pc, env, flow, args.iter().flat_map(|args| args.items(env)))
            }
            cos::Command::Read(cos::ReadCommand { pc, args, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    for arg in args.items(env) {
                        if let cos::ReadArg::Var(_, target, len, timeout) = arg {
                            if let Some(len) = len {
                                len.len.to_ty(env, flow)?;
                            }
                            if let Some(timeout) = timeout {
                                timeout.timeout.to_ty(env, flow)?;
                            }
                            let string = PowerTy::from(Ty::from("%String"));
                            check_set_target(target, string, env.range(target), env, flow)?;
                        }
                        if let cos::ReadArg::FChars(fchars) = arg {
                            for fchar in fchars.iter() {
                                if let cos::ReadFChar::Tab(_, expr) = fchar {
                                    expr.to_ty(env, flow)?;
                                }
                            }
                        }
                    }
                    Ok(())
                })
            }
            cos::Command::Open(cos::OpenCommand { pc, args, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    for arg in args.items(env) {
                        arg.device.to_ty(env, flow)?;
                        check_io_parameters(env, flow, arg.parameters.as_deref())?;
                        if let Some(Some(timeout)) = arg.timeout.as_deref() {
                            timeout.to_ty(env, flow)?;
                        }
                        if let Some(mnespace) = arg.mnespace.as_deref() {
                            mnespace.to_ty(env, flow)?;
                        }
                    }
                    Ok(())
                })
            }
            cos::Command::Close(cos::CloseCommand { pc, args, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    for arg in args.items(env) {
                        arg.device.to_ty(env, flow)?;
                        let vals: Vec<&Expr> = match arg.parameters.as_deref() {
                            None => vec![],
                            Some(cos::CloseParameters::Many(list)) => (list.items.iter())
                                .flat_map(|p| p.val.iter().flat_map(|v| v.items.iter()))
                                .collect(),
                            Some(cos::CloseParameters::One(one)) => one.val.iter().collect(),
                        };
                        for val in vals {
                            val.to_ty(env, flow)?;
                        }
                    }
                    Ok(())
                })
            }
            cos::Command::Use(cos::UseCommand { pc, args, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    for arg in args.items(env) {
                        arg.device.to_ty(env, flow)?;
                        let parameters = arg.parameters.as_deref().and_then(Option::as_ref);
                        check_io_parameters(env, flow, parameters)?;
                        if let Some(mnespace) = arg.mnespace.as_deref() {
                            mnespace.to_ty(env, flow)?;
                        }
                    }
                    Ok(())
                })
            }
            cos::Command::Lock(cos::LockCommand { pc, args, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    for arg in args.iter().flat_map(|args| args.items(env)) {
                        let cos::AllowMacro::Plain((cos::AllowMacro::Plain(arg), timeout)) = arg
                        else {
                            continue;
                        };
                        let entries: Vec<_> = match &arg.lock_entry {
                            cos::AllowMacro::Plain(cos::LockEntry::One(entry)) => vec![entry],
                            cos::AllowMacro::Plain(cos::LockEntry::Many { entries, .. }) => {
                                entries.items.iter().collect()
                            }
                            cos::AllowMacro::Macro(..) => vec![],
                        };
                        for entry in entries {
                            let cos::AllowIndirection::Plain(cos::LockNameType { n, t }) = entry
                            else {
                                continue;
                            };
                            // The lock name's subscripts are read; its value is not.
                            match n {
                                cos::AllowIndirection::Plain(cos::AllowMacro::Plain(var)) => {
                                    var.as_local(env, flow)?;
                                }
                                cos::AllowIndirection::Indirection(indir) => {
                                    indir.to_ty(env, flow)?;
                                }
                                cos::AllowIndirection::Plain(cos::AllowMacro::Macro(..)) => {}
                            }
                            if let Some(t) = t {
                                t.to_ty(env, flow)?;
                            }
                        }
                        if let Some(timeout) = timeout {
                            timeout.timeout.to_ty(env, flow)?;
                        }
                    }
                    Ok(())
                })
            }
            cos::Command::ZNspace(cos::ZNspaceCommand { pc, e, .. }) => {
                check_pc(pc, env, flow, |flow| e.inner_check(env, flow))
            }
            cos::Command::Job(cos::JobCommand { pc, args, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    for arg in args.items(env) {
                        let (params, location, annotation) = match arg {
                            cos::JobArgument::ClassMethod(_, _, _, params, annotation)
                            | cos::JobArgument::DollarClassMethod(_, params, annotation)
                            | cos::JobArgument::InstanceMethod(_, _, params, annotation) => {
                                (Some(params), None, annotation)
                            }
                            cos::JobArgument::RoutineWithLocation(
                                _,
                                params,
                                location,
                                annotation,
                            ) => (params.as_ref(), Some(location), annotation),
                            cos::JobArgument::RoutineLocal(_, params, annotation) => {
                                (params.as_ref(), None, annotation)
                            }
                        };
                        if let Some(params) = params {
                            builtins::check_args_any(env, flow, params.items(env))?;
                        }
                        match location {
                            Some(cos::JobLocation::Brackets(_, exprs, _)) => {
                                for part in exprs.items.iter().flatten().flat_map(|e| &e.items) {
                                    part.to_ty(env, flow)?;
                                }
                            }
                            Some(cos::JobLocation::Bars(_, e, _)) => {
                                e.to_ty(env, flow)?;
                            }
                            None => {}
                        }
                        if let Some(annotation) = annotation {
                            match annotation.process_params.deref() {
                                Some(cos::AllowMacro::Plain(Left(params))) => {
                                    for param in params.items.iter().flatten() {
                                        param.to_ty(env, flow)?;
                                    }
                                }
                                Some(cos::AllowMacro::Plain(Right(namespace))) => {
                                    let what = "A Job namespace without parentheses";
                                    undocumented_syntax(env, what, env.range(namespace));
                                    namespace.to_ty(env, flow)?;
                                }
                                _ => {}
                            }
                            if let Some(timeout) = &annotation.timeout {
                                timeout.to_ty(env, flow)?;
                            }
                        }
                    }
                    Ok(())
                })
            }
            // The transaction level isn't tracked: it depends on the run-time conditions around
            // each `TSTART`/`TCOMMIT`, and a flow-insensitive count only produced false alarms.
            cos::Command::TStart(cos::TStartCommand { pc, .. })
            | cos::Command::TCommit(cos::TCommitCommand { pc, .. })
            | cos::Command::TRollback(cos::TRollbackCommand { pc, .. }) => {
                check_pc(pc, env, flow, |_| Ok(()))
            }
            cos::Command::ZWrite(cos::ZWriteCommand { pc, exp, .. }) => {
                check_each(pc, env, flow, exp.iter().flat_map(|exp| exp.items.iter()))
            }
            cos::Command::ZKill(cos::ZKillCommand { pc, targets, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    for target in targets.items(env) {
                        target.check(env, flow)?;
                        if let Some((_, _, level)) = &target.level {
                            let what = "A `:` suffix on a ZKILL argument";
                            undocumented_syntax(env, what, env.range(level));
                            let _ = level.to_ty(env, flow)?;
                        }
                    }
                    Ok(())
                })
            }
            cos::Command::Xecute(cos::XecuteCommand { pc, args, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    for arg in args.items(env) {
                        check_pc(&arg.pc, env, flow, |flow| {
                            match &arg.arg {
                                cos::XecuteArgEnum::Expr(code) => {
                                    code.to_ty(env, flow)?;
                                }
                                cos::XecuteArgEnum::Paren(call) => {
                                    call.code.to_ty(env, flow)?;
                                    let range = flow.range();
                                    let params = call.params.iter().map(|param| (&**param, range));
                                    check_xecute_params(env, flow, params)?;
                                }
                            }
                            flow.read_write_publics(true)
                        })?;
                    }
                    Ok(())
                })
            }
            cos::Command::View(cos::ViewCommand { pc, exp, .. }) => {
                check_pc(pc, env, flow, |flow| {
                    for arg in exp.iter().flat_map(|args| args.items(env)) {
                        match arg {
                            cos::ViewArgument::Block(e) => {
                                e.to_ty(env, flow)?;
                            }
                            cos::ViewArgument::Full {
                                offset,
                                mode,
                                length,
                                new_value,
                            } => {
                                offset.to_ty(env, flow)?;
                                mode.to_ty(env, flow)?;
                                length.to_ty(env, flow)?;
                                if let Some(new_value) = new_value {
                                    new_value.to_ty(env, flow)?;
                                }
                            }
                        }
                    }
                    Ok(())
                })
            }
            cos::Command::CallMacro(x)
                if let Some((origins, [target, inputs @ ..])) = dictionary_command(x, env) =>
            {
                env.unstyle(x.name.0.start);
                for origin in &inputs[..origins] {
                    let (origin, env) = macro_arg_as_target(origin, env)?;
                    if let Some(Left(local)) = check_target(&origin, &env, flow)? {
                        flow.invalidate_output(local, Ty::Any.into())?;
                    }
                }
                for input in &inputs[origins..] {
                    check_macro_arg_as_expr(input, None, env, flow)?;
                }
                let (target, env) = macro_arg_as_target(target, env)?;
                check_set_target(&target, Ty::Any.into(), env.range(&target), &env, flow)
            }
            cos::Command::CallMacro(x) => {
                env.unstyle(x.name.0.start);
                // Its body is not read, and may set a variable it is given.
                for arg in x.args.iter().flat_map(|args| args.items.iter()) {
                    let name = arg.print().trim().to_string();
                    if name.chars().all(|c| c.is_alphanumeric() || c == '%')
                        && name.starts_with(|c: char| !c.is_numeric())
                    {
                        flow.invalidate_output(Local::bare(name), Ty::Any.into())?;
                    }
                }
                check_macro_call(x, true, env, flow).map(drop)
            }
            cos::Command::ESQL(_, statement, _) => {
                env.sql(flow.range());
                check_embedded_sql(env, flow, statement)
            }
            cos::Command::HTML(_, html, _) => check_embedded_expressions(flow, &html.print()),
            cos::Command::JS(cos::JSCommand { content, .. }) => {
                check_embedded_expressions(flow, &content.print())
            }
            // An `Else` not following a line-level `If` is likewise undocumented and unmodeled:
            // its line is skipped with a hint, and checking goes on.
            // Measured: IRIS refuses an `ElseIf` there (#1026), so it has nothing to forget.
            cos::Command::ElseIf(..) => {
                flow.add_soft_diagnostic(unimplemented("Stand-alone ElseIf Command"));
                Ok(())
            }
            cos::Command::Else(..) => {
                flow.add_soft_diagnostic(unimplemented("Stand-alone Else Command"));
                flow.forget_all()
            }
            cos::Command::Halt(cos::HaltCommand { pc, .. }) => {
                check_pc(pc, env, flow, |flow| Ok(flow.handle_void()?))
            }
            // `H` alone halts; with an argument it hangs.
            cos::Command::H(cos::HCommand { pc, e, .. }) => {
                check_pc(pc, env, flow, |flow| match e {
                    Some(e) => e.items(env).try_for_each(|e| e.inner_check(env, flow)),
                    None => Ok(flow.handle_void()?),
                })
            }
            cos::Command::Hang(cos::HangCommand { pc, e: exp, .. })
            | cos::Command::ZZDump(cos::ZZDumpCommand { pc, exp, .. }) => {
                check_each(pc, env, flow, exp.items(env))
            }
            cos::Command::MVP(cos::MVPCommand { pc, args, .. })
            | cos::Command::MVC(cos::MVCCommand { pc, args, .. }) => {
                check_each(pc, env, flow, args.items(env))
            }
            cos::Command::ZBreak(cos::ZBreakCommand { .. })
            | cos::Command::ZPrint(cos::ZPrintCommand { .. })
            | cos::Command::Print(cos::PrintCommand { .. }) => Ok(()),
            cos::Command::Unknown(unknown) => match unknown.0 {},
        }
    }
}

// The local a `Kill` target that is no indirection names.
fn kill_target_local<'a>(
    target: &cos::SetTarget,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<Option<Local>, QuasiTypeError> {
    if matches!(target, cos::SetTarget::Special(_)) {
        check_target(target, env, flow)?;
    }
    let local = target
        .as_variable()
        .map(|x| x.as_local(env, flow))
        .transpose()?;
    Ok(local.and_then(Either::left))
}

// The path ends here even when the value fails to check -- otherwise a failed `else { return bad }`
// branch (kept alive by `check_branch`) reads as falling through to the end of the method.
fn exit_value<'a>(
    exp: &Ranged<cos::Expr>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<PowerTy, QuasiTypeError> {
    exp.to_power_ty(env, flow)
        .and_then(|ty| {
            flow.with_range(env.range(exp), |flow| flow.value(&ty, || exp.print()))
                .map_err(|err| err.into_error(|| env.range(exp)))?;
            Ok(ty)
        })
        .map_err(Into::into)
}

// One `if`/`elseif`/`else` branch's own checking failure (e.g. a `Quit` with a value inside a
// loop) shouldn't abort checking of its siblings -- they're independent control-flow
// paths. Downgraded to a soft diagnostic; the branch carries on with its bindings as of the
// failure -- treating it as dead made everything after an `if` whose every branch failed
// "unreachable".
fn check_branch<'a>(env: &CodeEnv<'a>, flow: &mut Flow<'a>, block: &Ranged<cos::Block>) {
    if let Err(err) = block.check(env, flow) {
        env.add_soft_diagnostic(err.into());
        flow.mark_incomplete();
    }
}

fn check_if<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    cnds: Option<&IfConditions>,
    branches: &Option<cos::IfBranches>,
) -> Result<(), QuasiTypeError> {
    let mut if_false = match cnds {
        // todo: I am not sure the range here is accurate
        Some(cnds) => check_and(&cnds.first, &cnds.remaining, env, flow, true)?,
        // Legacy argumentless `If` tests `$TEST`, which isn't tracked: every branch is possible.
        None => flow.split(),
    };
    let mut others = vec![];
    match branches {
        None => {
            others.push(if_false);
        }
        Some(cos::IfBranches { thn, eifs, els }) => {
            check_branch(env, flow, thn);
            let mut flow = if_false;
            for eif in eifs {
                // An `ElseIf` no path reaches tests nothing.
                if_false = if flow.is_live() {
                    check_and(&eif.cnds.first, &eif.cnds.remaining, env, &mut flow, true)?
                } else {
                    flow.split()
                };
                check_branch(env, &mut flow, &eif.thn);
                others.push(flow);
                flow = if_false;
            }
            if let Some(els) = els.as_deref().and_then(|els| els.body.as_ref()) {
                check_branch(env, &mut flow, els);
            }
            others.push(flow);
        }
    }
    for other in others {
        flow.merge(other)?;
    }
    Ok(())
}

fn check_try<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    try_block: &Ranged<cos::Block>,
    dims: Option<&cos::TryDims>,
    catch_target: Option<&cos::CatchTarget>,
    catch_block: &Ranged<cos::Block>,
) -> Result<(), QuasiTypeError> {
    let try_env = env.with_try();
    flow.enter_try()?;
    let checked = flow.with_block(env.range(try_block), |flow| try_block.check(&try_env, flow));
    // The exception may be thrown anywhere in the try block, so the catch block starts from
    // anything between its start and its end.
    let mut catch_flow = flow.leave_try();
    checked?;
    // The `#dim` lines between the block and its `Catch` declare for what follows them: the path
    // out of the block, when there is one, and the catch block.
    let declare = |flow: &mut Flow<'a>| -> Result<(), QuasiTypeError> {
        for dim in dims.iter().flat_map(|dims| dims.lines.iter()) {
            let range = env.range(&dim.prefixed);
            flow.with_range(range, |flow| {
                declare_dims(&dim.prefixed, env, flow).with_range(|| range)
            })?;
        }
        Ok(())
    };
    if flow.is_live() {
        declare(flow)?;
    }
    declare(&mut catch_flow)?;
    if let Some(target) = catch_target
        && let Left(local) = target.deref().as_local(env, flow)?
    {
        let range = env.range(target.deref());
        // What is caught is an exception whatever was thrown: IRIS raises <ILLEGAL VALUE> for a
        // value and <METHOD DOES NOT EXIST> for an object of another class, both
        // %Exception.SystemException (measured on 2026.3). A `#dim` naming a subclass stands.
        let exception = Ty::from("%Exception.AbstractException");
        let ty = match catch_flow.declared_ty(&local.name)? {
            Some(declared) if env.is_class_or_subclass(&declared, &exception) == Some(true) => {
                declared
            }
            _ => exception,
        };
        let name = local.name.clone();
        catch_flow.handle_set(local, ty.into(), range)?;
        // A handler that needs nothing from the exception still names it, as the documentation
        // prefers to a bare `Catch {`, so the variable counts as read.
        catch_flow.read(&name)?
    }
    catch_flow.with_block(env.range(catch_block), |flow| catch_block.check(env, flow))?;
    flow.merge(catch_flow)
}

fn check_while<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    cnds: &WhileConditions,
    range: bindings::Range,
    block: &impl CheckCommand,
) -> Result<(), QuasiTypeError> {
    // The condition is re-evaluated every iteration, so it heads each loop pass. The loop is left
    // where the last pass, which starts from every iteration's state, finds it false, so
    // `while 1` has no exit.
    flow.with_loop(range, false, true, env, |flow| {
        let exit = check_and(&cnds.first, &cnds.remaining, env, flow, false)?;
        block.check(env, flow)?;
        Ok(Some(exit))
    })
}

fn check_do_while<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    range: bindings::Range,
    block: &impl CheckCommand,
    cnds: &WhileConditions,
) -> Result<(), QuasiTypeError> {
    flow.with_loop(range, false, true, env, |flow| {
        block.check(env, flow)?;
        flow.merge_continues(range)?;
        // A body that always leaves makes the condition a statement no path reaches.
        let exit = check_and(&cnds.first, &cnds.remaining, env, flow, false);
        flow.dead_end(exit)
    })
}

fn check_for<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    iterator: Option<&cos::ForIterator>,
    block: Option<&Ranged<cos::Block>>,
) -> Result<(), QuasiTypeError> {
    if let Some(block) = block
        && let cos::Block::Curry(block) = block.deref()
    {
        env.hint(trailing_hint(env.position(block.end), "end for"));
    }

    match iterator {
        Some(cos::ForIterator { var, specs, .. }) => {
            let CheckForSpecs {
                declared,
                infinite,
                optional,
                ranged,
            } = check_for_specs(env, flow, specs)?;
            let range = block.map(|b| env.range(b)).unwrap_or_default();
            // The first iteration has the first value, a constant when a number spells it; a
            // range that another value follows may run no iteration and leave it that value.
            let (cos::ForSpec::Range { start: first, .. } | cos::ForSpec::Value(first)) =
                &specs.items[0];
            let sure = specs.items.len() == 1 || matches!(specs.items[0], cos::ForSpec::Value(_));
            let first = (first.print().trim().parse().ok().filter(|_| sure)).map(Const::Integer);
            let local = var.as_local(env, flow)?.left();
            if let Some(local) = local.clone() {
                let name = local.name.clone();
                let first = first.map_or_else(|| declared.clone().into(), PowerTy::constant);
                flow.handle_set(local, first, env.range(var))?;
                if ranged {
                    flow.read(&name)?;
                }
            }
            let local = local.filter(|local| local.subs.is_empty());
            flow.with_loop(range, optional, infinite, env, |flow| {
                block.map_or(Ok(()), |block| block.check(env, flow))?;
                flow.merge_continues(range)?;
                // Later it holds any value of the ranges or the list; a range increments it, so it
                // stays as undefined as the body left it. Not a node: a read counts all as set.
                if let Some(local) = local.clone().filter(|_| flow.is_live()) {
                    let left = ranged.then(|| flow.handle_get(local.clone()).with_range(|| range));
                    if left.transpose()?.is_none_or(|left| left.to_ty(env).is_ok()) {
                        flow.handle_refine(local, declared.clone().into())
                            .with_range(|| range)?;
                    }
                }
                Ok(None)
            })
        }
        None => {
            if let Some(block) = block {
                flow.with_loop(env.range(block), false, true, env, |flow| {
                    block.check(env, flow)?;
                    Ok(None)
                })?;
            }
            Ok(())
        }
    }
}

struct CheckForSpecs {
    declared: Ty,
    infinite: bool,
    // true if the for loop can be empty
    optional: bool,
    // true if a spec is a range, whose increment reads the variable whether or not the body does
    ranged: bool,
}

fn check_for_specs<'a, T>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    specs: &VecSep<ForSpec, T>,
) -> Result<CheckForSpecs, TypeError> {
    let mut declared = None;
    let mut infinite = false;
    let mut optional = true;
    let mut ranged = false;
    for spec in specs.items.iter() {
        let spec_ty = match spec {
            cos::ForSpec::Range {
                start,
                increment,
                end,
            } => {
                ranged = true;
                let literal = |expr: &Ranged<Expr>| expr.print().trim().parse::<i64>().ok();
                let (from, by) = (literal(start), literal(increment));
                let start = start.to_ty(env, flow)?;
                increment.to_ty(env, flow)?;
                if let Some(end) = end.as_deref() {
                    end.to_ty(env, flow)?;
                    // Measured: an increment of 0 is tested like a positive one.
                    if let (Some(from), Some(by), Some(to)) = (from, by, literal(end)) {
                        optional &= if by < 0 { from < to } else { from > to };
                    }
                } else {
                    infinite = true;
                    optional = false;
                }
                // Measured: a range counts from 0 when its start is `""`.
                if start == Ty::EmptyStr {
                    Ty::from("%String")
                } else {
                    start
                }
            }
            cos::ForSpec::Value(value) => {
                optional = false;
                value.to_ty(env, flow)?
            }
        };
        declared = Some(match declared {
            Some(ty) => env.merge_ty(ty, spec_ty),
            None => spec_ty,
        });
    }
    Ok(CheckForSpecs {
        declared: declared.unwrap(),
        infinite,
        optional,
        ranged,
    })
}

#[allow(clippy::type_complexity)]
fn check_and<'a, T: Grammar>(
    first: &Ranged<impl Deref<Target = GenericExpr<T>>>,
    remaining: &Conjuncts,
    env: &CodeEnv<'a>,
    if_true: &mut Flow<'a>,
    report_always: bool,
) -> Result<Flow<'a>, TypeError> {
    let first = first.as_ref().map(Deref::deref);
    // A comma that `conditionAnd` wants replaced is not respaced.
    let and = env.style().and_then(|style| style.rules.condition_and);
    if and != Some(bindings::AndOperator::DoubleAmpersand) {
        let commas = remaining.iter().filter_map(|cnd| CommaAt::at(&cnd.comma));
        report_style(env, std::iter::empty(), &commas.collect::<Vec<_>>());
    }
    let mut if_false = split_on_conjunction(first, env, if_true, report_always)?;
    let mut remaining = remaining.iter();
    while let Some(cnd) = remaining.next().filter(|_| if_true.is_live()) {
        let flow =
            split_on_conjunction(cnd.as_ref().map(Deref::deref), env, if_true, report_always)?;
        if_false.merge(flow).with_range(|| env.range(cnd))?;
    }
    Ok(if_false)
}

// `a && b` as a condition refines on each operand in turn, exactly like `If a,b`; `a & b` evaluates
// both sides whatever `a` is, so it is one value.
fn split_on_conjunction<'a, X: Grammar, Y: Grammar>(
    expr: Ranged<&GenericExpr<X, Y>>,
    env: &CodeEnv<'a>,
    if_true: &mut Flow<'a>,
    report_always: bool,
) -> Result<Flow<'a>, TypeError> {
    fn split<'a>(
        ty: Ranged<PowerTy>,
        text: &dyn Fn() -> String,
        env: &CodeEnv<'a>,
        if_true: &mut Flow<'a>,
        report_always: bool,
    ) -> Result<Flow<'a>, TypeError> {
        // A condition is a read like any other, then what the flow splits on.
        ranged_quasi_ty_to_ty(env, if_true, &ty, Some(text))?;
        Ok(if_true.with_range(env.range(&ty), |if_true| {
            if_true.split_on(ty.into_inner(), report_always)
        }))
    }
    // The `&&`s that end the expression join what stands before them: operators run from left to
    // right, so `a = 1 && b` is `(a = 1) && b`.
    let conjuncts = expr.ops.iter().rev().map_while(|op| match op.deref() {
        InfixOperation::Other { op, rhs } if matches!(op.deref(), cos::Operator::LA(_)) => {
            Some(rhs)
        }
        _ => None,
    });
    let conjuncts: Vec<_> = conjuncts.collect();
    if conjuncts.is_empty() {
        let whole = *expr.deref();
        let ty = expr.to_ranged_power_ty(env, if_true)?;
        return split(ty, &|| whole.print(), env, if_true, report_always);
    }
    let head = &expr.ops[..expr.ops.len() - conjuncts.len()];
    let text = || expr.base.print() + &head.iter().map(Print::print).collect::<String>();
    let range = || {
        env.range(&Ranged::new(
            expr.start,
            (),
            head.last().map_or(expr.base.end, |op| op.end),
        ))
    };
    let ty = if_true.with_range(range(), |flow| {
        let ty = operate(&expr.base, head, env, flow);
        ty.map_err(|err| err.with_expr_text(text).into_error(range))
    })?;
    let mut if_false = split(ty, &text, env, if_true, report_always)?;
    let mut conjuncts = conjuncts.into_iter().rev();
    while let Some(rhs) = conjuncts.next().filter(|_| if_true.is_live()) {
        let ty = rhs.to_ranged_power_ty(env, if_true)?;
        let flow = split(ty, &|| rhs.print(), env, if_true, report_always)?;
        if_false.merge(flow).with_range(|| env.range(rhs))?;
    }
    Ok(if_false)
}

fn check_pc<'a, X: Grammar, Y: Grammar>(
    pc: &Option<cos::PostCondition<impl Deref<Target = GenericExpr<X, Y>>>>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    and_then: impl FnOnce(&mut Flow<'a>) -> Result<(), QuasiTypeError>,
) -> Result<(), QuasiTypeError> {
    if let Some(pc) = pc {
        let old_flow =
            split_on_conjunction(pc.as_ref().map(|pc| pc.deref().deref()), env, flow, true)?;
        let skipped = old_flow.is_live() && !flow.is_live();
        if !skipped {
            and_then(flow)?;
        } else if let Err(err) = and_then(flow).with_range(|| flow.range()) {
            // A1203 would claim every path has quit; IRIS runs what follows a skipped command.
            if !matches!(err.kind, TypeErrorKind::Unreachable) {
                env.soft_diagnostic(err);
            }
            flow.mark_incomplete();
        }
        flow.merge(old_flow)
    } else {
        and_then(flow)
    }
}

// A command whose arguments are each checked on their own.
fn check_each<'a, 'b, T: CheckCommandInner + 'b>(
    pc: &Option<cos::PostCondition>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    args: impl IntoIterator<Item = &'b T>,
) -> Result<(), QuasiTypeError> {
    check_pc(pc, env, flow, |flow| {
        for arg in args {
            arg.inner_check(env, flow)?;
        }
        Ok(())
    })
}

impl CheckCommandInner for Expr {
    fn inner_check<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<(), QuasiTypeError> {
        self.to_ty(env, flow).map(drop)
    }
}

fn unimplemented(what: impl Into<String>) -> QuasiTypeError {
    TypeErrorKind::Unimplemented { what: what.into() }.into()
}

fn not_allowed_in(
    env: &CodeEnv<'_>,
    what: impl Into<String>,
    context: &'static str,
    iris: &'static str,
    range: bindings::Range,
) {
    let kind = TypeErrorKind::NotAllowedIn {
        what: what.into(),
        context,
        iris,
    };
    env.soft_diagnostic(kind.at(range));
}

// `what` is refused in a procedure block (IRIS: `iris`), reported when this is one.
fn refused_in_block(env: &CodeEnv<'_>, what: &str, iris: &'static str, range: bindings::Range) {
    if env.in_procedure_block() {
        not_allowed_in(env, what, "a procedure block", iris, range);
    }
}

fn not_checked(env: &CodeEnv<'_>, what: &'static str, range: bindings::Range) {
    env.soft_diagnostic(TypeErrorKind::NotChecked { what }.at(range));
}

fn undocumented_syntax(env: &WorkspaceEnv<'_>, what: impl Into<String>, range: bindings::Range) {
    let what = what.into();
    env.add_soft_diagnostic(TypeErrorKind::UndocumentedSyntax { what }.at(range).into());
}

fn check_io_parameters<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    parameters: Option<&Either<Paren<cos::IOParameters>, cos::IOParameter>>,
) -> Result<(), QuasiTypeError> {
    let parameters: Vec<&cos::IOParameter> = match parameters {
        None => vec![],
        Some(Left(list)) => list.items.iter().collect(),
        Some(Right(one)) => vec![one],
    };
    for parameter in parameters {
        for val in parameter.val.iter().flat_map(|v| v.items.iter()) {
            val.to_ty(env, flow)?;
        }
    }
    Ok(())
}

// `##class(C)oref.M()`'s `oref`: `$this`, a local, or either in parentheses.
fn check_cast_receiver<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    receiver: &cos::CastReceiver,
) -> Result<(), QuasiTypeError> {
    match receiver {
        cos::CastReceiver::This(..) => {
            check_this(env, flow);
        }
        cos::CastReceiver::Local(var) => {
            flow.read(&var.print())?;
        }
        cos::CastReceiver::Parenthesized(inner) => {
            let what = "A receiver in parentheses after `##class(C)`";
            undocumented_syntax(env, what, env.range(inner));
            check_cast_receiver(env, flow, inner)?
        }
    }
    Ok(())
}

// The `#(expr)#` text is raw, not parsed: the locals it names just count as read.
fn check_embedded_expressions(flow: &mut Flow<'_>, text: &str) -> Result<(), QuasiTypeError> {
    let mut rest = text;
    while let Some(start) = rest.find("#(") {
        let Some(end) = rest[start..].find(")#") else {
            break;
        };
        let code = &rest.as_bytes()[start + 2..start + end];
        let mut i = 0;
        let mut quote = false;
        while i < code.len() {
            let c = code[i];
            if c == b'"' {
                quote = !quote;
            } else if !quote && (c.is_ascii_alphabetic() || c == b'%') {
                let mut j = i + 1;
                while j < code.len() && code[j].is_ascii_alphanumeric() {
                    j += 1;
                }
                let prefixed = i > 0 && matches!(code[i - 1], b'.' | b'$' | b'#' | b'^');
                let name = std::str::from_utf8(&code[i..j]).unwrap_or_default();
                if !prefixed && !flow::is_percent_variable(name) {
                    flow.read(name)?;
                }
                i = j;
                continue;
            }
            i += 1;
        }
        rest = &rest[start + end + 2..];
    }
    Ok(())
}

// Host variables. IRIS takes an `INTO` list at the top level only (a subquery's or a UNION
// branch's is an error), so what a statement assigns is its own `INTO` list, a `CALL`'s `:x =`
// output and, at a `FETCH`, the list its cursor was declared with. Every other `:name` is read,
// inputs before outputs; every statement sets `SQLCODE`. A `DECLARE` runs nothing: its cursor's
// `OPEN` reads its inputs and each `FETCH` what its `INTO` list reads. A `FETCH` assigns its own
// `INTO` list only when it sets `SQLCODE` to 0 (measured on 2026.2).
fn check_embedded_sql<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    statement: &tygr_objectscript::sql::SQL,
) -> Result<(), QuasiTypeError> {
    let mut hosts = sql::resolve::check(env, flow, statement);
    if let Some(cursor) = hosts.declares.take() {
        flow.declare_cursor(cursor, hosts);
        return Ok(());
    }
    let subs = |subscripted| if subscripted { vec![Ty::Any] } else { vec![] };
    let local = |(name, subscripted): (String, bool)| Local {
        name,
        subs: subs(subscripted),
    };
    // A `%` name is public and untracked.
    let tracked = |(name, _): &(String, bool)| !flow::is_percent_variable(name);
    let opened = flow.cursor(hosts.opens).reads;
    let var = (hosts.fetches.is_some() && !hosts.writes.is_empty()).then(|| flow.fresh());
    let fetched = flow.cursor(hosts.fetches);
    let reads = [hosts.reads, opened, hosts.into_reads, fetched.into_reads].concat();
    for (name, subscripted) in reads.into_iter().filter(tracked) {
        let ty = flow.handle_ref(local((name.clone(), subscripted)))?;
        // IRIS reads an undefined input host variable as NULL (documented), so no <UNDEFINED>.
        if ty.to_maybe_ty(env).maybe_defined().is_none() {
            flow.add_soft_diagnostic(TypeErrorKind::UndefinedHostVariable { name }.into());
        } else {
            flow.value(&ty, || name)?;
        }
    }
    for write in fetched.writes.into_iter().filter(tracked) {
        flow.handle_set(local(write), Ty::Any.into(), flow.range())?;
    }
    for write in hosts.writes.into_iter().filter(tracked) {
        let (target, mut ty) = (local(write), PowerTy::plain(Ty::Any));
        if let Some(var) = var {
            let old_ty = flow.handle_get(target.clone())?.to_maybe_ty(env);
            ty = PowerTy::case(var, vec![("0", MaybeTy::Plain(Ty::Any))], Some(old_ty));
        }
        flow.handle_set(target, ty, flow.range())?;
    }
    let sqlcode = var.map_or(Ty::from("%Integer").into(), PowerTy::bind);
    flow.invalidate(Local::bare("SQLCODE".to_string()), sqlcode)
}

impl CheckCommandInner for cos::MergeArgument {
    fn inner_check<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<(), QuasiTypeError> {
        match self {
            cos::MergeArgument::Pair { target, source, .. } => {
                if let SetTarget::Member { member, args: None } = target {
                    require_multidimensional(env, flow, member.deref())?;
                }
                let ty = source.to_ranged_power_ty(env, flow)?;
                // The target carries no range of its own; anchor on the source instead.
                let range = env.range(&ty);
                if let Some(Left(local)) = check_target(target, env, flow)? {
                    flow.handle_merge(local, ty.into_inner(), range)?;
                }
                Ok(())
            }
            cos::MergeArgument::Indirect(indirection) => {
                check_indirect_target(indirection, false, env, flow)
            }
        }
    }
}

impl CheckCommandInner for cos::SetArgument {
    fn inner_check<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<(), QuasiTypeError> {
        let ty = self.value.to_ranged_power_ty(env, flow)?;
        // A maybe-undefined value is reported here, where IRIS raises <UNDEFINED>, and the
        // target holds the type it has when defined: a later read of the target is not the place.
        let value = ranged_quasi_ty_to_ty(env, flow, &ty, Some(&|| self.value.print()))?;
        let ty = if ty.to_maybe_ty(env).maybe_undefined() {
            PowerTy::plain(value)
        } else {
            ty.into_inner()
        };
        if self.value.deref().type_unclear() {
            let (label, padding_left) = match env.workspace.inlay_hints.type_annotation {
                Some(bindings::TypeAnnotation::Colon) => (format!(": {}", ty), false),
                _ => (format!("As {}", ty), true),
            };
            env.hint(bindings::InlayHint {
                position: env.position(self.target.end),
                label,
                padding_left,
                padding_right: true,
            });
        }
        let target_range = env.range(&self.target);
        let (targets, multi): (Vec<&SetTarget>, bool) = match self.target.deref() {
            cos::AssignTarget::Multi(multi) => (multi.targets.items(env).collect(), true),
            cos::AssignTarget::Single(target) => (vec![target], false),
        };
        for target in &targets {
            check_set_target(target, ty.clone(), target_range, env, flow)?;
        }
        for target in targets {
            match target {
                // IRIS compiles `Set ($ZTRAP, x) = ...` and fails it when run, label or none.
                SetTarget::Special(var)
                    if multi && matches!(var.deref(), SpecialVariable::ZTRAP(_)) =>
                {
                    let context = "a multiple Set target";
                    not_allowed_in(env, "$ZTRAP", context, "<UNIMPLEMENTED>", target_range);
                }
                SetTarget::Special(special) => {
                    let literal = cos::OSString::parse(&self.value.print()).is_ok();
                    check_trap_set(env, flow, special, &ty, literal, env.range(&self.value))?;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl CheckCommandInner for cos::ZKillTarget {
    fn inner_check<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<(), QuasiTypeError> {
        match &self.var {
            cos::AllowIndirection::Plain(var) => {
                if let Left(local) = var.as_local(env, flow)? {
                    flow.handle_zkill(local)?;
                }
                Ok(())
            }
            cos::AllowIndirection::Indirection(indirection) => {
                check_indirect_target(indirection, true, env, flow)
            }
        }
    }
}

trait TypeUnclear {
    fn type_unclear(&self) -> bool;
}

impl<A, B> TypeUnclear for GenericExpr<A, B> {
    fn type_unclear(&self) -> bool {
        self.ops.is_empty() && self.base.type_unclear()
    }
}

impl<T> TypeUnclear for OpsExpr<T> {
    fn type_unclear(&self) -> bool {
        match self {
            OpsExpr::Base(expr) => expr.type_unclear(),
            OpsExpr::Prefixed { .. } => false,
        }
    }
}

impl<T> TypeUnclear for ParenedExpr<T> {
    fn type_unclear(&self) -> bool {
        match self {
            ParenedExpr::Normal(expr) => expr.type_unclear(),
            ParenedExpr::Paren(expr) => expr.type_unclear(),
        }
    }
}

impl TypeUnclear for AtomicExpr {
    fn type_unclear(&self) -> bool {
        match self {
            AtomicExpr::DAO(..)
            | AtomicExpr::Number(..)
            | AtomicExpr::Variable(..)
            | AtomicExpr::CacheDirectCallback(..)
            | AtomicExpr::String(..)
            | AtomicExpr::SpecialVariable { .. }
            | AtomicExpr::This(..)
            | AtomicExpr::Class { .. }
            | AtomicExpr::QuoteExpression { .. }
            | AtomicExpr::QuoteString { .. }
            | AtomicExpr::BeginQuoteEndQuote(..) => false,
            AtomicExpr::CallSubroutine { .. }
            | AtomicExpr::FunctionCall(..)
            | AtomicExpr::Super(..)
            | AtomicExpr::CompileTime { .. }
            | AtomicExpr::Indirection(..) => true,
            AtomicExpr::Member { args, .. } => args.is_some(),
        }
    }
}

impl<T> TypeUnclear for ExprOps<T> {
    fn type_unclear(&self) -> bool {
        match self {
            ExprOps::Base(base) => base.type_unclear(),
            ExprOps::Then {
                base,
                op: SufOp { mem, args },
            } => match (mem.print().as_str(), args) {
                ("%New", Some(..)) => base.type_unclear(),
                _ => true,
            },
        }
    }
}

fn check_set_target<'a>(
    target: &cos::SetTarget,
    source: PowerTy,
    range: bindings::Range,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<(), QuasiTypeError> {
    match check_target(target, env, flow)? {
        Some(Left(local)) => flow.handle_set(local, source, range)?,
        Some(Right((name, declared))) => env.check_value(&source, &declared, range, Some(name)),
        None => {}
    }
    Ok(())
}

// Checks an indirection that names a target, which may be any variable: `kills` says whether the
// command leaves the variable undefined.
fn check_indirect_target<'a>(
    indirection: &Ranged<impl std::borrow::Borrow<cos::Indirection>>,
    kills: bool,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<(), QuasiTypeError> {
    let name: &cos::Indirection = indirection.deref().borrow();
    name.expr.to_ty(env, flow)?;
    for subscript in (name.subscript_indirection.iter()).flat_map(|s| s.items.iter()) {
        subscript.to_ty(env, flow)?;
    }
    env.soft_diagnostic(TypeErrorKind::IndirectTarget.at(env.range(indirection)));
    flow.forget_values(kills)
}

// What a `Set` target names: a tracked local, or a property with its declared type.
type Assigned = Either<Local, (String, Ty)>;

// Checks a target's parts and resolves it; what it names, if either.
fn check_target<'a>(
    target: &cos::SetTarget,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<Option<Assigned>, QuasiTypeError> {
    match target {
        SetTarget::Sub { obj, op } => {
            let obj = ClsOrIns::Ins(obj.to_ty(env, flow)?);
            let declared = check_set_member(env, flow, obj, op.mem.deref(), op.args.as_ref())?;
            return Ok(declared.map(|ty| Right((op.mem.name(), ty))));
        }
        SetTarget::Member { member, args } => {
            let obj = env.this_or_any(flow);
            let declared = check_set_member(env, flow, obj, member.deref(), args.as_ref())?;
            return Ok(declared.map(|ty| Right((member.name(), ty))));
        }
        SetTarget::Var(variable) => {
            return match variable.as_local(env, flow)? {
                // Overwriting counts as reading the old value, but doesn't need it.
                Left(local) => {
                    flow.handle_get(local.clone())?;
                    Ok(Some(Left(local)))
                }
                Right(_) => Ok(None),
            };
        }
        SetTarget::Fun(fun) => {
            return Ok(builtins::check_settarget_fun(fun, env, flow)?.map(Right));
        }
        SetTarget::Indirection(indirection) => {
            check_indirect_target(indirection, false, env, flow)?;
        }
        SetTarget::CacheDirectCallback(..) => return Err(TypeErrorKind::CacheDirectCallback.into()),
        SetTarget::Special(var) if matches!(var.deref(), SpecialVariable::Unknown(_)) => {
            var.to_ty(env, flow)?;
        }
        // Every variant is a bare keyword (see `SpecialVariable`) -- nothing to type-check, and
        // setting one has no effect this checker tracks (unlike a local variable's `Flow`
        // binding), except the error traps, which `check_trap_set` has already seen to.
        SetTarget::Special(var) => report_style(env, cos::special_variable_use(var), &[]),
    }
    Ok(None)
}

// `Set $ZTRAP/$ETRAP/$ECODE = value`. A literal is checked -- IRIS compiles a literal trap value
// and refuses one it can't use -- and a handler of this body is armed; a non-empty `$ECODE`
// raises. Anything else is a hint, but a `$ZTRAP` in a procedure block, whose label IRIS
// resolves at compile time (#1058): only a string literal names it there, not a variable or
// expression a literal flows into.
fn check_trap_set<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    special: &SpecialVariable,
    value: &PowerTy,
    literal: bool,
    range: bindings::Range,
) -> Result<(), QuasiTypeError> {
    let var = match special {
        SpecialVariable::ZTRAP(_) => TrapVar::ZTrap,
        SpecialVariable::ETRAP(_) => TrapVar::ETrap,
        SpecialVariable::ECODE(_) => {
            return match value.as_const() {
                Some(Const::String(s)) if s.is_empty() => Ok(()),
                Some(_) => flow.raise(env.in_try()),
                None => {
                    not_checked(env, "A non-literal $ECODE value", range);
                    Ok(())
                }
            };
        }
        _ => return Ok(()),
    };
    // Clearing the trap is allowed there; a value IRIS can't read is invalid there (#1058).
    if env.in_try() && !matches!(value.as_const(), Some(Const::String(text)) if text.is_empty()) {
        not_allowed_in(env, "An error trap", "a TRY block", "ERROR #1064", range);
    }
    if var == TrapVar::ZTrap && !literal && env.in_procedure_block() {
        refused_in_block(env, "A non-literal trap value", "ERROR #1058", range);
        flow.disarm_trap(var);
        return Ok(());
    }
    let text = match value.as_const() {
        Some(c) => c.as_string(),
        None => {
            not_checked(env, "A non-literal trap value", range);
            flow.disarm_trap(var);
            return Ok(());
        }
    };
    if text.is_empty() {
        flow.disarm_trap(var);
        return Ok(());
    }
    match var {
        TrapVar::ZTrap => check_ztrap_value(env, flow, &text, range),
        TrapVar::ETrap => check_etrap_command(env, flow, &text, range),
    }
}

// `label`, `*label` (the handler runs in the failing frame), `label^routine` or `^routine`. A
// procedure block takes a plain label of its own only, and no trap value takes an offset.
fn check_ztrap_value<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    text: &str,
    range: bindings::Range,
) -> Result<(), QuasiTypeError> {
    let in_procedure = env.in_procedure_block();
    let (star, text) = match text.strip_prefix('*') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    if star {
        refused_in_block(env, "A \"*\" trap", "ERROR #1058", range);
    }
    let (label, offset, routine) = match LegacyEntryRef::parse(text) {
        Ok(LegacyEntryRef::Label(lor)) => (
            plain_name(env, flow, &lor.label)?,
            lor.offset.is_some(),
            lor.routine
                .as_ref()
                .map(|rtn| plain_name(env, flow, &rtn.name))
                .transpose()?,
        ),
        Ok(LegacyEntryRef::Routine(rtn)) => (None, false, Some(plain_name(env, flow, &rtn.name)?)),
        Err(_) => (None, false, None),
    };
    if offset {
        not_allowed_in(env, "A label offset", "a trap value", "ERROR #1059", range);
        return Ok(());
    }
    match (label, routine) {
        (_, Some(_)) if in_procedure => {
            refused_in_block(env, "A routine-qualified trap label", "ERROR #1058", range)
        }
        (label, Some(routine)) => {
            resolve_label_soft(env, label, routine, range)?;
        }
        (Some(label), None) => arm_handler(env, flow, TrapVar::ZTrap, label, range)?,
        (None, None) => cannot_find_label(env, text.to_string(), range),
    }
    Ok(())
}

// A `$ETRAP` command. One that only jumps to a label is a handler like `$ZTRAP`'s, and checked as
// one; any other is parsed for a raise, which would re-run it forever, and otherwise taken on trust.
fn check_etrap_command<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    text: &str,
    range: bindings::Range,
) -> Result<(), QuasiTypeError> {
    let line = cos::CommandLine::<cos::SGap>::parse(text).ok();
    let commands: Vec<&Command> = line
        .iter()
        .flat_map(commands_of)
        .map(Deref::deref)
        .collect();
    if let [
        Command::Goto(GotoCommand {
            pc: None,
            args: Some(args),
            ..
        }),
    ] = commands[..]
        && let [
            GoToArg {
                location: AllowCase::Plain(Location(AllowIndirection::Plain(location))),
                pc: None,
            },
        ] = &args.items[..]
        && let LegacyEntryRef::Label(lor) = location.deref()
        && lor.offset.is_none()
        && lor.routine.is_none()
        && let Some(label) = plain_name(env, flow, &lor.label)?
    {
        env.soft_diagnostic(
            TypeErrorKind::ETrapGoto {
                label: label.clone(),
            }
            .at(range),
        );
        return arm_handler(env, flow, TrapVar::ETrap, label, range);
    }
    for command in commands {
        match command {
            Command::ZTrap(_) | Command::Throw(_) => {
                env.soft_diagnostic(TypeErrorKind::TrapReenters { var: "$ETRAP" }.at(range));
                break;
            }
            Command::Set(set) if sets_etrap(set) => break,
            _ => {}
        }
    }
    not_checked(env, "The $ETRAP command", range);
    Ok(())
}

fn sets_etrap(set: &SetCommand) -> bool {
    set.assignments.items.iter().any(|assignment| {
        matches!(
            assignment.deref(),
            AllowIndirection::Plain(SetArgument { target, .. })
                if matches!(
                    target.deref(),
                    cos::AssignTarget::Single(SetTarget::Special(var)) if matches!(var.deref(), SpecialVariable::ETRAP(_))
                )
        )
    })
}

fn cannot_find_label(env: &CodeEnv<'_>, label: String, range: bindings::Range) {
    let routine = InRoutine(None);
    env.soft_diagnostic(TypeErrorKind::CannotFindLabel { label, routine }.at(range));
}

// `label` is a handler of this body, or missing. Once armed, its returns are the body's, and the
// states from here on join into what it is checked from (see `check_label_body`). A `$ZTRAP` in
// a procedure block can't name a label outside it; a `$ETRAP`'s GOTO can (measured).
fn arm_handler<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    var: TrapVar,
    label: String,
    range: bindings::Range,
) -> Result<(), QuasiTypeError> {
    let Some(entry) = env.label_entry(&label) else {
        cannot_find_label(env, label, range);
        return Ok(());
    };
    if entry.outside_block && var == TrapVar::ZTrap {
        env.soft_diagnostic(TypeErrorKind::GotoOutOfBlock { label }.at(range));
        return Ok(());
    }
    if let Some(location) = entry.proc.location() {
        env.reference(range, location);
    }
    flow.share_output(&entry.output);
    flow.arm_trap(var, label)
}

trait CheckExpr: Sized {
    fn to_ranged_power_ty<'a>(
        self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<Ranged<PowerTy>, TypeError>;

    fn to_power_ty<'a>(self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<PowerTy, TypeError>;

    fn to_maybe_ty<'a>(self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<MaybeTy, TypeError>;

    fn to_ty<'a>(self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<Ty, TypeError>;
}

// `text`, when available, is the printed source of whichever single expression node `ty` came
// from — `None` for a left operand that's itself the result of an earlier infix operation
// rather than one node with its own literal text.
fn ranged_quasi_ty_to_ty<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    ty: &Ranged<PowerTy>,
    text: Option<&dyn Fn() -> String>,
) -> Result<Ty, TypeError> {
    let text = || text.map_or_else(String::new, |text| text().trim().to_string());
    flow.with_range(env.range(ty), |flow| flow.value(ty, text))
        .map_err(|err| err.with_expr_text(text))
        .with_range(|| env.range(ty))
}

impl CheckExprInner for Expr {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        self.deref().to_power_ty(env, flow)
    }

    fn to_ty<'a>(&self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<Ty, QuasiTypeError> {
        let end = self.ops.last().map_or(self.base.end, |op| op.end);
        Ok(Ranged::new(self.base.start, self.deref(), end).to_ty(env, flow)?)
    }
}

impl<X: Grammar, Y> CheckExprInner for GenericExpr<X, Y> {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        Ok(operate(&self.base, &self.ops, env, flow)?.into_inner())
    }
}

fn operate<'a, X: Grammar, Y>(
    base: &Ranged<OpsExpr<X>>,
    ops: &[Ranged<InfixOperation<Y>>],
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<Ranged<PowerTy>, QuasiTypeError> {
    let mut ty = base.to_ranged_power_ty(env, flow)?;
    let start = ty.start;
    let mut prev_class = None;
    // Only the first operand is a single node with its own literal text — once an operator
    // has run, the accumulated `ty` is a synthesized value spanning multiple nodes.
    let mut lhs_text: Option<&dyn Fn() -> String> = Some(&|| base.print());
    for op in ops {
        let end = op.end;
        let class = precedence_of(op.deref());
        // Only a lower-precedence operator immediately followed by a higher-precedence
        // one actually diverges from math convention (`+` then `*` regroups under
        // left-to-right evaluation; `*` then `+` doesn't, since the multiplication is
        // already a complete sub-expression by the time the addition sees it).
        if let (Some(prev), Some(class)) = (prev_class, class)
            && prev < class
        {
            flow.add_soft_diagnostic(TypeErrorKind::MixedPrecedence.into());
        }
        prev_class = class;
        ty = Ranged::new(
            start,
            check_infix(ty, lhs_text.take(), op.deref(), env, flow)?,
            end,
        );
    }
    Ok(ty)
}

// Loosest to tightest, matching conventional math/language precedence — never ObjectScript's
// own (it has none; every one of these binds equally, strictly left-to-right).
#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum Precedence {
    Logical,
    Comparison,
    Additive,
    Multiplicative,
    Power,
}

// `None` breaks the chain: string concatenation (`_`) has no consensus conventional
// precedence to check against, and a pattern match (`Match`) isn't a binary operator at all.
fn precedence_of<X>(op: &InfixOperation<X>) -> Option<Precedence> {
    let InfixOperation::Other { op, .. } = op else {
        return None;
    };
    match op.deref() {
        cos::Operator::Or(_)
        | cos::Operator::And(..)
        | cos::Operator::NAnd(_)
        | cos::Operator::NOr(_)
        | cos::Operator::LO(_)
        | cos::Operator::LA(_) => Some(Precedence::Logical),
        cos::Operator::Eq(_)
        | cos::Operator::Ne(_)
        | cos::Operator::Le(_)
        | cos::Operator::Lt(_)
        | cos::Operator::Ge(_)
        | cos::Operator::Gt(_)
        | cos::Operator::Ng(_)
        | cos::Operator::Nl(_)
        | cos::Operator::Contains(_)
        | cos::Operator::NotContains(_)
        | cos::Operator::SortsAfter(_)
        | cos::Operator::Follows(_)
        | cos::Operator::NotSortsAfter(_)
        | cos::Operator::NotFollows(_) => Some(Precedence::Comparison),
        cos::Operator::Add(_) | cos::Operator::Sub(_) => Some(Precedence::Additive),
        cos::Operator::Mul(_)
        | cos::Operator::Div(..)
        | cos::Operator::IntDiv(_)
        | cos::Operator::Mod(..) => Some(Precedence::Multiplicative),
        cos::Operator::Pow(_) => Some(Precedence::Power),
        cos::Operator::Concat(_) => None,
    }
}

impl TryFrom<&cos::Operator> for TermOp {
    type Error = ();

    fn try_from(value: &cos::Operator) -> Result<Self, Self::Error> {
        match value {
            cos::Operator::Eq(..) => Ok(Self::Eq),
            cos::Operator::Ne(..) => Ok(Self::Ne),
            cos::Operator::Le(..) => Ok(Self::Le),
            cos::Operator::Lt(..) => Ok(Self::Lt),
            cos::Operator::Ge(..) => Ok(Self::Ge),
            cos::Operator::Gt(..) => Ok(Self::Gt),
            cos::Operator::Ng(..) => Ok(Self::Ng),
            cos::Operator::Nl(..) => Ok(Self::Nl),
            cos::Operator::Add(..) => Ok(Self::Add),
            cos::Operator::Sub(..) => Ok(Self::Sub),
            cos::Operator::Pow(..) => Ok(Self::Pow),
            cos::Operator::Mul(..) => Ok(Self::Mul),
            cos::Operator::IntDiv(..) => Ok(Self::IntDiv),
            cos::Operator::Mod(..) => Ok(Self::Mod),
            _ => Err(()),
        }
    }
}

// `lhs op rhs` as a term over one variable's quasity, when one side is a constant and the other
// such a term: the shape a condition refines a flow on.
fn related(lhs: &PowerTy, op: TermOp, rhs: &PowerTy) -> Option<PowerTy> {
    let (target, term) = match (lhs, rhs) {
        (c, PowerTy::Term { target, term }) if let Some(c) = c.as_const() => (
            *target,
            Term::infix(Term::Const(c.clone()), op, term.clone()),
        ),
        (PowerTy::Term { target, term }, c) if let Some(c) = c.as_const() => (
            *target,
            Term::infix(term.clone(), op, Term::Const(c.clone())),
        ),
        _ => return None,
    };
    Some(PowerTy::Term { target, term })
}

fn check_infix<'a, X>(
    lhs: Ranged<PowerTy>,
    lhs_text: Option<&dyn Fn() -> String>,
    op: &InfixOperation<X>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<PowerTy, TypeError> {
    match op {
        cos::InfixOperation::Match { .. } => {
            ranged_quasi_ty_to_ty(env, flow, &lhs, lhs_text)?;
            Ok(PowerTy::from("%Boolean"))
        }
        cos::InfixOperation::Other { op, rhs: rhs_node } => {
            let op = op.deref();
            // `&&` and `||` leave their right operand unevaluated when the left one decides; a
            // quiet pass walks it all the same, as it walks both branches of a constant `If`.
            if let (Some(c), cos::Operator::LA(_) | cos::Operator::LO(_)) = (lhs.as_const(), op)
                && c.truthy() == matches!(op, cos::Operator::LO(_))
                && !env.is_quiet()
            {
                return Ok(PowerTy::constant(c.truthy().into()));
            }
            let rhs = rhs_node.to_ranged_power_ty(env, flow)?;
            if let Ok(o) = TermOp::try_from(op)
                && let Some(related) = related(&lhs, o, &rhs)
            {
                return Ok(related);
            }
            // A fold that overflows or divides by zero falls through to the plain typing.
            if let (Ok(o), Some(xs), Some(ys)) = (TermOp::try_from(op), lhs.consts(), rhs.consts())
                && let Some(mut cs) = xs
                    .iter()
                    .flat_map(|x| ys.iter().map(|y| eval(x, o, y)))
                    .collect::<Option<Vec<_>>>()
                && let Some(c) = cs.pop()
            {
                return Ok(PowerTy::union(c, cs));
            }
            if matches!(op, cos::Operator::Concat(_))
                && *lhs == PowerTy::NullFreeList
                && *rhs == PowerTy::NullFreeList
            {
                return Ok(PowerTy::NullFreeList);
            }
            let lhs = ranged_quasi_ty_to_ty(env, flow, &lhs, lhs_text)?;
            let rhs = ranged_quasi_ty_to_ty(env, flow, &rhs, Some(&|| rhs_node.print()))?;
            Ok(match op {
                cos::Operator::Add(_) | cos::Operator::Sub(_) => {
                    // The result is a number, never the object `""` joins to.
                    let string = |ty| match ty {
                        Ty::EmptyStr => "%String".into(),
                        ty => ty,
                    };
                    env.merge_ty(string(lhs), string(rhs)).into()
                }
                cos::Operator::Pow(_) | cos::Operator::Mul(_) | cos::Operator::Div(..) => {
                    PowerTy::from("%DataType")
                }
                cos::Operator::IntDiv(_) | cos::Operator::Mod(..) => PowerTy::from("%Integer"),
                // Two lists concatenated are a list, holding a null element if either may.
                cos::Operator::Concat(_) if lhs.is_list() && rhs.is_list() => {
                    env.merge_ty(lhs, rhs).into()
                }
                cos::Operator::Concat(_) => PowerTy::from("%String"),
                // Every comparison and logical operator.
                _ => PowerTy::from("%Boolean"),
            })
        }
    }
}

fn eval(x: &Const, o: TermOp, y: &Const) -> Option<Const> {
    let t = Term::infix(Term::Const(x.clone()), o, Term::Const(y.clone()));
    // the const doesn't matter
    t.eval(&types::Const::Integer(0))
}

impl<T: Print> CheckExprInner for cos::OpsExpr<T> {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        match self {
            OpsExpr::Base(expr) => expr.to_power_ty(env, flow),
            OpsExpr::Prefixed { op, remaining } => {
                let ty = remaining.as_ref().to_power_ty(env, flow)?;
                Ok(check_prefix(op, ty, env)?)
            }
        }
    }
}

fn check_prefix(op: &PrefixOperator, ty: PowerTy, env: &CodeEnv) -> Result<PowerTy, TypeError> {
    match ty {
        _ if let Some(c) = ty.as_const() => Ok(match op {
            cos::PrefixOperator::Not(_) => PowerTy::constant((!c.truthy()).into()),
            cos::PrefixOperator::Minus(_) => PowerTy::from("%DataType"),
            cos::PrefixOperator::Plus(_) => c
                .as_integer()
                .map_or(PowerTy::from("%DataType"), |n| PowerTy::constant(n.into())),
        }),
        PowerTy::Term { target, term } if matches!(op, cos::PrefixOperator::Not(_)) => {
            Ok(PowerTy::Term {
                target,
                term: term.negate(),
            })
        }
        ty => match op {
            // The operand is read, so an undefined one stays undefined for whoever values it.
            cos::PrefixOperator::Not(_) => Ok(match ty.to_maybe_ty(env) {
                MaybeTy::Undefined => PowerTy::undefined(),
                MaybeTy::Maybe(_) => MaybeTy::Maybe(Ty::from("%Boolean")).into(),
                MaybeTy::Plain(_) => PowerTy::from("%Boolean"),
            }),
            cos::PrefixOperator::Minus(_) | cos::PrefixOperator::Plus(_) => Ok(ty),
        },
    }
}

// What a member is taken from: the class `base` names, or its value read at its own range: an
// undefined one is reported there, not over the whole member expression, and the member is still
// resolved on its type.
fn receiver<'a, T: Print>(
    base: &Ranged<ExprOps<T>>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<ClsOrIns, QuasiTypeError> {
    match class_receiver(env, base) {
        Some(obj) => Ok(obj),
        None => {
            let ty = CheckExprInner::to_power_ty(base.deref(), env, flow)?;
            let ty = flow.with_range(env.range(base), |flow| flow.value(&ty, || base.print()))?;
            Ok(ClsOrIns::Ins(ty))
        }
    }
}

// `base` where it is no expression to evaluate: the class `##class(C)` or `$SYSTEM.A.B` names, a
// missing one reported and taken as `Any`, or the instance `$SYSTEM.A.B.M()` is.
fn class_receiver<T>(env: &CodeEnv<'_>, base: &Ranged<ExprOps<T>>) -> Option<ClsOrIns> {
    if let Some(obj) = system_class(env, base.deref(), env.range(base)) {
        Some(obj)
    } else if let ExprOps::Base(atom) = base.deref()
        && let ParenedExpr::Normal(atom) = atom.deref()
        && let AtomicExpr::Class {
            cls, oref: None, ..
        } = atom.deref().deref()
    {
        let cls = ClassTy::from(env.qualify_class_name(&cls.deref().print()));
        Some(named_receiver(env, cls, env.range(atom.deref())))
    } else {
        None
    }
}

// The class `cls`, named at `range`, as a receiver: a missing one is reported and taken as `Any`.
fn named_receiver(env: &CodeEnv<'_>, cls: ClassTy, range: bindings::Range) -> ClsOrIns {
    match env.named_class(&cls.name, range) {
        Some(_) => ClsOrIns::Cls(cls),
        None => {
            let cls = cls.name;
            env.add_soft_error(TypeErrorKind::CannotFindClass { cls }.into(), range);
            ClsOrIns::Ins(Ty::Any)
        }
    }
}

impl<T: Print> CheckExprInner for ExprOps<T> {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        match self {
            ExprOps::Base(base) => base.to_power_ty(env, flow),
            ExprOps::Then { base, op } => {
                let (start, end) = (env.range(base).start, env.range(&op.mem).end);
                if let Some(obj) = system_class(env, self, bindings::Range { start, end }) {
                    return Ok(match obj {
                        ClsOrIns::Ins(ty) => ty.into(),
                        ClsOrIns::Cls(_) => class_as_value(flow),
                    });
                }
                let obj = match class_receiver(env, base) {
                    Some(obj) => obj.map(PropertyTy::Value),
                    None if op.mem.is_parameter() => {
                        let (base, range) = (base.deref().deref(), env.range(base));
                        parameter_receiver(base, range, true, env, flow)?.map(PropertyTy::Value)
                    }
                    None => base_property(base, env, flow)?,
                };
                let result = check_member_ref(obj, &op.mem, op.args.as_ref(), env, flow)?;
                match narrow_is_a(base, op, env, flow)? {
                    Some(narrowing) => Ok(narrowing),
                    None => defined(result),
                }
            }
        }
    }
}

// A true `x.%IsA("C")` or `x.%Extends("C")` proves the local `x` an instance of `C`: it reads as
// `C` there when `C` is its class or a subclass of it, and stays as it was where the test holds
// nothing new. Both methods are %SystemBase's, hard-coded here as `$ISOBJECT` is.
fn narrow_is_a<'a, T: Print>(
    base: &Ranged<ExprOps<T>>,
    op: &SufOp,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<Option<PowerTy>, QuasiTypeError> {
    if matches!(op.mem.id().as_str(), "%IsA" | "%Extends")
        && let Some(args) = &op.args
        && let [arg] = args.items(env).as_slice()
        && let Some(cos::MthArg::Expr { expr, expand: None }) = arg.deref()
        && let Some(Const::String(class)) = Const::from_literal(&expr.print())
        && let ExprOps::Base(atom) = base.deref()
        && let ParenedExpr::Normal(atom) = atom.deref()
        && let AtomicExpr::Variable(variable) = atom.deref().deref()
        && let Left(local) = variable.as_local(env, flow)?
        && local.subs.is_empty()
    {
        let old_ty = flow.handle_get(local.clone())?.to_maybe_ty(env);
        let target = Ty::from(class);
        let old = old_ty.maybe_defined();
        let classes = matches!((old, &target), (Some(Ty::OREF(_)), Ty::OREF(_)));
        let narrowed = match old {
            // `None` too: as `C`, `x` would lose its own class where the outcome is not known.
            Some(old) if classes && env.is_class_or_subclass(&target, old) != Some(true) => {
                old.clone()
            }
            _ => target,
        };
        let var = flow.fresh();
        let cases = vec![("0", old_ty), ("1", MaybeTy::Plain(narrowed))];
        flow.handle_refine(local, PowerTy::case(var, cases, None))?;
        return Ok(Some(PowerTy::bind(var)));
    }
    Ok(None)
}

// The receiver of `base.#NAME` and, without the `note` on a string, `$Parameter(base, "NAME")`.
// Measured on IRIS 2026.2: a string there names the class, in package `User` when it gives none.
fn parameter_receiver<'a>(
    base: &(impl CheckExprInner + Print),
    range: bindings::Range,
    note: bool,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<ClsOrIns, QuasiTypeError> {
    let value = base.to_power_ty(env, flow)?;
    match value.as_const() {
        Some(types::Const::String(name)) => {
            if note {
                env.add_soft_error(TypeErrorKind::ParameterOfString.into(), range);
            }
            let package = match name.contains('.') || name.starts_with('%') {
                true => "",
                false => "User.",
            };
            let cls = ClassTy::from(format!("{package}{name}"));
            Ok(named_receiver(env, cls, range))
        }
        _ => flow
            .with_range(range, |flow| flow.value(&value, || base.print()))
            .map(ClsOrIns::Ins),
    }
}

// The base of a member operation, keeping a collection property a collection (rather than its
// `%Collection.Abstract*` class) so `..List.GetAt(i)` is typed by the element.
fn base_property<'a, T: Print>(
    base: &Ranged<ExprOps<T>>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<ClsOrIns<PropertyTy>, QuasiTypeError> {
    if let Some(obj) = class_receiver(env, base) {
        return Ok(obj.map(PropertyTy::Value));
    }
    let (obj, mem) = match base.deref() {
        ExprOps::Then { base: inner, op } if op.args.is_none() && !op.mem.is_parameter() => {
            (receiver(inner, env, flow)?, op.mem.deref())
        }
        ExprOps::Base(atom)
            if let ParenedExpr::Normal(atom) = atom.deref()
                && let AtomicExpr::Member { member, args: None } = atom.deref().deref() =>
        {
            (env.this_or_any(flow), member.deref())
        }
        _ => return Ok(receiver(base, env, flow)?.map(PropertyTy::Value)),
    };
    read_member(env, &obj, mem.is_parameter(), mem.id(), env.range(mem)).map(ClsOrIns::Ins)
}

// What `obj.name` or `obj.#name` holds, named at `range`.
fn read_member(
    env: &CodeEnv<'_>,
    obj: &ClsOrIns,
    is_parameter: bool,
    name: String,
    range: bindings::Range,
) -> Result<PropertyTy, QuasiTypeError> {
    if is_parameter {
        read_parameter::<Parameters>(env, obj, name, range).map(PropertyTy::Value)
    } else {
        let property = env.resolve_mem::<Properties<Read>>(obj, name, range);
        referenced(env, range, property)
    }
}

// What `..#name` holds or, with `RunParameters`, `obj.#name` and `$Parameter(obj, "name")`.
fn read_parameter<N: Namespace<Ty = ParameterDetails>>(
    env: &CodeEnv<'_>,
    obj: &ClsOrIns,
    name: String,
    range: bindings::Range,
) -> Result<Ty, QuasiTypeError> {
    let parameter = env.resolve_mem::<N>(obj, name, range);
    referenced(env, range, parameter).map(|parameter| parameter_ty(env, &parameter))
}

// `..mem` or `..#mem`, read or called.
fn check_own_member<'a>(
    mem: &Ranged<MemberRef>,
    args: Option<&Ranged<MthArgList>>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<Option<Ty>, QuasiTypeError> {
    let this = env.this_or_any(flow);
    if mem.is_parameter() && args.is_none() {
        let parameter = read_member(env, &this, true, mem.id(), env.range(mem))?;
        Ok(Some(env.value_ty(&parameter)))
    } else {
        check_member_ref(this.map(PropertyTy::Value), mem, args, env, flow)
    }
}

// `base.mem` or `base.#mem`, read or called.
fn check_member_ref<'a>(
    base: ClsOrIns<PropertyTy>,
    mem: &Ranged<MemberRef>,
    args: Option<&Ranged<MthArgList>>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<Option<Ty>, QuasiTypeError> {
    let (name, range) = (mem.id(), env.range(mem));
    match (mem.deref(), args) {
        (MemberRef::Normal { id }, _) => check_member_of(base, id, args, env, flow),
        (MemberRef::Parameter { .. }, None) => {
            let obj = base.map(|base| env.value_ty(&base));
            read_parameter::<RunParameters>(env, &obj, name, range).map(Some)
        }
        (MemberRef::Parameter { .. }, Some(_)) => {
            parameter_is_constant(env, &base.map(|base| env.value_ty(&base)), name, range)
        }
    }
}

fn check_member_of<'a>(
    base: ClsOrIns<PropertyTy>,
    mem: &cos::QuotableClassMemberName,
    args: Option<&Ranged<MthArgList>>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<Option<Ty>, QuasiTypeError> {
    if let ClsOrIns::Ins(PropertyTy::Collection { kind, element }) = &base
        && let Some(args) = args
    {
        let datatype = env.collection_datatype(element);
        if let Some(proc) = collection_method(*kind, element, &mem.name(), datatype) {
            let proc = TyProcedureOrAny::Procedure(proc);
            return check_call(env, flow, proc, args.items(env), env.range(mem));
        }
    }
    let obj = base.map(|base| env.value_ty(&base));
    check_member(
        obj,
        mem.name(),
        env.range(mem),
        args.map(|args| args.items(env)),
        env,
        flow,
    )
}

// The `%Collection.AbstractList`/`AbstractArray` methods whose signatures involve the element
// type; the rest resolve on the collection class.
fn collection_method(
    kind: bindings::CollectionKind,
    element: &Ty,
    name: &str,
    datatype: Option<bool>,
) -> Option<std::sync::Arc<TyProcedure>> {
    let key = kind.key_ty();
    let element = element.clone();
    let (normal_args, out) = match name {
        // The `*OfDT` classes default the key and take `RemoveAt(key)`; the `*OfObj` classes
        // require it and take `RemoveAt(key, Output success)`. An unknown element gets both.
        "GetAt" => {
            let default = (datatype != Some(false)).then_some(match kind {
                bindings::CollectionKind::List => "0",
                bindings::CollectionKind::Array => "\"\"",
            });
            (vec![arg(None, "key", key, default)], element)
        }
        "RemoveAt" => {
            let mut args = vec![arg(None, "key", key, None)];
            if datatype != Some(true) {
                args.push(arg(Some(RefMode::Output), "success", "%Boolean", None));
            }
            (args, element)
        }
        "GetNext" | "GetPrevious" => (vec![arg(Some(RefMode::ByRef), "key", key, None)], element),
        "SetAt" => (
            vec![
                arg(None, "element", element, None),
                arg(None, "key", key, None),
            ],
            Ty::from("%Status"),
        ),
        "Insert" if kind == bindings::CollectionKind::List => (
            vec![arg(None, "element", element, None)],
            Ty::from("%Status"),
        ),
        "InsertAt" if kind == bindings::CollectionKind::List => (
            vec![
                arg(None, "element", element, None),
                arg(None, "key", key, None),
            ],
            Ty::from("%Status"),
        ),
        "Count" => (vec![], Ty::from("%Integer")),
        _ => return None,
    };
    Some(generated_procedure(normal_args, None, out))
}

// `$SYSTEM.A.B` as the class `%SYSTEM.A.B`, however many parts: the `%SYSTEM` classes have no
// properties, so each argument-less `.X` is a part of the name. `$SYSTEM.A.B.M()` is the instance
// of `%SYSTEM.A.B.M` when that is a class, a kernel accessor (`$system.Context.SQL()`), else a
// method call, which like anything past the class is left to the ordinary member resolution.
// The class is named at `range`.
fn system_class<T>(
    env: &CodeEnv<'_>,
    expr: &ExprOps<T>,
    range: bindings::Range,
) -> Option<ClsOrIns> {
    let mut ops = vec![];
    let mut base = expr;
    while let ExprOps::Then { base: inner, op } = base {
        ops.push(op);
        base = inner.deref();
    }
    let (last, parts) = ops.split_first()?;
    if !is_system_var(base)
        || ops.iter().any(|op| op.mem.is_parameter())
        || parts.iter().any(|op| op.args.is_some())
    {
        return None;
    }
    let mut name = "%SYSTEM".to_string();
    for op in parts.iter().rev().chain([last]) {
        name = format!("{name}.{}", op.mem.id());
    }
    let named = env.named_class(&name, range);
    match last.args {
        None => Some(ClsOrIns::Cls(ClassTy::from(name))),
        Some(_) => named.map(|_| ClsOrIns::Ins(Ty::OREF(ClassTy::from(name)))),
    }
}

fn is_system_var<T>(base: &ExprOps<T>) -> bool {
    let ExprOps::Base(base) = base else {
        return false;
    };
    let ParenedExpr::Normal(base) = base.deref() else {
        return false;
    };
    matches!(
        base.deref().deref(),
        AtomicExpr::SpecialVariable { var, .. } if matches!(var.deref(), SpecialVariable::SYSTEM(..))
    )
}

// `obj.name`, named at `range`, read or called with `args`.
fn check_member<'a, 'b>(
    obj: ClsOrIns,
    name: String,
    range: bindings::Range,
    args: Option<impl Iterator<Item = &'b Ranged<Option<cos::MthArg>>> + Clone>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<Option<Ty>, QuasiTypeError> {
    match args {
        None => {
            let member = read_member(env, &obj, false, name, range)?;
            Ok(Some(env.value_ty(&member)))
        }
        // A method anywhere in the chain before a property anywhere, as IRIS resolves it, and the
        // `%DispatchMethod` hook once neither has the name.
        Some(args) => {
            let method = match env.find_mem::<Methods>(&obj, &name, range)? {
                Some(method) => Some(method),
                // `..Prop(subs)`: a property, which IRIS requires to be multidimensional, its node
                // typed like the property.
                None => match env.lookup_mem::<Properties<Called>>(&obj, &name, range)? {
                    Some(property) => {
                        let property = referenced(env, range, Ok(property))?;
                        let node = property.node_ty(name, args.clone().any(|a| a.is_some()))?;
                        builtins::check_args_any(env, flow, args)?;
                        return Ok(Some(node));
                    }
                    None => env.dispatched_mem::<Methods>(&obj, &name, range),
                },
            };
            let method = match method {
                Some(method) => Ok(method),
                // Neither: reported as a missing method.
                None => env.resolve_mem::<Methods>(&obj, name.clone(), range),
            };
            let method = referenced(env, range, method)?;
            check_call(env, flow, method, args, range)
        }
    }
}

// A class where a value is read: reported, and read as `Any`.
fn class_as_value(flow: &Flow<'_>) -> PowerTy {
    flow.add_soft_diagnostic(TypeErrorKind::ClassIsNoValue.into());
    Ty::Any.into()
}

// `None`: no return type is declared, and IRIS hands back the `Quit`'s value or raises <COMMAND>.
fn defined(ty: Option<Ty>) -> Result<PowerTy, QuasiTypeError> {
    Ok(ty.map_or(MaybeTy::Maybe(Ty::Any).into(), PowerTy::from))
}

// `..P` where IRIS wants a variable (`$GET`, `MERGE`, `SET $LISTBUILD(...) =`): a MultiDimensional
// property is one; any other compiles and throws `<OBJECT DISPATCH>` on reaching it.
fn require_multidimensional<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    member: &cos::QuotableClassMemberName,
) -> Result<(), QuasiTypeError> {
    let name = member.name();
    let property =
        env.lookup_mem::<Properties<Read>>(&env.this_or_any(flow), &name, env.range(member))?;
    match property.map(|property| property.ty.node_ty(name.clone(), true)) {
        Some(Err(_)) => Err(TypeErrorKind::PropertyAsVariable { name }
            .at(env.range(member))
            .into()),
        _ => Ok(()),
    }
}

impl CheckExprInner for cos::GetTarget {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        match self {
            cos::GetTarget::Var(var) => var.to_power_ty(env, flow),
            cos::GetTarget::Member { member, args } => {
                if args.is_none() {
                    require_multidimensional(env, flow, member.deref())?;
                }
                let (obj, range) = (env.this_or_any(flow), env.range(member));
                let args = args.as_ref().map(|args| args.items(env));
                defined(check_member(obj, member.name(), range, args, env, flow)?)
            }
            cos::GetTarget::Indirection(ind) => Ok(ind.to_power_ty(env, flow)?),
            cos::GetTarget::Fun(call) => call.to_power_ty(env, flow),
            cos::GetTarget::Sub { base, op } => {
                let base = base_property(base, env, flow)?;
                defined(check_member_of(base, &op.mem, op.args.as_ref(), env, flow)?)
            }
        }
    }
}

// `##super(args)`: calls the superclass's version of the enclosing method.
fn check_super_call<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    args: &Ranged<MthArgList>,
) -> Result<Option<Ty>, QuasiTypeError> {
    let range = env.range(args);
    let ty = env.resolve_super_mstr(range)?;
    check_call(env, flow, ty, args.items(env), range)
}

// A member named at `range`, recorded as a reference to where it's declared.
fn referenced<T>(
    env: &WorkspaceEnv<'_>,
    range: bindings::Range,
    member: Result<types::Member<T>, TypeError>,
) -> Result<T, QuasiTypeError> {
    let member = member?;
    if let Some(location) = &member.location {
        env.reference(range, location.clone());
    }
    Ok(member.ty)
}

// `..#NAME(..)`: a parameter is a constant, recorded as a reference all the same.
fn parameter_is_constant<T>(
    env: &CodeEnv<'_>,
    obj: &ClsOrIns,
    name: String,
    range: bindings::Range,
) -> Result<T, QuasiTypeError> {
    let parameter = env.resolve_mem::<Parameters>(obj, name.clone(), range);
    referenced(env, range, parameter)?;
    Err(TypeErrorKind::ParameterIsConstant { name }.into())
}

// `Set obj.X = v`, or `Set obj.X(subs) = v` for a node of a multidimensional property.
fn check_set_member<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    obj: ClsOrIns,
    mem: &cos::QuotableClassMemberName,
    subs: Option<&Ranged<MthArgList>>,
) -> Result<Option<Ty>, QuasiTypeError> {
    let subscripted = match subs {
        Some(subs) => {
            builtins::check_args_any(env, flow, subs.items(env))?;
            Some(subs.items(env).any(|a| a.is_some()))
        }
        None => None,
    };
    assigned_member(env, &obj, mem.name(), env.range(mem), subscripted)
}

// The declared type `Set obj.name = v` assigns to, or with `subscripted`, which says whether any
// subscript is given, the check of the node `Set obj.name(subs) = v`.
fn assigned_member(
    env: &CodeEnv<'_>,
    obj: &ClsOrIns,
    name: String,
    range: bindings::Range,
    subscripted: Option<bool>,
) -> Result<Option<Ty>, QuasiTypeError> {
    let property = match subscripted {
        Some(_) => env.resolve_mem::<Properties<AssignNode>>(obj, name.clone(), range),
        None => env.resolve_mem::<Properties<Assign>>(obj, name.clone(), range),
    };
    Ok(match (referenced(env, range, property)?, subscripted) {
        (property, Some(subscripted)) => property.node_ty(name, subscripted).map(|_| None)?,
        (PropertyTy::Value(ty), None) => Some(ty),
        (_, None) => None,
    })
}

fn check_param_arg<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    par: FormalArg,
    arg: &Ranged<Option<cos::MthArg>>,
    declared_at: Option<bindings::Location>,
) -> Result<(), QuasiTypeError> {
    {
        let arg_text = match arg.deref() {
            Some(cos::MthArg::ByRef { target, .. }) => target.print(),
            Some(cos::MthArg::Expr { expr, .. }) => expr.print(),
            None => "".to_string(),
        };
        if !arg_text.starts_with(&par.name) {
            let prefix = if par.mode.is_none() { "" } else { "." };
            let (label, padding_right) = if let Some(default) = par.default.as_ref()
                && arg.is_none()
            {
                (format!("{}{}: {}", prefix, par.name, default), false)
            } else {
                (format!("{}{}:", prefix, par.name), arg.is_some())
            };
            env.hint(bindings::InlayHint {
                position: env.position(arg.start),
                label,
                padding_left: false,
                padding_right,
            });
        }
    }
    // A mode mismatch compiles (the caller's `.` alone decides by-reference; `ByRef`/`Output`
    // document intent), so it's reported softly and the rest of the call is still checked.
    let mode_mismatch = |flow: &Flow<'a>, given| {
        flow.add_soft_diagnostic(
            TypeError::mismatch_argument_mode(
                par.name.clone(),
                par.mode,
                given,
                env.range(arg),
                declared_at.clone(),
            )
            .into(),
        );
    };
    match arg.deref() {
        Some(cos::MthArg::Expr { expr, expand }) => {
            // A value where `Output` is declared: the callee's result never reaches the caller.
            // Where `ByRef` is declared, only a variable the caller could have dotted (a plain
            // local or `%` variable; IRIS takes no dot on a subscript, a global or `i%P`) is
            // noted, as an Information: a constant or an expression takes the value's path by
            // nature, and a variable passed by value is as often meant as not.
            let dottable = expr.as_variable().is_some_and(|var| {
                var.subs.is_none()
                    && matches!(
                        &var.base,
                        AllowMacro::Plain(VariableBase::Local(_) | VariableBase::Public(_))
                    )
            });
            if par.mode == Some(RefMode::Output) {
                mode_mismatch(flow, None);
            } else if par.mode.is_some() && dottable {
                flow.add_soft_diagnostic(
                    TypeError::by_value_to_by_ref(
                        par.name.clone(),
                        env.range(arg),
                        declared_at.clone(),
                    )
                    .into(),
                );
            }
            let target = par.ty.clone().unwrap_or_default();
            let source = expr.to_power_ty(env, flow)?;
            // `args...` spreads `args(1)..args(args)` over this and every later parameter;
            // only the count variable itself is visible here.
            if expand.is_some() {
                return Ok(());
            }
            flow.with_range(env.range(arg), |flow| flow.value(&source, || expr.print()))?;
            env.check_value(&source, &target, env.range(arg), Some(par.name));
        }
        Some(cos::MthArg::ByRef { target, .. }) => {
            check_dottable(env, target, env.range(arg));
            if par.mode.is_none() {
                mode_mismatch(flow, Some(RefMode::ByRef));
            }
            let formal = par.ty.clone().unwrap_or_default();
            let source = PowerTy::from(formal.clone());
            // The callee may read the prior value before writing, so `invalidate` — not a
            // fresh, obligated write — models it: satisfies whatever was pending instead of
            // demanding another read.
            if let Some(Left(local)) = check_target(target, env, flow)? {
                if par.mode == Some(RefMode::Output) {
                    flow.with_range(env.range(arg), |flow| flow.invalidate_output(local, source))?;
                } else {
                    let given = flow.handle_get(local.clone())?;
                    env.check_value(&given, &formal, env.range(arg), Some(par.name));
                    flow.with_range(env.range(arg), |flow| flow.invalidate(local, source))?;
                }
            }
        }
        None => {
            if par.required() {
                flow.add_soft_diagnostic(QuasiTypeError::too_few_arguments(par.name, declared_at));
            }
        }
    }
    Ok(())
}

// Types the parameters of XECUTE or `$XECUTE`, each with the range a refused by-reference one is
// reported at. The code may assign a variable passed by reference: what was known of it is gone.
fn check_xecute_params<'a, 'b>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    params: impl Iterator<Item = (&'b cos::MthArg, bindings::Range)>,
) -> Result<(), QuasiTypeError> {
    for (param, range) in params {
        match param {
            cos::MthArg::Expr { expr, .. } => {
                expr.to_ty(env, flow)?;
            }
            cos::MthArg::ByRef { target, .. } => {
                check_dottable(env, target, range);
                if let Some(variable) = target.as_variable()
                    && let Left(local) = variable.as_local(env, flow)?
                {
                    flow.invalidate(local, Ty::Any.into())?;
                }
            }
        }
    }
    Ok(())
}

// IRIS takes a dot before a plain local or `%` variable or an indirection alone; a subscript, a
// global, `i%P`, a property or a function there does not compile (ERROR #1010/#1011).
fn check_dottable(env: &CodeEnv<'_>, target: &SetTarget, range: bindings::Range) {
    let dottable = matches!(target, SetTarget::Indirection(_))
        || target.as_variable().is_some_and(|var| {
            var.subs.is_none()
                && matches!(
                    &var.base,
                    AllowMacro::Plain(VariableBase::Local(_) | VariableBase::Public(_))
                        | AllowMacro::Macro(_)
                )
        });
    if !dottable {
        not_allowed_in(
            env,
            "Anything but a variable name or an indirection",
            "a by-reference argument",
            "ERROR #1010/#1011",
            range,
        );
    }
}

fn check_call<'a, 'b>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    base: TyProcedureOrAny,
    args: impl Iterator<Item = &'b Ranged<Option<cos::MthArg>>>,
    range: bindings::Range,
) -> Result<Option<Ty>, QuasiTypeError> {
    match base {
        // Unknown callee shape: conservatively assume it might read any public variable.
        // An unknown callee may read or write any public variable.
        TyProcedureOrAny::Any => {
            flow.read_write_publics(true)?;
            Ok(Some(builtins::check_args_any(env, flow, args)?))
        }
        TyProcedureOrAny::Procedure(base) => {
            // `f()` parses as one empty argument; it means no argument at all.
            let mut args: Vec<_> = args.collect();
            if let [only] = args.as_slice()
                && only.is_none()
            {
                args.clear();
            }
            let declared_at = |par: &FormalArg| {
                Some(bindings::Location::new(base.uri.clone()?, par.declared_at?))
            };
            let mut count = 0;
            for (i, &arg) in args.iter().enumerate() {
                count += 1;
                let par = if let Some(par) = base.get_arg(i) {
                    par
                } else if arg.is_none() {
                    continue;
                } else {
                    flow.add_soft_diagnostic(
                        TypeErrorKind::TooManyArguments {
                            takes: ArgCount(base.normal_args.len()),
                        }
                        .at(env.range(arg))
                        .into(),
                    );
                    builtins::check_args_any(env, flow, args[i..].iter().copied())?;
                    break;
                };
                let declared_at = declared_at(&par);
                check_param_arg(env, flow, par, arg, declared_at).with_range(|| env.range(arg))?;
                if matches!(
                    arg.deref(),
                    Some(cos::MthArg::Expr {
                        expand: Some(_),
                        ..
                    })
                ) {
                    count = base.normal_args.len();
                    break;
                }
            }
            for par in (base.normal_args.iter().skip(count)).filter(|par| par.required()) {
                flow.add_soft_diagnostic(QuasiTypeError::too_few_arguments(
                    par.name.clone(),
                    declared_at(par),
                ));
            }
            if let Some(names) = &base.procedure_block {
                hint_public_list(env, names, range.end);
                // A name never bound here isn't shadowed: the callee reaches the outer one.
                // A name the callee receives as a parameter comes from the call itself.
                for name in names {
                    if !flow::is_percent_variable(name)
                        && flow.has_binding(name)?
                        && !base.normal_args.iter().any(|par| par.name == *name)
                        && !flow.is_public(name)?
                    {
                        return Err(TypeErrorKind::RequirePrivateVariable {
                            name: name.to_string(),
                        }
                        .into());
                    }
                }
            }
            // Whatever the callee's public list names, the code it calls reaches every public variable.
            flow.read_write_publics(base.procedure_block.is_none())?;
            Ok(base.out.clone())
        }
    }
}

impl CheckExprInner for MacroCallStruct {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        // Anything reaching here survived expansion: a compile-time macro (see
        // `MacroDefinition::is_compile_time`) or an undefined one.
        check_macro_call(self, false, env, flow)
    }
}

// Measured on IRIS 2026.2: the helpers named here paste their arguments back as run-time code,
// an omitted one included, which `$$GetSimpleMessage` then refuses; `macroText` evaluates a
// blank one and fails; `macroERRORCODE` is its argument alone; `macroGetMessage` is its fourth
// where no message is stored.
fn check_macro_call<'a>(
    call: &MacroCallStruct,
    command: bool,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<PowerTy, QuasiTypeError> {
    let name = call.name.print();
    match env.macro_definition(&name) {
        // Its code may read or set any variable.
        Some(def) if def.unreadable(command) => {
            env.soft_diagnostic(TypeErrorKind::ComputedMacro.at(env.range(&call.name.0)));
            flow.forget_all()?;
            Ok(Ty::Any.into())
        }
        Some(def) => {
            let helper = def.helper().unwrap_or_default();
            let in_call = ["macroERROR^%occMsgXML", "macroEMBEDERROR^%occMsgXML"].contains(&helper);
            let (ty, omitted): (Option<PowerTy>, fn(&str) -> bool) = match helper {
                _ if in_call => (Some("%Status".into()), |arg| arg.trim().is_empty()),
                "macroText^%occMessages" => (Some("%String".into()), str::is_empty),
                "macroGetSimpleMessage^%occMsgXML" => (Some("%String".into()), |_| false),
                "" => (None, |arg| arg.trim().is_empty()),
                _ => (None, |_| false),
            };
            let args = call.args.as_ref().map_or(&[][..], |args| &args.items);
            let mut given = Vec::new();
            for (at, arg) in args.iter().enumerate() {
                if at == 0 && !helper.is_empty() || !omitted(&arg.print()) {
                    let in_call = in_call.then_some(at + 1 == args.len());
                    given.push(check_macro_arg_as_expr(arg, in_call, env, flow)?);
                }
            }
            Ok(match ty {
                None if helper == "macroERRORCODE^%occMsgXML" && given.len() == 1 => {
                    given.remove(0).into()
                }
                None if helper == "macroGetMessage^%occMsgXML" => {
                    let default = given.into_iter().nth(3).unwrap_or("%String".into());
                    builtins::stored_or(env, "%String", default)?
                }
                ty => ty.unwrap_or(Ty::Any.into()),
            })
        }
        None => Err(TypeErrorKind::UndefinedMacro {
            name: name.clone(),
            suggestions: Suggestions(top_similar(&name, env.known_macro_names(), 20)),
        }
        .into()),
    }
}

// The arguments of a class-dictionary command, and how many of those behind the first are an
// origin. Measured on IRIS 2026.2 in 501 runs: the command leaves its first argument defined and
// reads the others, but an origin, which it sets when that is undefined and the member inherited.
fn dictionary_command<'c>(
    call: &'c MacroCallStruct,
    env: &CodeEnv<'_>,
) -> Option<(usize, &'c [Ranged<cos::MacroArg>])> {
    let name = call.name.print();
    let origins = match name.as_str() {
        "comClassKeyGetLvar" | "comMemberKeyGetLvar" | "comSubMemberKeyGetLvar" => 0,
        "comMemberKeyGetLO" | "comSubMemberKeyGetLO" => 1,
        _ => return None,
    };
    let args = call.args.as_ref()?.items.as_slice();
    let def = env.macro_definition(&name)?;
    (def.sets_keyword_default() && def.params.as_ref()?.len() == args.len())
        .then_some((origins, args))
}

// The `Set` target a macro argument is, with the env that places it in the document.
fn macro_arg_as_target<'a>(
    arg: &Ranged<cos::MacroArg>,
    env: &CodeEnv<'a>,
) -> Result<(Ranged<SetTarget>, CodeEnv<'a>), QuasiTypeError> {
    let target = <MGapXMGap<Ranged<SetTarget>>>::parse(&arg.print());
    let target = target.map_err(|_| TypeErrorKind::InvalidMacroArgument {
        reason: "expected a variable to set".into(),
    })?;
    Ok((target.into_inner(), env.shifted(arg.start)))
}

// A macro argument is raw text (it is also substituted verbatim into a `#define` body), so it
// is re-parsed as an expression here, which the env shifted to its start places in the document;
// `in_call` it is the argument of a call the helper pastes it into, by reference too, and spread
// (`args...`) where it is the last (`Some(true)`).
fn check_macro_arg_as_expr<'a>(
    arg: &Ranged<cos::MacroArg>,
    in_call: Option<bool>,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<Ty, QuasiTypeError> {
    let text = arg.print();
    let parsed = if let Some(last) = in_call {
        let arg = <MGapXMGap<Ranged<cos::MthArg<cos::Ellipsis>>>>::parse(&text).ok();
        arg.filter(|_| last || !text.trim_end().ends_with("..."))
            .map(Left)
    } else {
        ExprEntry::parse(&text).ok().map(Right)
    };
    let parsed = parsed.ok_or_else(|| {
        QuasiTypeError::from(TypeErrorKind::InvalidMacroArgument {
            reason: "expected an expression".into(),
        })
    })?;
    let env = env.shifted(arg.start);
    let styled = env.unstyle(0);
    let ty = match parsed {
        Left(arg) => builtins::check_args_any(&env, flow, once(&arg.into_inner().map(Some))),
        Right(expr) => expr.into_inner().to_ty(&env, flow),
    };
    env.restyle(styled);
    Ok(ty?)
}

impl CheckExprInner for Variable {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        match self.as_local(env, flow)? {
            Left(local) => flow.handle_ref(local),
            Right(ty) => Ok(ty),
        }
    }
}

impl CheckExprInner for SpecialVariable {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        match self {
            SpecialVariable::THIS(..) => Ok(check_this(env, flow).into()),
            SpecialVariable::Unknown(name) => {
                let name = name.print();
                let suggestions = top_similar(
                    &name,
                    cos::SPECIAL_VARIABLES.iter().map(|(name, _)| *name),
                    5,
                );
                Err(TypeErrorKind::UnknownSpecialVariable {
                    name,
                    suggestions: Suggestions(suggestions),
                }
                .into())
            }
            _ => Ok(Ty::Any.into()),
        }
    }
}

impl<T: Print> CheckExprInner for ParenedExpr<T> {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        match self {
            ParenedExpr::Normal(normal) => {
                // The only place a `##class(X)` literal's own span is visible before it gets
                // lost to auto-deref (`AtomicExpr::to_power_ty` itself never sees a range) —
                // peek here to record the go-to-definition reference alongside it.
                if let AtomicExpr::Class { cls, .. } = normal.deref().deref() {
                    let name = env.qualify_class_name(&cls.deref().print());
                    env.named_class(&name, env.range(normal.deref()));
                }
                // Same trick, for a bare local-variable read's hover type — `subs: None` only,
                // since a subscripted read's `PowerTy` only reflects "is anything under this
                // variable assigned", not that element's actual type.
                let is_bare_local = matches!(
                    normal.deref().deref(),
                    AtomicExpr::Variable(cos::Variable {
                        base: AllowMacro::Plain(VariableBase::Local(_)),
                        subs: None,
                    })
                );
                let range = is_bare_local.then(|| env.range(normal.deref()));
                let ty = normal.to_power_ty(env, flow)?;
                if let Some(range) = range {
                    env.hover_type(range, ty.to_string());
                }
                Ok(ty)
            }
            ParenedExpr::Paren(inner) => Ok(inner.to_power_ty(env, flow)?),
        }
    }
}

impl CheckExprInner for AtomicExpr {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        match self {
            AtomicExpr::DAO(dao) => dao.to_power_ty(env, flow),
            AtomicExpr::Number(number) => builtins::check_number(number),
            AtomicExpr::Variable(variable) => variable.to_power_ty(env, flow),
            // `""` inside a string literal is a single, literal `"` -- unescape it so the
            // tracked constant is the value the string actually holds, not its source spelling.
            AtomicExpr::String(string) => Ok(PowerTy::constant(types::Const::String(
                string.deref().print().replace("\"\"", "\""),
            ))),
            AtomicExpr::SpecialVariable { var, .. } => {
                report_style(env, cos::special_variable_use(var), &[]);
                var.deref().to_power_ty(env, flow)
            }
            AtomicExpr::This(..) => Ok(check_this(env, flow).into()),
            // `##class(C)oref.M()` runs `C`'s `M` on `oref`: an instance of `C` for the call. A
            // class that doesn't exist is reported here, at the `##class(...)`, not at whatever
            // member is then accessed on it; only an IRIS connection can say so for sure.
            AtomicExpr::Class {
                cls,
                oref: Some(receiver),
                ..
            } => {
                let cls = ClassTy::from(env.qualify_class_name(&cls.deref().print()));
                check_cast_receiver(env, flow, receiver)?;
                if !env.class_exists(&cls.name) {
                    let cls = cls.name;
                    flow.add_soft_diagnostic(TypeErrorKind::CannotFindClass { cls }.into());
                    return Ok(Ty::Any.into());
                }
                Ok(PowerTy::plain(Ty::OREF(cls)))
            }
            // The class itself is the base of a member access, which `class_receiver` reads.
            AtomicExpr::Class { oref: None, .. } => Ok(class_as_value(flow)),
            AtomicExpr::Member { member, args } => {
                defined(check_own_member(member.deref(), args.as_ref(), env, flow)?)
            }
            AtomicExpr::BeginQuoteEndQuote(..) => Ok(PowerTy::from("%String")),
            AtomicExpr::Indirection(x) => Ok(x.to_power_ty(env, flow)?),
            AtomicExpr::FunctionCall(call) => call.to_power_ty(env, flow),
            AtomicExpr::QuoteString { .. } => Ok(Ty::from("%String").into()),
            AtomicExpr::Super(sup) => defined(check_super_call(env, flow, &sup.prefixed)?),
            AtomicExpr::CallSubroutine {
                label,
                routine,
                args,
                ..
            } => defined(check_label_call(
                env,
                flow,
                label.deref().as_ref(),
                None,
                routine.as_ref(),
                args,
                env.range(label),
                true,
            )?),
            AtomicExpr::CacheDirectCallback(..) => Err(TypeErrorKind::CacheDirectCallback.into()),
            AtomicExpr::QuoteExpression { .. } => Err(unimplemented("'##quoteExp(...)'")),
            // The inner expression runs in the compiler, not here, and its text becomes the code.
            AtomicExpr::CompileTime { .. } => Ok(Ty::Any.into()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_label_call<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    label: Option<&Ranged<AllowIndirection<Label>>>,
    offset: Option<&Ranged<Expr>>,
    routine: Option<&ExtendedRoutineReference>,
    args: &Option<MthArgList>,
    range: bindings::Range,
    extrinsic: bool,
) -> Result<Option<Ty>, QuasiTypeError> {
    let label = label
        .map(|label| plain_name(env, flow, label))
        .transpose()?
        .flatten();
    let offset = offset.map(|offset| offset.to_ty(env, flow)).transpose()?;
    let routine = routine
        .map(|routine| plain_name(env, flow, &routine.name))
        .transpose()?;
    // `label^@routine`: IRIS looks `label` up in the routine named when the line runs.
    let label = label.filter(|_| routine != Some(None));
    call_label(
        env,
        flow,
        label,
        offset.is_some(),
        routine.flatten(),
        args,
        range,
        extrinsic,
    )
}

#[allow(clippy::too_many_arguments)]
fn call_label<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    label: Option<String>,
    offset: bool,
    routine: Option<String>,
    args: &Option<MthArgList>,
    range: bindings::Range,
    extrinsic: bool,
) -> Result<Option<Ty>, QuasiTypeError> {
    let nested = routine.is_none()
        && label
            .as_deref()
            .and_then(|label| env.label_entry(label))
            .is_some_and(|entry| entry.nested);
    let proc = resolve_label_soft(env, label.clone(), routine, range)?;
    // `label+n` enters the procedure part-way, where its formal list no longer applies, and which
    // line that is depends on the compiled routine: the label is confirmed, the rest is untyped.
    // A procedure block's lines only its label enters: IRIS raises <NOLINE> when the call runs.
    let proc = if offset {
        match (&proc, &label) {
            (TyProcedureOrAny::Procedure(proc), Some(label)) if proc.procedure_block.is_some() => {
                env.soft_diagnostic(
                    TypeErrorKind::OffsetIntoProcedureBlock {
                        label: label.clone(),
                    }
                    .at(range),
                );
            }
            _ => env.soft_diagnostic(TypeErrorKind::LabelOffset.at(range)),
        }
        TyProcedureOrAny::Any
    } else {
        proc
    };
    if let (true, TyProcedureOrAny::Procedure(proc), Some(label)) = (extrinsic, &proc, &label)
        && !proc.formal_list
    {
        env.soft_diagnostic(
            TypeErrorKind::LabelNotAFunction {
                label: label.clone(),
            }
            .at(range),
        );
    }
    let result = check_call(
        env,
        flow,
        proc,
        args.iter().flat_map(|args| args.items(env)),
        range,
    )?;
    // A nested label runs on this block's variables: what it assigns is assigned here too.
    if let Some(label) = &label
        && nested
    {
        match env.label_writes(label) {
            Some(names) => {
                for name in names {
                    flow.invalidate(Local::bare(name), Ty::Any.into())?;
                }
            }
            None => flow.forget_all()?,
        }
    }
    Ok(result)
}

// Resolves a label reference, with its go-to-definition link. A routine whose labels are out of
// reach: say why, and leave the reference untyped.
fn resolve_label_soft(
    env: &CodeEnv<'_>,
    label: Option<String>,
    routine: Option<String>,
    range: bindings::Range,
) -> Result<TyProcedureOrAny, QuasiTypeError> {
    let proc = match env.resolve_label(label, routine) {
        Err(
            err @ QuasiTypeError::WithoutRange(
                TypeErrorKind::CannotFindLabel { .. }
                | TypeErrorKind::CannotFindRoutine { .. }
                | TypeErrorKind::RoutineNotOnIris { .. }
                | TypeErrorKind::RoutineWithoutSource { .. }
                | TypeErrorKind::IrisLookupFailed { .. },
                _,
            ),
        ) => {
            env.add_soft_error(err, range);
            TyProcedureOrAny::Any
        }
        proc => proc?,
    };
    if let TyProcedureOrAny::Procedure(proc) = &proc
        && let Some(location) = proc.location()
    {
        env.reference(range, location);
    }
    Ok(proc)
}

// A label or routine name — `None` for an indirect one, which we can't know statically, so
// `resolve_label` falls back to `Any` the same way it does for a label that's merely absent. A
// routine's `extension` (an explicit `.mac`/`.int` qualifier) doesn't need checking on its own —
// any routine reference at all already makes `resolve_label` fall back to `Any`.
fn plain_name<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    name: &AllowIndirection<impl Grammar>,
) -> Result<Option<String>, QuasiTypeError> {
    match name {
        AllowIndirection::Plain(name) => Ok(Some(name.print())),
        AllowIndirection::Indirection(indirection) => {
            let _ = indirection.to_ty(env, flow)?;
            Ok(None)
        }
    }
}

fn check_this(env: &CodeEnv<'_>, flow: &Flow<'_>) -> Ty {
    match env.this_or_warn(flow) {
        Some(ClsOrIns::Ins(this)) => Ty::from(this.to_string()),
        // In class methods, ##THIS refers to the string of its class name.
        Some(ClsOrIns::Cls(..)) => Ty::from("%String"),
        None => Ty::Any,
    }
}

impl CheckExprInner for cos::DAO {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        match self {
            cos::DAO::Obj { content, .. } => {
                for bind in content.iter().flat_map(|content| content.items(env)) {
                    bind.value.check(env, flow)?;
                }
                Ok(Ty::from("%DynamicObject").into())
            }
            cos::DAO::Arr { content, .. } => {
                for item in content.iter().flat_map(|content| content.items(env)) {
                    item.check(env, flow)?;
                }
                Ok(Ty::from("%DynamicArray").into())
            }
        }
    }
}

// Every expression a `Write`-style argument holds: the value itself, the `*` character code,
// the `*-` device control, and what its format characters hold.
impl CheckCommandInner for cos::WriteArg {
    fn inner_check<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<(), QuasiTypeError> {
        match self {
            cos::WriteArg::Expr(expr)
            | cos::WriteArg::Dev { val: expr, .. }
            | cos::WriteArg::Char { val: expr, .. } => {
                let _ = expr.to_ty(env, flow)?;
            }
            cos::WriteArg::Fmts(fmts) => {
                for fmt in fmts.iter() {
                    fmt.inner_check(env, flow)?;
                }
            }
        }
        Ok(())
    }
}

// The `?` column and a `/mnemonic(...)`'s parameters.
impl CheckCommandInner for cos::WriteFChar {
    fn inner_check<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<(), QuasiTypeError> {
        match self {
            cos::WriteFChar::Tab(_, _, expr) => {
                let _ = expr.to_ty(env, flow)?;
            }
            cos::WriteFChar::Mnemonic {
                params: Some(params),
                ..
            } => {
                for param in params.items(env) {
                    let _ = param.to_ty(env, flow)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl CheckCommandInner for cos::DAOElem {
    fn inner_check<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<(), QuasiTypeError> {
        match self {
            cos::DAOElem::DAO(dao) => {
                let _ = dao.to_ty(env, flow)?;
            }
            cos::DAOElem::OS { content, .. } => {
                let _ = content.to_ty(env, flow)?;
            }
            _ => (),
        }
        Ok(())
    }
}

trait VariableExt {
    // Try to convert the variable into a local variable, checking any subscript expressions'
    // types along the way — `get` reaches only the exact node for a bare local, but the whole
    // subtree once there are literal subscripts (see `Flow::get`).
    fn as_local<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<Either<Local, PowerTy>, QuasiTypeError>;
}

impl VariableExt for cos::AllowIndirection<Variable> {
    fn as_local<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<Either<Local, PowerTy>, QuasiTypeError> {
        match self {
            cos::AllowIndirection::Plain(var) => var.as_local(env, flow),
            cos::AllowIndirection::Indirection(indirection) => {
                let _ = indirection.to_power_ty(env, flow)?;
                Ok(Right(Ty::Any.into()))
            }
        }
    }
}

impl VariableExt for Variable {
    fn as_local<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<Either<Local, PowerTy>, QuasiTypeError> {
        let subs = (self.subs.iter().flat_map(|subs| subs.items.iter()))
            .map(|item| item.to_ty(env, flow))
            .collect::<Result<Vec<_>, _>>()?;
        match &self.base {
            AllowMacro::Plain(this) => match this {
                VariableBase::Local(name) => Ok(Left(Local {
                    name: name.print(),
                    subs,
                })),
                VariableBase::Public(..)
                | VariableBase::Global(..)
                | VariableBase::StructureSystemVariable { .. } => Ok(Right(Ty::Any.into())),
                // `r%Foo` (the property's last-persisted value) and `i%Foo` (its current
                // in-memory value) both name the same property, so they resolve identically here
                // — ascot only tracks a property's type, not its in-memory-vs-stored value.
                VariableBase::Instance(mem) => {
                    check_instance_member(env, flow, env.range(mem.deref()), mem.name())
                }
                VariableBase::RowInstance(mem) => {
                    check_instance_member(env, flow, env.range(mem.deref()), mem.deref().print())
                }
                VariableBase::ModifiedInstance(var) => undocumented_instance(env, flow, "m%", var),
                VariableBase::SInstance(var) => undocumented_instance(env, flow, "s%", var),
            },
            AllowMacro::Macro(macro_call) => macro_call.to_power_ty(env, flow).map(Either::Right),
        }
    }
}

// `m%Prop`/`s%Prop`: the member as `i%Prop` names it, and a note that the prefix is IRIS's own.
fn undocumented_instance<'a, P>(
    env: &CodeEnv<'a>,
    flow: &Flow<'a>,
    prefix: &str,
    var: &Ranged<Prefix<P, Ranged<QuotableClassMemberName>>>,
) -> Result<Either<Local, PowerTy>, QuasiTypeError> {
    let what = format!("The `{prefix}` property prefix");
    undocumented_syntax(env, what, env.range(var));
    let mem = &var.prefixed;
    check_instance_member(env, flow, env.range(mem), mem.name())
}

fn check_instance_member(
    env: &CodeEnv<'_>,
    flow: &Flow<'_>,
    mem_range: bindings::Range,
    mem: String,
) -> Result<Either<Local, PowerTy>, QuasiTypeError> {
    match env.this_or_warn(flow) {
        None => Ok(Right(Ty::Any.into())),
        Some(ClsOrIns::Cls(_)) => {
            Err(TypeErrorKind::AccessInstanceOnlyMemberFromClassContext { name: mem }.into())
        }
        Some(obj) => {
            let member = read_member(env, &obj, false, mem, mem_range)?;
            Ok(Right(env.value_ty(&member).into()))
        }
    }
}

// Its first line is typed apart from the rest, so this yields commands rather than lines.
fn procedure_commands(main: &ProcedureMain) -> impl Iterator<Item = &Ranged<Command>> {
    (main.line_1.iter().flat_map(commands_of)).chain(
        (main.line_n.iter())
            .flat_map(|line_n| line_n.items.iter())
            .flat_map(commands_of),
    )
}

fn command_lines(main: &RoutineMain) -> impl Iterator<Item = &CommandLine<SGap1>> {
    (main.line_1.iter()).chain(main.line_n.iter().flat_map(|line_n| line_n.items.iter()))
}

// The span of `main`'s commands, for highlighting the whole body in a "missing QUIT" diagnostic.
fn body_end_range(env: &CodeEnv<'_>, main: &RoutineMain) -> Option<bindings::Range> {
    let mut commands = command_lines(main).flat_map(commands_of);
    let first = commands.next()?;
    let end = commands.last().map_or(first.end, |last| last.end);
    Some(env.span(first.start, end))
}

impl CheckCommand for RoutineMain {
    fn check<'a>(&self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<(), TypeError> {
        for line in command_lines(self) {
            line.check(env, flow)?;
        }
        Ok(())
    }
}

impl details::RoutineElementDetails {
    fn args(&self) -> Vec<WithRange<FormalArg>> {
        inputs_of(&self.normal_args, &self.variadic_arg)
    }
}

fn check_procedure(
    this: &Procedure,
    details: &details::RoutineElementDetails,
    env: &CodeEnv<'_>,
) -> Result<(), TypeError> {
    let public_list = match &details.kind {
        details::RoutineElementKind::Subroutine => None,
        details::RoutineElementKind::Procedure { public_list } => Some(public_list.clone()),
    };
    let env = env.with_procedure_block(public_list.is_some());
    let range = env.range(&this.body);
    let creates = Flow::with_procedure(
        &env,
        range,
        details.args(),
        public_list,
        env.with_range(this.header.as_ref().map(|_| None)),
        |flow| check_block_body(&this.body, &env, flow, true),
        false,
    )?;
    if let Some(hint) = creates_hint(details.name.range.end, creates) {
        env.hint(hint);
    }
    Ok(())
}

// The command lines before the first label, or after a procedure's `}`: in no block of their own,
// falling through to `next`. An empty main (no code before the first tag) is the normal, idiomatic
// way to write a tags-only routine -- there's no meaningful position to blame it falling through
// on, so it isn't checked at all rather than flagged with a bogus range.
fn check_loose_lines(
    env: &CodeEnv<'_>,
    lines: &RoutineMain,
    next: Option<&env::LabelEntry>,
) -> Option<bindings::Diagnostic> {
    let range = body_end_range(env, lines)?;
    let next = next.map(|next| &next.output);
    match Flow::with_label(env, range, vec![], Default::default(), None, lines, next) {
        Ok(effects) => {
            if let Some(hint) = creates_hint(range.start, effects.creates) {
                env.hint(hint);
            }
            None
        }
        Err(err) => Some(err.into()),
    }
}

fn inputs_of(
    normal_args: &[WithRange<FormalArg>],
    variadic_arg: &Option<WithRange<FormalArg>>,
) -> Vec<WithRange<FormalArg>> {
    normal_args.iter().chain(variadic_arg).cloned().collect()
}

impl CheckCommand for Subroutine {
    fn check<'a>(&self, env: &CodeEnv<'a>, flow: &mut Flow<'a>) -> Result<(), TypeError> {
        self.body.check(env, flow)
    }
}

pub(crate) fn check_rtn(
    env: &DocumentEnv,
    rtn: &Routine,
    definitions: &crate::MacroDefinitions,
) -> Vec<bindings::Diagnostic> {
    let olc = env.olc();
    let elements = details::routine_elements(olc, rtn.subroutines.as_ref());
    let labels: Vec<_> = elements
        .iter()
        .filter_map(|(elem, details)| {
            let details = details.as_ref()?;
            Some((details, matches!(elem, cos::RoutineElement::Procedure(_))))
        })
        .collect();
    let definitions = crate::Definitions::over(definitions);
    let mut labels = env::scoped_labels(env.uri(), &labels);
    // IRIS reaches a label inside a block from the whole routine, as in a procedure block.
    let mut inside = vec![];
    let lines = elements.iter().filter_map(|(elem, _)| match elem {
        cos::RoutineElement::Subroutine(sub) => Some(&*sub.body),
        cos::RoutineElement::Procedure(procedure) => Some(&procedure.trailer.as_ref()?.lines),
    });
    for command in
        (once(&rtn.main).chain(lines)).flat_map(|lines| command_lines(lines).flat_map(commands_of))
    {
        walk_command(command, &mut |it| {
            let labels = it.right().into_iter().flat_map(|body| &body.subroutines);
            inside.extend(labels.flat_map(|subs| subs.items.iter()));
        });
    }
    let inside: Vec<_> = (inside.into_iter())
        .filter_map(|elem| details::routine_element_kind(olc, elem))
        .collect();
    let inside: Vec<_> = inside.iter().map(|d| (d, false)).collect();
    for (name, entry) in env::scoped_labels(env.uri(), &inside) {
        labels.entry(name).or_insert(entry);
    }
    let env = env.for_routine(labels, &definitions);
    env.continued(rtn);
    let mut diagnostics = Vec::new();
    // The label loose lines fall through to: the element at `i`, when it is a label of the old kind.
    let label_at = |i: usize| match elements.get(i)? {
        (cos::RoutineElement::Subroutine(_), Some(details)) => env.label_entry(&details.name.it),
        _ => None,
    };
    diagnostics.extend(check_loose_lines(&env, &rtn.main, label_at(0)));
    for (i, (elem, details)) in elements.iter().enumerate() {
        let Some(details) = details else { continue };
        if details.formal_list && details.doc.is_empty() {
            let body = match elem {
                cos::RoutineElement::Procedure(p) => Left(&p.body.wrapped),
                cos::RoutineElement::Subroutine(s) => Right(&*s.body),
            };
            let commands = written_commands(&env, body);
            diagnostics.extend(undescribed(
                env.style(),
                "label",
                commands,
                details.name.range,
            ));
        }
        check_argument_order(env.style(), &details.normal_args, &mut diagnostics);
        let result = match elem {
            cos::RoutineElement::Procedure(procedure) => {
                if let Some(trailer) = &procedure.trailer {
                    diagnostics.extend(check_loose_lines(&env, &trailer.lines, label_at(i + 1)));
                }
                check_procedure(procedure, details, &env)
            }
            cos::RoutineElement::Subroutine(subroutine) => {
                check_label_body(&env, details, subroutine).map(|creates| {
                    if let Some(hint) = creates_hint(details.name.range.end, creates) {
                        env.hint(hint);
                    }
                })
            }
        };
        if let Err(err) = result {
            diagnostics.push(err.into());
        }
    }
    diagnostics
}

// A `kind` wanting a description: its body is `commands` commands, the style's minimum or more.
fn undescribed(
    style: Option<&crate::style::Styles>,
    kind: &str,
    commands: usize,
    range: bindings::Range,
) -> Option<bindings::Diagnostic> {
    let min = style?.rules.require_description.as_ref()?.min_body_commands as usize;
    let kind = kind.to_string();
    (commands >= min).then(|| {
        TypeErrorKind::Undescribed { kind, commands }
            .at(range)
            .into()
    })
}

// What IRIS does with a class keyword it can't place: refuse the class for a bad `ClassType`,
// silently drop anything else.

fn class_keyword_issue(issue: &WithRange<details::KeywordIssue>) -> TypeError {
    let details::KeywordIssue { entry, keyword } = &issue.it;
    if keyword.eq_ignore_ascii_case("ClassType") {
        TypeErrorKind::UnrecognizedKeyword {
            kind: "a class",
            entry: entry.clone(),
        }
        .at(issue.range)
    } else {
        TypeErrorKind::UnrecognizedClassKeyword {
            entry: entry.clone(),
        }
        .at(issue.range)
    }
}

fn undocumented(syntax: &[WithRange<String>]) -> impl Iterator<Item = bindings::Diagnostic> {
    syntax.iter().cloned().map(|WithRange { it: what, range }| {
        TypeErrorKind::UndocumentedSyntax { what }.at(range).into()
    })
}

pub(crate) fn check_cls(
    env: &DocumentEnv,
    cls: &details::ClassDetails,
) -> Vec<bindings::Diagnostic> {
    env.comments
        .borrow_mut()
        .extend(cls.comments.iter().cloned());
    env.continued.borrow_mut().extend(&cls.headers);
    env.base.deprecated.set(cls.keywords.deprecated);
    let definitions = cls.headers.iter().map(|header| header.start);
    let definitions = definitions.map(|start| (bindings::Range::point(start), Place::Definition));
    env.places.borrow_mut().extend(definitions);
    let mut diagnostics = Vec::new();
    for issue in &cls.keyword_issues {
        diagnostics.push(class_keyword_issue(issue).into());
    }
    diagnostics.extend(undocumented(&cls.undocumented));
    // A superclass is checked where it is named, like a `##class()` or a declared type; past one
    // nobody can see, a member lookup ends in a hint rather than an error (see `find`).
    for (later, sup) in cls.extends.iter().enumerate() {
        let name = env.base.qualify_class_name(&sup.it, Some(&cls.name.it));
        env.base.check_declared_class(&name, sup.range);
        if let (1.., Some(Some(class_type))) = (later, env.base.class_type(&name)) {
            let (cls, class_type) = (name.clone(), crate::declared::spelled(&class_type));
            let kind = TypeErrorKind::LaterSuperclassClassType { cls, class_type };
            diagnostics.push(kind.at(sup.range).into());
        }
        if env.base.is_final(&name) {
            diagnostics.push(
                TypeErrorKind::FinalClassInherited { cls: name }
                    .at(sup.range)
                    .into(),
            );
        }
    }
    let persistent = env.base.is_persistent(&cls.name.it);
    if persistent && !cls.keywords.no_extent {
        let short = cls.name.it.rsplit('.').next().unwrap_or_default();
        let mut range = cls.name.range;
        range.start.character = range.end.character - short.len() as u32;
        let short = WithRange::new(short.to_string(), range);
        let table = &cls.keywords.sql_table_name;
        diagnostics.extend(sql_reserved_name("Class", "SqlTableName", &short, table));
    }
    for written in &cls.keyword_classes {
        let name = env.base.qualify_class_name(&written.it, Some(&cls.name.it));
        env.base.check_declared_class(&name, written.range);
    }
    // Available to every class without an explicit `Include` (see `CLASS_IMPLICIT_INCLUDES`) --
    // resolved silently (no diagnostic on failure, unlike an explicit `Include`).
    let mut macro_definitions = env.base.implicit_class_definitions();
    // An `Include` is inherited: a subclass sees every include file of its superclasses too.
    let inherited_includes = env.base.inherited_include_names(cls);
    let (inherited_definitions, _) = env.base.resolve_class_includes(&inherited_includes);
    macro_definitions.extend(inherited_definitions);
    let include_names: Vec<String> = cls.include_names.iter().map(|i| i.it.clone()).collect();
    let (own_definitions, failed_includes) = env.base.resolve_class_includes(&include_names);
    let workspace = env.base.workspace;
    for include in &cls.include_names {
        if let Some(location) = workspace.inc_definition(&include.it) {
            env.base.reference(include.range, location);
        }
    }
    macro_definitions.extend(own_definitions);
    let has_unresolved_include = !failed_includes.is_empty();
    // `include_range` is only `None` when there's no `Include` at all, in which case
    // `failed_includes` is empty too and this range is never actually used.
    let include_range = cls.include_range.unwrap_or(cls.name.range);
    for (name, failure) in failed_includes {
        let err = match failure {
            Some(reason) => TypeErrorKind::IrisLookupFailed {
                lookup: IrisLookup {
                    kind: crate::DocKind::Inc,
                    name,
                },
                reason,
            }
            .at(include_range),
            None => TypeErrorKind::CannotFindInclude { name }.at(include_range),
        };
        diagnostics.push(err.into());
    }
    // In name order, as IRIS compiles them: a method body's `#define` reaches the methods after it.
    let mut members = cls.members.in_order();
    members.sort_by(|a, b| a.name.it.cmp(&b.name.it));
    let mut reports = vec![];
    let methods: Vec<_> = (members.iter())
        .map(|member| match &member.kind {
            MemberKindSpecificDetails::MethodOrClassMethod(method) => {
                Some((method, MethodKeywords::of(cls, method, &mut reports)))
            }
            MemberKindSpecificDetails::Query {
                has_text, keywords, ..
            } => {
                evaluate(has_text, keywords, &mut reports);
                None
            }
            _ => None,
        })
        .collect();
    let report = |report| TypeError::keyword_report(report, env.uri()).into();
    diagnostics.extend(reports.into_iter().map(report));
    let mut include_labels = Labels::new();
    let mut seen = HashSet::new();
    for include in (inherited_includes.iter())
        .chain(&include_names)
        .filter(|include| seen.insert(include.as_str()))
    {
        let labels = workspace.include_labels(std::slice::from_ref(include));
        for (member, method) in members.iter().zip(&methods) {
            if let Some((_, keywords)) = method
                && matches!(
                    keywords.body,
                    Body::ObjectScript { .. } | Body::Sql(Dialect::Tsql, _)
                )
                && let Some(label) = labels.get(&member.name.it)
            {
                diagnostics.push(
                    TypeError::method_named_like_included_label(
                        member.name.range,
                        member.name.it.clone(),
                        include.clone(),
                        label.procedure().and_then(|label| label.location()),
                    )
                    .into(),
                );
            }
        }
        include_labels.extend(labels);
    }
    let doc = ClassDocument::new(
        cls.name.it.to_string().into(),
        macro_definitions,
        include_labels,
    );
    for member in &cls.members.duplicates {
        let name = &member.name.it;
        let kept = cls
            .member(details::MemberNs::of(&member.kind), name)
            .expect("a duplicate is set aside in favor of a kept member");
        diagnostics.push(Diagnostic::from(TypeError::duplicated_member_name(
            member.range,
            name.to_string(),
            Location::new(env.uri().to_string(), kept.range),
        )));
    }
    let duplicated = env.base.taken_sql_names(cls, env.uri());
    diagnostics.extend(duplicated.into_iter().map(Diagnostic::from));
    let style = env.base.style();
    // IRIS lays the methods out in name order, and an offset in one that is no procedure block
    // counts through the blocks behind it (measured: `Do Inner+8` ran a line two methods on).
    let last_plain = methods.iter().rposition(|method| {
        matches!(method, Some((_, keywords))
            if matches!(keywords.body, Body::ObjectScript { block: None, .. }))
    });
    for (i, (member, method)) in members.into_iter().zip(&methods).enumerate() {
        env.pinned.set(last_plain.is_some_and(|last| i < last));
        (env.base.deprecated).set(cls.keywords.deprecated || member.deprecated);
        if let MemberKindSpecificDetails::Index(index) = &member.kind {
            let this = ClsOrIns::Ins(Ty::OREF(ClassTy::from(cls.name.it.clone())));
            let plain_keys = index
                .on
                .iter()
                .flatten()
                .filter(|key| key.subscript.is_none());
            for key in plain_keys.map(|key| &key.property) {
                let key_range = key.range;
                // Of a path into an embedded object (`Home.State`), this class's own property.
                let property = key.it.split('.').next().unwrap_or_default().to_string();
                let property = env
                    .base
                    .resolve_mem::<Properties<Indexed>>(&this, property, key_range);
                if let Err(err) = referenced(env.base, key_range, property) {
                    diagnostics.push(err.into_error(|| key_range).into());
                }
            }
        }
        for issue in &member.keyword_issues {
            diagnostics.push(member_keyword_issue(member, issue).into());
        }
        for written in &member.type_names {
            let name = env.base.qualify_class_name(&written.it, Some(&cls.name.it));
            let known = env.base.check_declared_class(&name, written.range);
            // "Do not use the %Collection classes directly as the type of a property." (IRIS
            // documentation, Defining Collection Properties, KEY=GOBJ_propcoll)
            if known
                && matches!(
                    &member.kind,
                    MemberKindSpecificDetails::Property {
                        collection: None,
                        cardinality: None,
                        ..
                    }
                )
                && name.starts_with("%Collection.")
            {
                let kind = TypeErrorKind::CollectionClassAsPropertyType { cls: name.clone() };
                diagnostics.push(kind.at(written.range).into());
            }
            use bindings::ClassType::{Dynamic, Index, Persistent, View};
            if let MemberKindSpecificDetails::Property {
                cardinality: Some(_),
                ..
            } = &member.kind
                && let Some(class_type) = env.base.class_type(&name)
                && class_type != Some(Persistent)
            {
                let cls = name.clone();
                // "Relationships can only be defined for persistent classes." (IRIS
                // documentation, Defining and Using Relationships, KEY=GOBJ_relationships)
                // IRIS 2026.2 refuses only the class types below, with these errors.
                let kind = match class_type {
                    None => TypeErrorKind::RelationshipClassNoClassType { cls },
                    Some(class_type) => TypeErrorKind::RelationshipClassNotPersistent {
                        cls,
                        error: match class_type {
                            Dynamic | Index | View => 5002,
                            _ => 5491,
                        },
                        class_type: crate::declared::spelled(&class_type),
                    },
                };
                diagnostics.push(kind.at(written.range).into());
            }
        }
        let name = &member.name.it;
        let (kind, origin) = match MemberNs::of(&member.kind) {
            MemberNs::Method => ("Method", final_origin::<Methods>(env, cls, name)),
            MemberNs::Property => ("Property", final_origin::<Properties<Read>>(env, cls, name)),
            MemberNs::Parameter => ("Parameter", final_origin::<Parameters>(env, cls, name)),
            _ => ("", None),
        };
        if let Some(origin) = origin {
            diagnostics.push(
                TypeErrorKind::FinalMemberChanged {
                    kind: kind.to_string(),
                    name: name.clone(),
                    cls: origin,
                }
                .at(member.name.range)
                .into(),
            );
        }
        diagnostics.extend(undocumented(&member.undocumented));
        check_property_or_parameter_declaration(env, &cls.name.it, member, &mut diagnostics);
        match &member.kind {
            MemberKindSpecificDetails::MethodOrClassMethod(method) => {
                check_argument_order(style, &method.normal_args, &mut diagnostics)
            }
            MemberKindSpecificDetails::Query { normal_args, .. } => {
                check_argument_order(style, normal_args, &mut diagnostics)
            }
            MemberKindSpecificDetails::Property {
                multidimensional: false,
                transient: false,
                sql_field_name,
                cardinality: None | Some(bindings::Cardinality::One | bindings::Cardinality::Parent),
                ..
            } if persistent => {
                let (name, field) = (&member.name, sql_field_name);
                diagnostics.extend(sql_reserved_name("Property", "SqlFieldName", name, field));
            }
            _ => {}
        }
        // Measured on IRIS 2026.2: the text of an `As COSEXPRESSION` parameter is the body of a
        // generated class method `<name>P`. A place after a doubled quote is reported one column
        // to the left for each.
        if let MemberKindSpecificDetails::Parameter(ParameterDetails {
            default: Some(value),
            as_type: Some(cos::ParameterType::CosExpression(..)),
        }) = &member.kind
            && let Some(Const::String(body)) = Const::from_literal(&value.it.print())
            && !body.trim().is_empty()
        {
            let generated = MethodDetails {
                is_class_method: true,
                out: WithRange::new(Some(Ty::Any), value.range),
                header_start: env.olc().offset(value.range.start) + 1,
                body: WithRange::new(body, value.range),
                ..Default::default()
            };
            let keywords = MethodKeywords {
                body: Body::ObjectScript {
                    mode: <cos::CodeMode>::parse("Expression").ok(),
                    block: Some(vec![]),
                    procedure: None,
                },
                is_private: false,
            };
            let name = format!("{}P", member.name.it);
            if let Err(err) = generated.check(&name, &keywords, env, &doc) {
                diagnostics.push(err.into());
            }
        }
        // A missing `Include` (already reported once above) commonly leaves some macro
        // unexpanded in a way that breaks a method body's parse -- don't also raise the
        // resulting generic syntax error, same reasoning as `expand_rtn`'s own fallback.
        if let Some((method, keywords)) = method
            && let Err(err) = method.check(&member.name.it, keywords, env, &doc)
            && !(has_unresolved_include && matches!(err.kind, TypeErrorKind::InvalidSyntax { .. }))
        {
            diagnostics.push(err.into());
        }
        let commands = env.commands.take();
        if let Some((_, keywords)) = method
            && !keywords.is_private
            && member.doc.is_empty()
        {
            diagnostics.extend(undescribed(style, "method", commands, member.name.range));
        }
    }
    // Without one of its include files, no body is known to be what IRIS compiles.
    if has_unresolved_include {
        env.findings.borrow_mut().clear();
    }
    diagnostics
}

// The class whose `Final` declaration of `mem` in `N`'s namespace `cls`'s own changes.
fn final_origin<N: env::Namespace>(
    env: &DocumentEnv,
    cls: &details::ClassDetails,
    mem: &str,
) -> Option<String> {
    let found = env.base.overridden::<N>(&cls.name.it, mem)?;
    found.member.final_.then_some(found.origin)
}

// IRIS refuses a class over a member keyword it can't place (#5559), whatever the member.
fn member_keyword_issue(
    member: &MemberDetails,
    issue: &WithRange<details::KeywordIssue>,
) -> TypeError {
    use MemberKindSpecificDetails::*;
    let kind = match &member.kind {
        MethodOrClassMethod(_) | ClientMethod => "a method",
        Property { .. } => "a property",
        Parameter { .. } => "a parameter",
        Index(_) => "an index",
        Query { .. } => "a query",
        Trigger => "a trigger",
        ForeignKey => "a foreign key",
        XData => "an XData",
        Projection => "a projection",
        Storage => unreachable!("a storage definition's keyword list isn't read"),
    };
    TypeErrorKind::UnrecognizedKeyword {
        kind,
        entry: issue.it.entry.clone(),
    }
    .at(issue.range)
}

fn check_argument_order(
    style: Option<&crate::style::Styles>,
    args: &[WithRange<FormalArg>],
    diagnostics: &mut Vec<bindings::Diagnostic>,
) {
    if style.and_then(|s| s.rules.allow_required_after_optional) != Some(false) {
        return;
    }
    let mut optional = false;
    for arg in args {
        if arg.it.default.is_some() {
            optional = true;
        } else if optional {
            diagnostics.push(
                TypeErrorKind::RequiredAfterOptional {
                    name: arg.it.name.clone(),
                }
                .at(arg.range)
                .into(),
            );
        }
    }
}

// The warning for the name SQL gets, `given` by `keyword` or else `own`, when SQL reserves it.
fn sql_reserved_name(
    what: &str,
    keyword: &str,
    own: &WithRange<String>,
    given: &Option<WithRange<String>>,
) -> Option<bindings::Diagnostic> {
    let (what, name, advice) = match given {
        Some(given) => (keyword, given, String::new()),
        None => (what, own, format!("; set {keyword} to avoid that")),
    };
    let reserved = tygr_objectscript::sql::is_sql_reserved_keyword(&name.it.to_uppercase());
    reserved.then(|| {
        let (what, range, name) = (what.to_string(), name.range, name.it.clone());
        let kind = TypeErrorKind::SqlReservedName { what, name, advice };
        kind.at(range).into()
    })
}

fn check_property_or_parameter_declaration(
    env: &DocumentEnv,
    class_name: &str,
    member: &WithRange<MemberDetails>,
    diagnostics: &mut Vec<bindings::Diagnostic>,
) {
    match &member.kind {
        MemberKindSpecificDetails::Property {
            ty,
            collection,
            initial,
            ..
        } => {
            if let (Some(ty), Some(initial)) = (ty, initial) {
                let value = PowerTy::constant(initial.it.clone());
                env.base
                    .check_pattern(&value, ty, initial.range, Some(&member.name.it));
            }
            // For `list Of X(...)` / `array Of X(...)` the parameters are the element's.
            let element = collection.as_ref().map(|(_, element)| element);
            if let Some(Ty::OREF(cty)) = element.or(ty.as_ref())
                && !cty.params.is_empty()
            {
                let candidates =
                    type_param_sources(env, class_name, Some(&cty.name), collection.is_some());
                // A missing type is reported on its own and says nothing about the parameter.
                if !env.base.class_exists(&cty.name) {
                    return;
                }
                for name in cty.params.keys() {
                    // Spelled like a property keyword, flag or valued (`= 1` fits every value
                    // shape but Cardinality's).
                    let is_property_keyword = cos::PropertyKeyword::parse(name).is_ok()
                        || cos::PropertyKeyword::parse(&format!("{name} = 1")).is_ok();
                    let (found, absent) = declares_param(env, &candidates, name, member.range);
                    if is_property_keyword || (!found && !absent.is_empty()) {
                        // Each absent candidate's own "did you mean".
                        let mut suggestions: Vec<String> = if is_property_keyword {
                            vec![]
                        } else {
                            (absent.iter())
                                .flat_map(|cls| {
                                    let names = env.base.names::<Parameters>(cls);
                                    top_similar(name, names.iter().map(String::as_str), 5)
                                })
                                .collect()
                        };
                        let mut seen = HashSet::new();
                        suggestions.retain(|s| seen.insert(s.clone()));
                        diagnostics.push(
                            TypeError::unrecognized_type_param(
                                name.clone(),
                                cty.name.clone(),
                                is_property_keyword,
                                suggestions,
                                member.range,
                            )
                            .into(),
                        );
                    }
                }
            }
        }
        MemberKindSpecificDetails::MethodOrClassMethod(method) => check_signature_type_params(
            env,
            class_name,
            &method.normal_args,
            method.out.it.as_ref().map(|ty| (ty, method.out.range)),
            diagnostics,
        ),
        MemberKindSpecificDetails::Query {
            normal_args, ty, ..
        } => check_signature_type_params(
            env,
            class_name,
            normal_args,
            ty.as_ref().map(|ty| (ty, member.range)),
            diagnostics,
        ),
        MemberKindSpecificDetails::Parameter(ParameterDetails { default, as_type }) => {
            let name = &member.name.it;
            let mut declared = (env.base.inherited::<Parameters>(class_name, name))
                .map(|found| (found.origin, found.member.ty.as_type));
            let nearest = declared.next();
            // A declaration without a type keeps the nearest one a superclass writes.
            let superclass = (nearest.clone().into_iter().chain(declared))
                .find(|(_, declares)| declares.is_some())
                .or(nearest);
            if let (Some(has), Some((cls, declares))) = (as_type, &superclass)
                && declares.as_ref() != Some(has)
            {
                let declares = match declares {
                    Some(declares) => format!("As {}", declares.print()),
                    None => "without a type".to_string(),
                };
                diagnostics.push(
                    TypeErrorKind::OverrideParameterType {
                        name: name.clone(),
                        has: has.print(),
                        declares,
                        cls: cls.clone(),
                    }
                    .at(member.name.range)
                    .into(),
                );
            }
            // Measured on IRIS 2026.2: a persistent class keeps its data in the global `<value>D`
            // and does not compile when that is no global reference: #5565, or #1010 in the
            // generated code for a subscripted value.
            if name == "DEFAULTGLOBAL"
                && env.base.is_persistent(class_name)
                && let Some(value) = default
                && let Some(Const::String(prefix)) = Const::from_literal(&value.it.print())
                && !prefix.is_empty()
                && <cos::GlobalReference>::parse(&format!("{prefix}D")).is_err()
            {
                let value = value.it.print();
                diagnostics.push(
                    TypeErrorKind::DefaultGlobalName { value }
                        .at(member.range)
                        .into(),
                );
            }
            let expression = matches!(as_type, Some(cos::ParameterType::CosExpression(..)));
            let number = (default.as_ref()).is_some_and(|value| {
                matches!(value.it, ParameterValue::Literal(cos::Literal::Number(..)))
            });
            let as_type = (as_type.as_ref()).or(superclass.as_ref().and_then(|(_, t)| t.as_ref()));
            let fits = (default.as_ref())
                .map(|value| as_type.is_none_or(|as_type| holds(as_type, &value.it)));
            // Measured on IRIS 2026.2: the class compiles with a number, which is no expression
            // in quotes either, and is refused without one (#1054).
            if expression && fits != Some(true) && !number {
                let range = default
                    .as_ref()
                    .map_or(member.name.range, |value| value.range);
                diagnostics.push(
                    TypeErrorKind::ExpressionParameterWithoutValue
                        .at(range)
                        .into(),
                );
            } else if let (Some(as_type), Some(value), Some(false)) = (as_type, default, fits) {
                let source = match &value.it {
                    ParameterValue::Braces(_) => "an expression in braces",
                    ParameterValue::Literal(cos::Literal::String(_)) => "a string",
                    value if is_integer(value) => "an integer",
                    ParameterValue::Literal(_) => "a number that is not an integer",
                };
                diagnostics.push(
                    TypeErrorKind::ParameterValueType {
                        name: name.clone(),
                        meta_type: as_type.print().to_uppercase(),
                        target: types::parameter_ty(as_type),
                        value: value.it.print(),
                        source,
                    }
                    .at(value.range)
                    .into(),
                );
            }
        }
        _ => {}
    }
}

fn check_signature_type_params(
    env: &DocumentEnv,
    class_name: &str,
    args: &[WithRange<FormalArg>],
    out: Option<(&Ty, bindings::Range)>,
    diagnostics: &mut Vec<bindings::Diagnostic>,
) {
    let written = (args.iter())
        .filter_map(|arg| {
            Some((
                arg.it.ty.as_ref()?,
                format!("argument '{}'", arg.it.name),
                arg.range,
            ))
        })
        .chain(out.map(|(ty, range)| (ty, "the return value".to_string(), range)));
    for (ty, of, range) in written {
        let Ty::OREF(cty) = ty else {
            continue;
        };
        if cty.params.is_empty() {
            continue;
        }
        let class = env.base.qualify_class_name(&cty.name, Some(class_name));
        if !env.base.class_exists(&class) {
            continue;
        }
        let candidates = type_param_sources(env, class_name, Some(&class), false);
        for name in cty.params.keys() {
            let (found, absent) = declares_param(env, &candidates, name, range);
            if !found && !absent.is_empty() {
                let names = env.base.names::<Parameters>(&class);
                diagnostics.push(
                    TypeErrorKind::UnrecognizedSignatureTypeParam {
                        name: name.clone(),
                        class: class.clone(),
                        of: of.clone(),
                        hint: Suggestions(top_similar(name, names.iter().map(String::as_str), 5)),
                    }
                    .at(range)
                    .into(),
                );
            }
        }
    }
}

// The classes whose parameters a type written as `type_class(...)` takes: the type's own, its
// property class's (`%Compiler.Type.Collection` for a `list Of`), and those of the containing
// class's `PropertyClass` keyword, inherited.
fn type_param_sources(
    env: &DocumentEnv,
    class_name: &str,
    type_class: Option<&str>,
    collection: bool,
) -> Vec<String> {
    let implicit = if collection {
        Some("%Compiler.Type.Collection")
    } else {
        type_class.and_then(|ty| env.base.property_class(ty))
    };
    (type_class.into_iter().chain(implicit))
        .map(str::to_string)
        .chain(env.base.property_classes(class_name))
        .collect()
}

// Whether a class among `candidates` declares the parameter `name`, and which are known not to; a
// candidate nobody can see says nothing, and the probe is quiet.
fn declares_param<'c>(
    env: &DocumentEnv,
    candidates: &'c [String],
    name: &str,
    range: bindings::Range,
) -> (bool, Vec<&'c str>) {
    env.base.without_diagnostics(|| {
        let (mut found, mut absent) = (false, vec![]);
        for cls in candidates {
            let cty = ClassTy::from(cls.clone());
            if !env.base.class_exists(&cty.name) {
                continue;
            }
            let obj = ClsOrIns::Ins(Ty::OREF(cty));
            match env.base.lookup_mem::<Parameters>(&obj, name, range) {
                Ok(Some(_)) => found = true,
                Ok(None) => absent.push(cls.as_str()),
                Err(_) => {}
            }
        }
        (found, absent)
    })
}

impl From<TypeError> for bindings::Diagnostic {
    fn from(value: TypeError) -> Self {
        bindings::Diagnostic {
            message: value.kind.to_string(),
            range: value.range,
            related_information: value.related_information,
            severity: value.kind.severity(),
            code: value.kind.code().to_string(),
            code_description: value.kind.code_description(),
        }
    }
}

impl<T: CheckExprInner> CheckExprInner for AllowIndirection<T> {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        match self {
            AllowIndirection::Plain(x) => x.to_power_ty(env, flow),
            AllowIndirection::Indirection(indirection) => Ok(indirection.to_power_ty(env, flow)?),
        }
    }
}

impl CheckCommandInner for AllowIndirection<SetArgument> {
    fn inner_check<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<(), QuasiTypeError> {
        match self {
            AllowIndirection::Plain(x) => x.inner_check(env, flow),
            AllowIndirection::Indirection(indirection) => {
                check_indirect_target(indirection, false, env, flow)
            }
        }
    }
}

impl CheckExprInner for cos::Indirection {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        let _ = self.expr.to_ty(env, flow)?;
        for subscript in (self.subscript_indirection.iter()).flat_map(|s| s.items.iter()) {
            let _ = subscript.to_ty(env, flow)?;
        }
        flow.read_write_publics(false)?;
        Ok(Ty::Any.into())
    }
}
