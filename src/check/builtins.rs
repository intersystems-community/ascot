//! Typing rules for ObjectScript's built-in `$`-functions (`$PIECE`, `$LIST*`, `$EXTRACT`,
//! `$BIT*`, `$VECTOR`, `$PROPERTY`, ...): argument counts, which arguments are outputs, and
//! result types.
//!
//! Implements `CheckExprInner` for `cos::FunctionCall` so `mod.rs` treats a `$`-function call
//! like any other expression. Class-library calls (`##class(...)`) are resolved through `env.rs`
//! instead, and `$`-special variables are handled in `mod.rs`; nothing here touches the workspace.

use super::*;

// `$Z` functions IRIS compiles but doesn't document: the object-system internals the kernel's
// own classes call. Noted with a hint and typed as Any, per GOVERNANCE.md.
const UNDOCUMENTED_FUNCTIONS: &[&str] = &[
    "ZOBJEXPORT",
    "ZOBJVAL",
    "ZOBJNEW",
    "ZOBJNEXT",
    "ZOBJOID",
    "ZOBJMOD",
    "ZOBJMODS",
];

// Refuses the first empty one of `function`'s arguments from `first` on, `empty` saying of each
// whether it is.
fn refuse_empty(
    function: &str,
    first: usize,
    empty: impl IntoIterator<Item = bool>,
) -> Result<(), QuasiTypeError> {
    match empty.into_iter().position(|empty| empty) {
        Some(i) => Err(TypeErrorKind::OmittedArgument {
            function: function.to_string(),
            position: first + i,
        }
        .into()),
        None => Ok(()),
    }
}

// IRIS won't name a procedure block's private variable.
// `$NAME`, `$QUERY` and `$ZORDER` refuse a private local; `$ORDER` and `$ZPREVIOUS` one without
// subscripts, as measured.
fn require_public<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    target: &cos::GetTarget,
    function: &str,
    subscripted_too: bool,
) -> Result<(), QuasiTypeError> {
    if let cos::GetTarget::Var(variable) = target {
        require_public_variable(env, flow, variable, function, subscripted_too)?;
    }
    Ok(())
}

fn require_public_variable<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    variable: &Variable,
    function: &str,
    subscripted_too: bool,
) -> Result<(), QuasiTypeError> {
    if let Left(local) = variable.as_local(env, flow)?
        && (subscripted_too || local.subs.is_empty())
        && !flow.is_public(&local.name)?
    {
        return Err(TypeErrorKind::PrivateVariableNotAllowed {
            function: function.to_string(),
            name: local.name,
        }
        .into());
    }
    Ok(())
}

// An argument that may be left empty (`$FN(x,,0)`): the expression inside, if any.
fn opt_arg<'b, M, W, T>(arg: &'b Option<M>) -> Option<&'b Ranged<T>>
where
    M: Deref<Target = W>,
    W: Deref<Target = Option<Ranged<T>>> + 'b,
{
    arg.as_deref().and_then(|w| w.deref().as_ref())
}

fn arg<'b, M, W, T>(arg: &'b Option<M>) -> Option<&'b Ranged<T>>
where
    M: Deref<Target = W>,
    W: Deref<Target = Ranged<T>> + 'b,
{
    arg.as_deref().map(|w| w.deref())
}

// `$ZF(-3)`, `$ZF(-5)` and `$ZF(-6)`: `selectors` name the callout, whose `args` go by value.
fn check_zf_callout<'a, const N: usize>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    selectors: [&cos::More<cos::ArgOf<Expr>>; N],
    args: &[cos::More<cos::ArgOf<Option<cos::MthArg>>>],
) -> Result<PowerTy, QuasiTypeError> {
    refuse_empty("$ZF", N + 2, each_arg(args).map(|arg| arg.is_none()))?;
    if each_arg(args).any(|arg| matches!(**arg, Some(cos::MthArg::ByRef { .. }))) {
        return Err(TypeErrorKind::ByRefArgumentNotAllowed {
            function: "$ZF".into(),
        }
        .into());
    }
    for selector in selectors {
        let _ = selector.to_ty(env, flow)?;
    }
    Ok(check_args_any(env, flow, each_arg(args))?.into())
}

fn each_arg<'b, M, W, T: 'b>(args: &'b [M]) -> impl Iterator<Item = &'b Ranged<T>> + Clone
where
    M: Deref<Target = W>,
    W: Deref<Target = Ranged<T>> + 'b,
{
    args.iter().map(|m| m.deref().deref())
}

impl CheckExprInner for cos::FunctionCall {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        super::report_style(env, self.name(), &self.arg_commas());
        match self {
            FunctionCall::Length {
                args:
                    LengthArgs {
                        expression,
                        delimitor,
                        ..
                    },
                ..
            } => check_read_args(
                env,
                flow,
                [Some(expression.deref()), arg(delimitor)],
                "%Integer",
            ),
            FunctionCall::Simple(call) => check_simple_function(env, flow, call),
            FunctionCall::Generic(_) => unreachable!("never converts"),
            FunctionCall::Unknown(call) => check_unknown_call(env, flow, call),
            FunctionCall::Data {
                args: DataArgs {
                    variable, target, ..
                },
                ..
            } => check_data(env, flow, variable.deref(), arg(target)),
            FunctionCall::Order {
                args:
                    OrderArgs {
                        variable,
                        direction,
                        target,
                        ..
                    },
                ..
            } => check_order(env, flow, variable.deref(), arg(direction), arg(target)),
            FunctionCall::Get {
                args: GetArgs {
                    variable, default, ..
                },
                ..
            } => check_get(env, flow, variable.deref(), arg(default)),
            FunctionCall::DText(dtext) => {
                let offset = match &dtext.arg {
                    DTextArg::Label(AllowIndirection::Plain(label)) => label.offset.as_deref(),
                    DTextArg::Offset(offset, _) => Some(offset.deref()),
                    DTextArg::Label(AllowIndirection::Indirection(_)) => None,
                };
                check_read_args(env, flow, [offset], "%String")
            }
            // Internal storage handle -- opaque, like `$ZUTIL`'s catch-all return.
            FunctionCall::ZObjRef {
                args: ZObjRefArgs { oref, .. },
                ..
            } => {
                let _ = oref.deref().to_ty(env, flow)?;
                Ok(Ty::Any.into())
            }
            FunctionCall::ZStrip {
                args:
                    ZStripArgs {
                        string,
                        action,
                        remchar,
                        keepchar,
                        ..
                    },
                ..
            } => {
                string.deref().to_ty(env, flow)?;
                check_code_arg(env, flow, action, check_zstrip_action, |action, reason| {
                    TypeErrorKind::InvalidZStripAction { action, reason }
                })?;
                for chars in [remchar, keepchar].into_iter().flatten() {
                    chars.check(env, flow)?;
                }
                Ok(Ty::from("%String").into())
            }
            FunctionCall::ZDateTime {
                args: ZDateTimeArgs { value, rest, .. },
                ..
            }
            | FunctionCall::ZDate {
                args: ZDateArgs { value, rest, .. },
                ..
            }
            | FunctionCall::ZTime {
                args: ZTimeArgs { value, rest, .. },
                ..
            } => {
                let _ = value.to_ty(env, flow)?;
                for arg in rest {
                    arg.check(env, flow)?;
                }
                Ok(Ty::from("%String").into())
            }
            FunctionCall::ZFm1 { program, extra, .. } => {
                let ty = check_read_args(env, flow, [arg(program)], "%Integer")?;
                if !extra.is_empty() {
                    check_read_args(env, flow, each_arg(extra).map(Some), "%Integer")?;
                    let given = 2 + extra.len();
                    flow.add_soft_diagnostic(
                        TypeErrorKind::UndocumentedArgument {
                            function: "ZF(-1)".to_string(),
                            documented: 2,
                            given,
                        }
                        .into(),
                    );
                }
                Ok(ty)
            }
            FunctionCall::ZFm2 { program, .. } => {
                check_read_args(env, flow, [arg(program)], "%Integer")
            }
            FunctionCall::ZFm100 {
                flags,
                program,
                args,
                ..
            } => {
                refuse_empty("$ZF", 4, each_arg(args).map(|arg| arg.is_none()))?;
                let _ = flags.to_ty(env, flow)?;
                let _ = program.to_ty(env, flow)?;
                check_args_any(env, flow, each_arg(args))?;
                Ok(Ty::from("%Integer").into())
            }
            FunctionCall::ZFm3 { dll, args, .. } => check_zf_callout(env, flow, [dll], args),
            FunctionCall::ZFm4 {
                n, third, fourth, ..
            } => check_read_args(
                env,
                flow,
                [Some(n.deref().deref()), arg(third), arg(fourth)],
                "%Integer",
            ),
            FunctionCall::ZFm5 {
                dll_id,
                func_id,
                args,
                ..
            } => check_zf_callout(env, flow, [dll_id, func_id], args),
            FunctionCall::ZFm6 {
                dll_index, args, ..
            } => check_zf_callout(env, flow, [dll_index], args),
            FunctionCall::ZU { kw, args } => check_zu_args(env, flow, kw, args),
            FunctionCall::Case {
                args: CaseArgs { target, arms, .. },
                ..
            } => {
                let target = target.deref();
                let mut branches = Vec::new();
                let mut default = None;
                for arm in arms {
                    if default.is_some() {
                        return Err(TypeErrorKind::CaseDefaultNotLast.into());
                    }
                    match arm.deref().deref().deref() {
                        CaseArm::Branch(branch) => branches.push((&branch.e1, &branch.e2)),
                        CaseArm::Default(value) => default = Some(value.deref()),
                    }
                }
                let ty = target.to_ranged_power_ty(env, flow)?;
                ranged_quasi_ty_to_ty(env, flow, &ty, Some(&|| target.print()))?;
                let target = ty.into_inner();
                if branches.is_empty() && default.is_none() {
                    flow.add_soft_diagnostic(TypeErrorKind::CaseWithoutArms.into());
                    return Ok(Ty::Any.into());
                }
                // Every case value is evaluated, whichever arm is taken (measured).
                let mut taken = vec![];
                for (value, then) in branches {
                    let ty = value.to_ranged_power_ty(env, flow)?;
                    ranged_quasi_ty_to_ty(env, flow, &ty, Some(&|| value.print()))?;
                    taken.push((Taken::Equal(&target, ty.into_inner()), then));
                }
                taken.extend(default.map(|then| (Taken::Always, then)));
                let (ty, exhaustive) = check_branches(env, flow, taken)?;
                if !exhaustive {
                    flow.add_soft_diagnostic(TypeErrorKind::CaseWithoutDefault.into());
                }
                Ok(ty.into())
            }
            FunctionCall::Bit(c) => check_bit_call(env, flow, c),
            FunctionCall::BitCount {
                args: BitCountArgs { bits, value, .. },
                ..
            } => {
                check_lenient_arg(env, flow, bits.as_ref())?;
                check_read_args(env, flow, [arg(value)], "%Integer")
            }
            FunctionCall::BitFind {
                args:
                    BitFindArgs {
                        bits,
                        value,
                        position,
                        direction,
                        ..
                    },
                ..
            } => {
                check_lenient_arg(env, flow, bits.as_ref())?;
                check_read_args(
                    env,
                    flow,
                    [Some(value.deref().deref()), arg(position), arg(direction)],
                    "%Integer",
                )
            }
            FunctionCall::BitLogic { expr, length, .. } => {
                let _ = expr.deref().to_ty(env, flow)?;
                check_read_args(env, flow, [arg(length)], "%DataType")
            }
            FunctionCall::Change {
                args:
                    ChangeArgs {
                        string,
                        target,
                        replacement,
                        occurrences,
                        begin,
                        ..
                    },
                ..
            } => check_read_args(
                env,
                flow,
                [
                    Some(string.deref()),
                    Some(target.deref().deref()),
                    Some(replacement.deref().deref()),
                    arg(occurrences),
                    arg(begin),
                ],
                "%String",
            ),
            FunctionCall::Char {
                args: CharArgs { first, rest, .. },
                ..
            }
            | FunctionCall::WChar {
                args: WCharArgs { first, rest, .. },
                ..
            } => check_read_args(
                env,
                flow,
                once(Some(first.deref())).chain(each_arg(rest).map(Some)),
                "%String",
            ),
            FunctionCall::ClassName {
                args: ClassNameArgs { oref, .. },
                ..
            } => check_read_args(env, flow, [oref.wrapped.as_ref()], "%String"),
            FunctionCall::Decimal {
                args: DecimalArgs { num, digits, .. },
                ..
            } => check_read_args(env, flow, [Some(num.deref()), arg(digits)], "%Decimal"),
            FunctionCall::Double {
                args: DoubleArgs { num, .. },
                ..
            } => check_read_args(env, flow, [Some(num.deref())], "%Double"),
            FunctionCall::Extract(c) => {
                let _ = c.string.deref().to_ty(env, flow)?;
                check_extract_positions(env, flow, &c.from, &c.to)
            }
            FunctionCall::FNumber {
                args:
                    FNumberArgs {
                        num,
                        format,
                        decimal,
                        ..
                    },
                ..
            } => {
                let _ = num.deref().to_ty(env, flow)?;
                if let Some(format) = opt_arg(format) {
                    check_code_arg(env, flow, format, check_fnumber_format, |format, reason| {
                        TypeErrorKind::InvalidFNumberFormat { format, reason }
                    })?;
                }
                check_read_args(env, flow, [arg(decimal)], "%String")
            }
            FunctionCall::Increment {
                args: IncrementArgs {
                    counter, amount, ..
                },
                ..
            } => check_increment(env, flow, counter.deref(), arg(amount)),
            FunctionCall::IsObject {
                args: IsObjectArgs { expr, .. },
                ..
            } => check_is_object(env, flow, expr),
            FunctionCall::ListRange(c) => {
                let _ = c.list.deref().to_ty(env, flow)?;
                for pair in std::iter::once(c.first.deref()).chain(c.rest.iter().map(|v| &**v)) {
                    let _ = (&pair.e1).to_ty(env, flow)?;
                    let _ = (&pair.e2).to_ty(env, flow)?;
                }
                Ok(Ty::from("%String").into())
            }
            FunctionCall::ListPlain(c) => check_list_plain_call(env, flow, c),
            FunctionCall::ListBuild(ListBuild {
                args: ListBuildArgs { first, rest, .. },
                ..
            }) => {
                let mut null_free = true;
                for arg in once(first.deref()).chain(each_arg(rest)) {
                    null_free &= match arg.deref() {
                        Some(element) => {
                            check_lenient_arg(env, flow, Ranged::new(arg.start, element, arg.end))?
                        }
                        None => false,
                    };
                }
                Ok(if null_free {
                    PowerTy::NullFreeList
                } else {
                    Ty::from("%List").into()
                })
            }
            FunctionCall::ListData {
                args:
                    ListDataArgs {
                        list,
                        position,
                        var,
                        ..
                    },
                ..
            } => {
                check_read_args(env, flow, [Some(list.deref()), arg(position)], "%Boolean")?;
                check_out_var(env, flow, arg(var), "%String")?;
                Ok(Ty::from("%Boolean").into())
            }
            FunctionCall::ListGet(c) => {
                refuse_empty("$LISTGET", 2, c.position.iter().map(|arg| arg.is_none()))?;
                check_read_args(env, flow, [Some(c.list.deref())], "%String")?;
                check_read_args(env, flow, [opt_arg(&c.position)], "%String")?;
                let default = arg(&c.default).map(|default| default.to_ty(env, flow));
                stored_or(env, "%String", default.unwrap_or(Ok(Ty::from("%String")))?)
            }
            FunctionCall::ListNext {
                args: ListNextArgs {
                    list, ptr, value, ..
                },
                ..
            } => check_listnext(
                env,
                flow,
                list.deref(),
                ptr.deref().deref(),
                value.deref().deref(),
            ),
            FunctionCall::ListUpdate {
                args:
                    ListUpdateArgs {
                        list,
                        position,
                        value,
                        rest,
                        ..
                    },
                ..
            } => {
                let last = rest.last().unwrap_or(value);
                refuse_empty("$LISTUPDATE", 3 + rest.len(), [last.is_none()])?;
                let _ = list.deref().to_ty(env, flow)?;
                let _ = position.deref().deref().to_ty(env, flow)?;
                for v in std::iter::once(value.deref().deref()).chain(each_arg(rest)) {
                    let Some(v) = v.deref() else { continue };
                    check_read_args(env, flow, [v.cond.as_deref(), Some(&v.value)], "%List")?;
                }
                Ok(Ty::from("%List").into())
            }
            FunctionCall::Locate {
                args:
                    LocateArgs {
                        string,
                        regexp,
                        start,
                        end,
                        val,
                        ..
                    },
                ..
            } => {
                check_read_args(
                    env,
                    flow,
                    [
                        Some(string.deref()),
                        Some(regexp.deref().deref()),
                        opt_arg(start),
                    ],
                    "%Integer",
                )?;
                check_out_var(env, flow, opt_arg(end), "%Integer")?;
                check_out_var(env, flow, opt_arg(val), "%String")?;
                Ok(Ty::from("%Integer").into())
            }
            FunctionCall::MV(c) => {
                let _ = c.record.to_ty(env, flow)?;
                check_mv_call(env, flow, &c.rest)
            }
            FunctionCall::Method {
                args:
                    MethodArgs {
                        instance: classname,
                        method,
                        args,
                        ..
                    },
                ..
            }
            | FunctionCall::ClassMethod {
                args:
                    ClassMethodArgs {
                        classname,
                        method,
                        args,
                        ..
                    },
                ..
            } => {
                let class = matches!(self, FunctionCall::ClassMethod { .. });
                match named_member(env, flow, classname, method, class)? {
                    Some((obj, name)) => {
                        let (range, args) = (env.range(method), Some(each_arg(args)));
                        super::defined(super::check_member(obj, name, range, args, env, flow)?)
                    }
                    None => {
                        let ty = check_args_any(env, flow, each_arg(args))?;
                        flow.read_write_publics(false)?;
                        Ok(ty.into())
                    }
                }
            }
            FunctionCall::Name {
                args: NameArgs {
                    variable, integer, ..
                },
                ..
            } => {
                require_public(env, flow, variable.deref(), "$NAME", true)?;
                if let Left(local) = target_as_local(env, flow, variable)? {
                    flow.handle_get(local)?;
                }
                check_read_args(env, flow, [arg(integer)], "%String")
            }
            FunctionCall::Parameter {
                args: ParameterArgs {
                    class, parameter, ..
                },
                ..
            } => {
                let receiver = match class.deref().deref() {
                    Some(base) => {
                        super::parameter_receiver(base, env.range(class.deref()), false, env, flow)?
                    }
                    None => env.this_ty(flow),
                };
                let name = parameter.deref().deref();
                let string = check_read_args(env, flow, [Some(name)], "%String")?;
                match string_literal(name) {
                    Some(id) => {
                        let range = env.range(name);
                        let ty = super::read_parameter::<RunParameters>(env, &receiver, id, range)?;
                        Ok(ty.into())
                    }
                    None => Ok(string),
                }
            }
            FunctionCall::Piece(c) => {
                refuse_empty("$PIECE", 4, c.to.iter().map(|arg| arg.is_none()))?;
                let _ = c.string.deref().to_ty(env, flow)?;
                check_piece_call(env, flow, c)
            }
            FunctionCall::PrefetchOff {
                args: PrefetchOffArgs { first, second, .. },
                ..
            } => {
                for g in first.as_deref().into_iter().chain(arg(second)) {
                    check_global_arg(env, flow, g)?;
                }
                Ok(Ty::from("%String").into())
            }
            FunctionCall::PrefetchOn {
                args: PrefetchOnArgs { gref, gref2, .. },
                ..
            } => {
                for g in std::iter::once(gref.deref()).chain(arg(gref2)) {
                    if let AllowIndirection::Plain(g) = g.deref() {
                        check_global_ref(env, flow, g)?;
                    }
                }
                Ok(Ty::from("%Integer").into())
            }
            FunctionCall::Property(c) => check_property_call(env, flow, c),
            FunctionCall::Query {
                args:
                    QueryArgs {
                        reference,
                        direction,
                        target,
                        ..
                    },
                ..
            } => {
                require_public(env, flow, reference.deref(), "$QUERY", true)?;
                if let Left(mut local) = target_as_local(env, flow, reference)? {
                    local.subs.push(Ty::Any);
                    flow.handle_get(local)?;
                }
                check_read_args(env, flow, [arg(direction)], "%String")?;
                let class = (reference.deref().print().starts_with('^')).then_some("%String");
                check_out_var(env, flow, arg(target), class.unwrap_or("Any"))?;
                Ok(Ty::from("%String").into())
            }
            FunctionCall::Select {
                args: SelectArgs { first, rest, .. },
                ..
            } => {
                let branches = std::iter::once(first.deref())
                    .chain(each_arg(rest))
                    .map(|b| (Taken::If(&b.e1), &b.e2));
                let (ty, exhaustive) = check_branches(env, flow, branches)?;
                if !exhaustive {
                    flow.add_soft_diagnostic(TypeErrorKind::SelectWithoutDefault.into());
                }
                Ok(ty.into())
            }
            FunctionCall::Sequence(c) => check_sequence_call(env, flow, c),
            FunctionCall::SortBegin {
                args: SortBeginArgs { set_global, .. },
                ..
            } => {
                check_global_arg(env, flow, set_global)?;
                Ok(Ty::from("%Integer").into())
            }
            FunctionCall::SortEnd {
                args: SortEndArgs { first, dosort, .. },
                ..
            } => {
                if let Some(Some(g)) = first.as_deref().map(|f| f.deref()) {
                    check_global_arg(env, flow, g)?;
                }
                check_read_args(env, flow, [arg(dosort)], "%Integer")
            }
            FunctionCall::Vector(c) => check_vector_call(env, flow, c),
            FunctionCall::VectorDefined {
                args:
                    VectorDefinedArgs {
                        vector,
                        position,
                        value,
                        ..
                    },
                ..
            } => {
                check_vector_arg(env, flow, vector.as_ref())?;
                check_read_args(env, flow, [Some(position.deref().deref())], "%Boolean")?;
                check_out_var(env, flow, arg(value), "%String")?;
                Ok(Ty::from("%Boolean").into())
            }
            FunctionCall::VectorOp {
                args: VectorOpArgs {
                    op, first, rest, ..
                },
                ..
            } => {
                check_vector_arg(env, flow, first.deref().as_ref())?;
                check_read_args(
                    env,
                    flow,
                    once(Some(op.deref())).chain(each_arg(rest).map(Some)),
                    "%String",
                )
            }
            FunctionCall::WExtract(c) => {
                let _ = c.string.deref().to_ty(env, flow)?;
                check_extract_positions(env, flow, &c.from, &c.to)
            }
            FunctionCall::Xecute {
                args: XecuteArgs { code, params, .. },
                ..
            } => {
                let _ = code.to_ty(env, flow)?;
                let params = each_arg(params).map(|param| (&**param, env.range(param)));
                check_xecute_params(env, flow, params)?;
                flow.read_write_publics(false)?;
                if flow.is_live() {
                    flow.switch_namespace(&Ty::Any.into())?;
                }
                Ok(Ty::Any.into())
            }
            FunctionCall::Compile { args, .. } => check_compile(env, flow, args),
            FunctionCall::ZOrder {
                args: ZOrderArgs { variable, .. },
                ..
            } => {
                require_public(env, flow, variable.deref(), "$ZORDER", true)?;
                let _ = variable.to_maybe_ty(env, flow)?;
                Ok(PowerTy::from("%DataType"))
            }
            FunctionCall::ZP {
                args: ZPArgs { variable, .. },
                ..
            } => {
                if let AllowIndirection::Plain(plain) = variable.deref().deref() {
                    require_public_variable(env, flow, plain, "$ZPREVIOUS", false)?;
                }
                let _ = variable.to_maybe_ty(env, flow)?;
                Ok(PowerTy::from("%DataType"))
            }
            FunctionCall::Next {
                args: NextArgs { variable, .. },
                ..
            } => {
                let _ = variable.to_maybe_ty(env, flow)?;
                Ok(PowerTy::from("%DataType"))
            }
        }
    }
}

// `Set $PIECE(x, ..) = v` (likewise `$EXTRACT`, `$LIST`, `$BIT`, ...) changes part of `x`. IRIS
// evaluates the other arguments first (measured), then reads a defined `x` or takes an undefined
// one as empty: the target is defined from here on, its value no longer known and counted as read.
fn check_set_fun<'a, C>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    base: Option<&Variable>,
    range: bindings::Range,
    c: &C,
    check: impl FnOnce(&CodeEnv<'a>, &mut Flow<'a>, &C) -> Result<PowerTy, QuasiTypeError>,
) -> Result<(), QuasiTypeError> {
    if let Some(variable) = base
        && let Left(local) = variable.as_local(env, flow)?
    {
        check(env, flow, c)?;
        let ty = flow.handle_get(local.clone())?.to_maybe_ty(env);
        if !ty.maybe_undefined() {
            flow.handle_ref(local.clone())?;
        }
        let ty = ty.maybe_defined().filter(|ty| **ty != Ty::EmptyStr);
        let ty = ty.cloned().unwrap_or(Ty::from("%String"));
        flow.handle_set(local.clone(), ty.into(), range)?;
        return flow.read(&local.name);
    }
    check(env, flow, c).map(drop)
}

fn check_set_expr_fun<'a, C>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    name: &Ranged<GetTarget>,
    c: &C,
    check: impl FnOnce(&CodeEnv<'a>, &mut Flow<'a>, &C) -> Result<PowerTy, QuasiTypeError>,
) -> Result<(), QuasiTypeError> {
    let variable = match name.deref() {
        GetTarget::Var(variable) => Some(variable),
        _ => {
            let _ = name.to_ty(env, flow)?;
            None
        }
    };
    check_set_fun(env, flow, variable, env.range(name), c, check)
}

// A variable named alone is read leniently, an undefined one as absent; any other expression
// must have a value. Whether the argument surely has one.
fn check_lenient_arg<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    arg: Ranged<&cos::VarOrExpr>,
) -> Result<bool, QuasiTypeError> {
    match arg.ranged {
        cos::VarOrExpr::Var(var) => {
            let ty = match var.as_local(env, flow)? {
                Left(local) => flow.handle_get(local)?,
                Right(ty) => ty,
            };
            Ok(!ty.to_maybe_ty(env).maybe_undefined())
        }
        cos::VarOrExpr::Expr(expr) => {
            let _ = Ranged::new(arg.start, expr, arg.end).to_ty(env, flow)?;
            Ok(true)
        }
    }
}

// A vector is a variable or a literal; a property is one only when MultiDimensional.
fn check_vector_arg<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    arg: Ranged<&cos::VarOrExpr>,
) -> Result<(), QuasiTypeError> {
    if let cos::VarOrExpr::Expr(expr) = arg.ranged
        && let Some(AtomicExpr::Member { member, args: None }) = expr.as_atomic()
        && let cos::MemberRef::Normal { id } = member.deref().deref()
    {
        super::require_multidimensional(env, flow, id)?;
    }
    check_lenient_arg(env, flow, arg)?;
    Ok(())
}

/// Check a [`SetTargetFun`] -- the settable functions on the left of `SET`.
/// Reuses the same per-function checks as the read positions.
pub(super) fn check_settarget_fun<'a>(
    fun: &cos::SetTargetFun,
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
) -> Result<Option<(String, Ty)>, QuasiTypeError> {
    super::report_style(env, fun.name(), &[]);
    use cos::SetTargetFun::*;
    match fun {
        Piece(c) => check_set_expr_fun(env, flow, &c.name, &c.rest, check_piece_call)?,
        Extract(c) => check_set_expr_fun(env, flow, &c.name, c, |env, flow, c| {
            check_extract_positions(env, flow, &c.from, &c.to)
        })?,
        List(c) => check_set_expr_fun(env, flow, &c.name, c, |env, flow, c| {
            check_read_args(env, flow, [arg(&c.position), arg(&c.end)], "%String")
        })?,
        ListGet(c) => check_set_var_list(env, flow, &c.first, &c.rest, false)?,
        Bit(c) => {
            let variable = match c.name.deref().deref() {
                cos::AllowIndirection::Plain(variable) => Some(variable),
                cos::AllowIndirection::Indirection(_) => None,
            };
            check_set_fun(
                env,
                flow,
                variable,
                env.range(c.name.deref()),
                c,
                |env, flow, c| {
                    c.name.as_local(env, flow)?;
                    check_read_args(env, flow, [Some(c.rest.deref().deref())], "%Integer")
                },
            )?
        }
        Vector(c) => {
            if c.third.is_none() {
                return Err(TypeErrorKind::SetVectorWithoutType.into());
            }
            check_set_expr_fun(env, flow, &c.name, c, |env, flow, c| {
                let positions = [Some(c.position.deref().deref()), arg(&c.third)];
                check_read_args(env, flow, positions, "%String")
            })?;
        }
        WExtract(c) => check_set_expr_fun(env, flow, &c.name, c, |env, flow, c| {
            check_extract_positions(env, flow, &c.from, &c.to)
        })?,
        Property(c) => return check_property_target(env, flow, c),
        Sequence(c) => check_sequence_call(env, flow, c).map(drop)?,
        ListBuild(c) => check_set_var_list(env, flow, &c.first, &c.rest, true)?,
        MV(c) => {
            let _ = c.name.to_ty(env, flow)?;
            check_mv_call(env, flow, &c.rest).map(drop)?
        }
        Undocumented(c) => check_unknown_call(env, flow, c).map(drop)?,
        Simple(c) => {
            env.soft_diagnostic(
                TypeErrorKind::UndocumentedSyntax {
                    what: format!("`${}` as a Set target", c.name.print()),
                }
                .at(env.range(&c.name)),
            );
            let _ = check_simple_function(env, flow, c)?;
        }
    };
    Ok(None)
}

fn check_unknown_call<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    call: &cos::UnknownFunctionCall,
) -> Result<PowerTy, QuasiTypeError> {
    for arg in call.args.items(env) {
        if let Some(cos::FunArg::Normal { expr, .. }) = arg.deref() {
            let _ = expr.to_ty(env, flow)?;
        }
    }
    let name = call.name.print();
    if UNDOCUMENTED_FUNCTIONS
        .iter()
        .any(|f| f.eq_ignore_ascii_case(&name))
    {
        flow.add_soft_diagnostic(TypeErrorKind::UndocumentedFunction { name }.into());
        return Ok(PowerTy::plain(Ty::Any));
    }
    let names = cos::FUNCTION_NAMES.iter().copied().chain(
        cos::SIMPLE_FUNCTIONS
            .iter()
            .flat_map(|f| f.names.iter().copied()),
    );
    let suggestions = crate::check::top_similar(&name, names, 5);
    flow.add_soft_diagnostic(
        TypeErrorKind::UnknownFunction {
            name,
            suggestions: Suggestions(suggestions),
        }
        .into(),
    );
    Ok(PowerTy::plain(Ty::Any))
}

// One variable slot of `SET $LISTBUILD(a,,b)=` / `SET $LISTGET(a,,b)=`, empty for a placeholder.
type SetVarArg = Wrap<MGap, Ranged<Option<GetTarget>>, MGap>;

// `SET $LISTGET(a,,b)=list` assigns each variable, `SET $LISTBUILD` those the list has a value for.
fn check_set_var_list<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    first: &SetVarArg,
    rest: &[Prefix<StringEq!(","), SetVarArg>],
    keeps: bool,
) -> Result<(), QuasiTypeError> {
    for arg in once(first.deref()).chain(each_arg(rest)) {
        let range = env.range(arg);
        match arg.deref() {
            Some(GetTarget::Var(variable)) => {
                if let Left(local) = variable.as_local(env, flow)? {
                    let kept = keeps.then(|| flow.split());
                    flow.handle_set(local, Ty::Any.into(), range)?;
                    if let Some(kept) = kept {
                        flow.merge(kept)?
                    }
                }
            }
            Some(GetTarget::Member { member, args }) => {
                if args.is_none() {
                    super::require_multidimensional(env, flow, member.deref())?;
                }
                let obj = env.this_ty(flow);
                super::check_set_member(env, flow, obj, member.deref(), args.as_ref())?;
            }
            Some(GetTarget::Sub { base, op }) => {
                let obj = base.to_ty(env, flow)?;
                super::check_set_member(env, flow, obj, op.mem.deref(), op.args.as_ref())?;
            }
            Some(GetTarget::Indirection(indirection)) => {
                let _ = indirection.expr.to_ty(env, flow)?;
                flow.invalidate_all()?;
            }
            Some(GetTarget::Fun(_)) | None => {}
        }
    }
    Ok(())
}

fn check_sequence_call<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    c: &SequenceCall,
) -> Result<PowerTy, QuasiTypeError> {
    if let Left(local) = target_as_local(env, flow, &c.gvar)? {
        flow.handle_set(
            local,
            Ty::from("%Integer").into(),
            env.range(&c.gvar.wrapped),
        )?;
    }
    Ok(Ty::from("%Integer").into())
}

fn check_bit_call<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    c: &BitCall,
) -> Result<PowerTy, QuasiTypeError> {
    check_lenient_arg(env, flow, c.bits.as_ref())?;
    check_read_args(env, flow, [Some(c.position.deref().deref())], "%Integer")
}

fn check_piece_call<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    c: &cos::PieceRest,
) -> Result<PowerTy, QuasiTypeError> {
    check_read_args(env, flow, [Some(c.delimiter.deref().deref())], "%String")?;
    check_read_args(env, flow, [arg(&c.from), opt_arg(&c.to)], "%String")
}

fn check_mv_call<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    positions: &[cos::More<cos::ArgOf<cos::MVPosition>>],
) -> Result<PowerTy, QuasiTypeError> {
    let positions = positions.iter().map(|arg| arg.deref().deref());
    let in_positions = positions.flat_map(|p| {
        p.first
            .iter()
            .chain(p.more.iter().filter_map(|m| m.deref().deref().as_ref()))
    });
    for e in in_positions {
        let _ = e.to_ty(env, flow)?;
    }
    flow.add_soft_diagnostic(
        TypeErrorKind::UndocumentedFunction {
            name: "MV".to_string(),
        }
        .into(),
    );
    Ok(PowerTy::plain(Ty::Any))
}

impl CheckExprInner for PositionArg {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        match self {
            PositionArg::Rel { md: Some(md), .. } => Ok(md.e.to_ty(env, flow)?.into()),
            PositionArg::Rel { md: None, .. } => Ok(Ty::Any.into()),
            PositionArg::Abs(e) => Ok(e.to_ty(env, flow)?.into()),
        }
    }
}

// `$EXTRACT` and `$WEXTRACT` after their string.
fn check_extract_positions<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    from: &Option<cos::More<cos::ArgOf<PositionArg>>>,
    to: &Option<cos::More<cos::OptArgOf<PositionArg>>>,
) -> Result<PowerTy, QuasiTypeError> {
    check_read_args(env, flow, [arg(from), opt_arg(to)], "%String")
}

fn check_list_plain_call<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    c: &ListPlainCall,
) -> Result<PowerTy, QuasiTypeError> {
    let list = c.list.deref().to_ranged_power_ty(env, flow)?;
    let _ = ranged_quasi_ty_to_ty(env, flow, &list, Some(&|| c.list.print()))?;
    let element = check_read_args(env, flow, [arg(&c.position), arg(&c.end)], "%String")?;
    // `$LIST(list, position)` raises <NULL VALUE> on a null element: never an undefined value.
    Ok(match (&c.end, &*list) {
        (Some(_), PowerTy::NullFreeList) => PowerTy::NullFreeList,
        (Some(_), _) => Ty::from("%List").into(),
        (None, _) => element,
    })
}

fn check_vector_call<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    c: &VectorCall,
) -> Result<PowerTy, QuasiTypeError> {
    check_vector_arg(env, flow, c.vector.as_ref())?;
    check_read_args(
        env,
        flow,
        [Some(c.position.deref().deref()), arg(&c.third)],
        "%String",
    )
}

/// `$PROPERTY(instance, propertyname, index...)` — the instance is optional
/// (placeholder comma keeps the current object), followed by a property name
/// and any number of multidimensional subscripts.
fn check_property_call<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    c: &PropertyCall,
) -> Result<PowerTy, QuasiTypeError> {
    let member = named_member(env, flow, &c.instance, &c.property, false)?;
    for index in each_arg(&c.indexes) {
        let _ = index.to_ty(env, flow)?;
    }
    Ok(PowerTy::from(match member {
        Some((obj, name)) => {
            let range = env.range(c.property.deref());
            let property = super::read_member(env, &obj, false, name.clone(), range)?;
            if c.indexes.is_empty() {
                env.value_ty(&property)
            } else {
                property.node_ty(name, true)?
            }
        }
        None => Ty::Any,
    }))
}

// `Set $PROPERTY(obj, "name") = v` as `Set obj.name = v`: the property and its declared type.
fn check_property_target<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    c: &PropertyCall,
) -> Result<Option<(String, Ty)>, QuasiTypeError> {
    let member = named_member(env, flow, &c.instance, &c.property, false)?;
    for index in each_arg(&c.indexes) {
        let _ = index.to_ty(env, flow)?;
    }
    let range = env.range(c.property.deref());
    let subscripted = (!c.indexes.is_empty()).then_some(true);
    Ok(match member {
        Some((obj, name)) => super::assigned_member(env, &obj, name.clone(), range, subscripted)?
            .map(|ty| (name, ty)),
        None => None,
    })
}

// The string a string literal spells.
fn string_literal(expr: &Expr) -> Option<String> {
    match Const::from_literal(&expr.print()) {
        Some(Const::String(name)) => Some(name),
        _ => None,
    }
}

// The receiver and member that `$METHOD(obj, "name")`, `$PROPERTY(obj, "name")` or, as `class`
// says, `$CLASSMETHOD("C", "name")` names in string literals, an omitted receiver being the
// current one; `None` for an object whose class is unknown or a data type, which holds any object.
// Measured: `$CLASSMETHOD` takes no object, omitted calls no instance method even from one, and
// finds a class named without a package in `User` alone.
fn named_member<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    receiver: &Ranged<Option<Expr>>,
    name: &Ranged<Expr>,
    class: bool,
) -> Result<Option<(Ty, String)>, QuasiTypeError> {
    let as_class = |name: &str| ClsOrIns::Cls(ClassTy::from(name.to_string()));
    let obj = match (receiver.deref(), class) {
        (Some(expr), true) => {
            expr.to_ty(env, flow)?;
            let cls = string_literal(expr).map(|cls| (**env).qualify_class_name(&cls, None));
            let cls = cls.filter(|cls| flow.resolves(cls));
            let cls = cls.filter(|cls| env.named_class(cls, env.range(receiver)).is_some());
            cls.map(|cls| as_class(&cls))
        }
        (Some(expr), false) => match expr.to_ty(env, flow)? {
            Ty::OREF(obj) if env.is_datatype(obj.name()) == Some(false) => Some(obj),
            _ => None,
        },
        (None, true) => env.this().ok().map(|this| as_class(this.name())),
        (None, false) => env.this().ok(),
    };
    let _ = name.to_ty(env, flow)?;
    Ok(obj
        .zip(string_literal(name))
        .map(|(obj, name)| (Ty::OREF(obj), name)))
}

impl CheckExprInner for cos::BitLogicExpr {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        for atom in self.items.iter() {
            let _ = atom.operand.to_power_ty(env, flow)?;
        }
        Ok(PowerTy::from("%DataType"))
    }
}

impl CheckExprInner for cos::BitLogicOperand {
    fn to_power_ty<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<PowerTy, QuasiTypeError> {
        match self {
            cos::BitLogicOperand::Paren(exp) => exp.to_power_ty(env, flow),
            cos::BitLogicOperand::Property { member, args } => {
                let member = super::check_own_member(member.deref(), args.as_ref(), env, flow)?;
                super::defined(member)
            }
            // An undefined operand is an empty bit string.
            cos::BitLogicOperand::Variable(var) => match var.as_local(env, flow)? {
                Left(local) => flow.handle_get(local),
                Right(ty) => Ok(ty),
            },
            cos::BitLogicOperand::Empty(_) => Ok(PowerTy::from("%DataType")),
        }
    }
}

/// Type-check the (present) arguments of a read-context function and return a
/// fixed result type. Omitted trailing slots are `None` and skipped.
// Table-driven (see `cos::SIMPLE_FUNCTIONS`): every argument is read, then the count is checked
// so an extra argument is named rather than left as a parse error.
fn check_simple_function<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    call: &cos::SimpleFunctionCall,
) -> Result<PowerTy, QuasiTypeError> {
    let function = cos::simple_function(&call.name.print()).expect("validated by the grammar");
    if call.given() > 0 {
        let name = format!("${}", function.names[0].to_uppercase());
        let refused =
            |(i, arg): (_, &Ranged<Option<Expr>>)| arg.is_none() && !function.may_be_empty(i);
        refuse_empty(&name, 1, (0..).zip(&call.args.items).map(refused))?;
    }
    for (i, arg) in call.args.items(env).enumerate() {
        let Some(expr) = arg.deref() else { continue };
        let expr = Ranged::new(arg.start, expr, arg.end);
        // `$ZCONVERT(s, mode, table, handle)`: the handle is state the call writes, and IRIS
        // takes nothing but a plain local there (measured: a subscript, a global or a literal is
        // a compile error).
        if function.names[0] == "ZConvert" && i == 3 {
            if let Some(variable) = expr.as_variable()
                && let Left(local) = variable.as_local(env, flow)?
                && local.subs.is_empty()
            {
                flow.invalidate(local, Ty::from("%String").into())?;
                continue;
            }
            return Err(TypeErrorKind::HandleNotALocal.at(env.range(&expr)).into());
        }
        let _ = expr.to_ty(env, flow)?;
    }
    let given = call.given();
    if given > function.max {
        let name = call.name.print().to_uppercase();
        flow.add_soft_diagnostic(
            TypeErrorKind::UndocumentedArgument {
                function: name,
                documented: function.max,
                given,
            }
            .into(),
        );
    }
    // `$LISTFROMSTRING("a,,b")` makes an empty-string element of the empty piece, not a null one.
    if function.names[0] == "ListFromString" {
        return Ok(PowerTy::NullFreeList);
    }
    Ok(Ty::from(function.ret).into())
}

fn check_read_args<'a, 'b, T: CheckExprInner + Grammar>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    args: impl IntoIterator<Item = Option<&'b Ranged<T>>>,
    ret: &str,
) -> Result<PowerTy, QuasiTypeError> {
    for arg in args.into_iter().flatten() {
        let _ = arg.to_ty(env, flow)?;
    }
    Ok(Ty::from(ret).into())
}

fn check_global_ref<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    g: &cos::GlobalReference,
) -> Result<(), QuasiTypeError> {
    for sub in g.subs.iter().flat_map(|subs| subs.items(env)) {
        let _ = sub.to_ty(env, flow)?;
    }
    Ok(())
}

fn check_global_arg<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    g: &AllowIndirection<cos::GlobalReference>,
) -> Result<(), QuasiTypeError> {
    match g {
        AllowIndirection::Plain(g) => check_global_ref(env, flow, g),
        AllowIndirection::Indirection(indirection) => {
            let _ = indirection.to_ty(env, flow)?;
            Ok(())
        }
    }
}

fn check_out_var<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    var: Option<&Ranged<Variable>>,
    ty: &str,
) -> Result<(), QuasiTypeError> {
    if let Some(var) = var
        && let Left(local) = var.as_local(env, flow)?
    {
        flow.invalidate(local, Ty::from(ty).into())?;
    }
    Ok(())
}

/// `$LISTNEXT(list, ptr, value)` iterates a list. `ptr` is read (IRIS raises `<FUNCTION>` on an
/// undefined or empty pointer), then becomes a defined integer. A false call leaves `value` as it
/// was; a true one defines it, unless the element is null, which kills it.
fn check_listnext<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    list: &Ranged<Expr>,
    ptr: &Ranged<Variable>,
    value: &Ranged<Variable>,
) -> Result<PowerTy, QuasiTypeError> {
    let list_ty = list.to_ranged_power_ty(env, flow)?;
    let _ = ranged_quasi_ty_to_ty(env, flow, &list_ty, Some(&|| list.print()))?;
    let _ = ptr.to_ty(env, flow)?;
    check_out_var(env, flow, Some(ptr), "%Integer")?;
    if let Left(local) = value.as_local(env, flow)? {
        let range = env.range(value);
        if *list_ty == PowerTy::NullFreeList {
            let cases = |old_ty| vec![("0", old_ty)];
            let value = Some(MaybeTy::Plain(Ty::from("%String")));
            return bind_out_var(env, flow, local, range, cases, value);
        }
        flow.handle_get(local.clone())?;
        flow.handle_set(local, MaybeTy::Maybe(Ty::from("%String")).into(), range)?;
    }
    Ok(Ty::from("%Boolean").into())
}

// `local` is set by the call whose value `var` binds: in each of `cases` of that value it is of the
// type given (`old_ty` the type it had), `default` in any other case.
fn bind_out_var<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    local: Local,
    range: bindings::Range,
    cases: impl FnOnce(MaybeTy) -> Vec<(&'static str, MaybeTy)>,
    default: Option<MaybeTy>,
) -> Result<PowerTy, QuasiTypeError> {
    let old_ty = flow.handle_get(local.clone())?.to_maybe_ty(env);
    let var = flow.fresh();
    flow.handle_set(local, PowerTy::case(var, cases(old_ty), default), range)?;
    Ok(PowerTy::bind(var))
}

fn target_as_local<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    target: &Ranged<GetTarget>,
) -> Result<Either<Local, PowerTy>, QuasiTypeError> {
    match target.deref() {
        GetTarget::Var(var) => var.as_local(env, flow),
        other => {
            let _ = other.to_power_ty(env, flow)?;
            Ok(Right(Ty::Any.into()))
        }
    }
}

fn check_increment<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    counter: &Ranged<GetTarget>,
    amount: Option<&Ranged<Expr>>,
) -> Result<PowerTy, QuasiTypeError> {
    check_read_args(env, flow, [amount], "%Integer")?;
    if let Left(local) = target_as_local(env, flow, counter)? {
        // $INCREMENT reads the counter's current value before writing the incremented one.
        flow.handle_get(local.clone())?;
        flow.handle_set(local, Ty::from("%Integer").into(), env.range(counter))?;
    }
    Ok(Ty::from("%Integer").into())
}

impl CheckCommandInner for Option<Expr> {
    fn inner_check<'a>(
        &self,
        env: &CodeEnv<'a>,
        flow: &mut Flow<'a>,
    ) -> Result<(), QuasiTypeError> {
        if let Some(this) = self {
            let _ = this.to_ty(env, flow)?;
        }
        Ok(())
    }
}

pub(super) fn check_args_any<'a, 'b, E: 'b>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    args: impl Iterator<Item = &'b Ranged<Option<cos::MthArg<E>>>>,
) -> Result<Ty, TypeError> {
    for arg in args {
        match arg.deref() {
            Some(cos::MthArg::Expr { expr, .. }) => {
                expr.to_ty(env, flow)?;
            }
            // An unknown callee may set anything through a by-reference argument, subscripts
            // included.
            Some(cos::MthArg::ByRef { target, .. }) => {
                let range = env.range(arg);
                check_dottable(env, target, range);
                let at = |err: QuasiTypeError| err.into_error(|| range);
                let local = target.as_variable().map(|v| v.as_local(env, flow));
                match local.transpose().map_err(at)? {
                    Some(Left(local)) => flow.invalidate(local, Ty::Any.into()).map_err(at)?,
                    _ => check_set_target(target, Ty::Any.into(), range, env, flow).map_err(at)?,
                }
            }
            None => {}
        }
    }
    Ok(Ty::Any)
}

/// Check `$ZUTIL`/`$ZU`: validate every argument and return `Any`, since these
/// legacy utility callouts are variadic and their return types are not modeled.
// Every `$ZUTIL` function is legacy: the replacement list names what to use instead, and a call
// it doesn't cover is undocumented. Both are judged from the leading literal arguments.
fn check_zu_args<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    kw: &Ranged<cos::FnZUtil>,
    args: &FunArgList,
) -> Result<PowerTy, QuasiTypeError> {
    refuse_empty("$ZUTIL", 1, args.items.iter().map(|arg| arg.is_none()))?;
    let literals: Vec<u32> = args
        .items
        .iter()
        .map_while(|arg| match arg.deref() {
            Some(cos::FunArg::Normal { expr, .. }) => expr.print().trim().parse().ok(),
            _ => None,
        })
        .collect();
    // Not for a `$ZU` a macro expanded to, such as the system macros IRIS itself defines over it.
    if let Some(&first) = literals.first()
        && matches!(
            env.fidelity(kw),
            Some(Fidelity::Exact | Fidelity::AtBoundary)
        )
    {
        let kind = match super::zutil::lookup(&literals, args.items.len()) {
            Some(legacy) => {
                let call = legacy.args.iter().map(u32::to_string).collect::<Vec<_>>();
                TypeErrorKind::LegacyZUtil {
                    call: format!("$ZU({})", call.join(",")),
                    replacement: Replacement(legacy.replacement.map(str::to_string)),
                }
            }
            None => TypeErrorKind::UndocumentedZUtil {
                call: format!("$ZU({first})"),
            },
        };
        env.add_soft_error(kind.into(), env.range(kw));
    }
    for (i, arg) in args.items(env).enumerate() {
        let Some(fun_arg) = arg.deref() else { continue };
        match fun_arg {
            cos::FunArg::ColonNormal(ec) => {
                let _ = ec.e1.to_ty(env, flow)?;
                let _ = ec.e2.to_ty(env, flow)?;
            }
            cos::FunArg::ColonDefault(e) => {
                let _ = e.to_ty(env, flow)?;
            }
            cos::FunArg::Normal { expr, .. } => {
                let ty = arg.as_ref().map(|_| expr).to_ranged_power_ty(env, flow)?;
                ranged_quasi_ty_to_ty(env, flow, &ty, Some(&|| expr.print()))?;
                // Measured: `$ZU(5, name)` switches wherever it is evaluated; `$ZU(5)` reads.
                if literals == [5] && (i, args.items.len()) == (1, 2) {
                    flow.switch_namespace(&ty)?;
                }
            }
            cos::FunArg::Star { md, .. } => {
                if let Some(md) = md {
                    let _ = arg.as_ref().map(|_| &md.e).to_ty(env, flow)?;
                }
            }
            cos::FunArg::ByRef { target, .. } => {
                check_dottable(env, target, env.range(arg));
                check_set_target(target, PowerTy::from(Ty::Any), env.range(arg), env, flow)?;
            }
        }
    }
    Ok(Ty::Any.into())
}

fn check_compile<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    CompileArgs {
        source,
        qspec,
        errors,
        object,
        arg5,
        arg6,
        rname,
        ..
    }: &CompileArgs,
) -> Result<PowerTy, QuasiTypeError> {
    // The array is handed over by reference, as `.source` would be; named by indirection, any may be.
    match source.as_local(env, flow)? {
        Left(source) => flow.invalidate(source, Ty::Any.into())?,
        Right(_) => flow.invalidate_all()?,
    }
    let _ = qspec.to_ty(env, flow)?;
    if let Some(ranged) = errors.as_ref().map(Option::as_ref).transpose()
        && let Left(local) = ranged.as_local(env, flow)?
    {
        flow.invalidate(local, Ty::from("%String").into())?;
    }
    if let Some(ranged) = arg(object).and_then(|o| o.as_ref().map(Option::as_ref).transpose()) {
        match ranged.as_local(env, flow)? {
            Left(local) => flow.invalidate(local, Ty::from("%String").into())?,
            Right(_) => flow.invalidate_all()?,
        }
    }
    for arg in [arg5, arg6, rname].into_iter().flatten() {
        arg.check(env, flow)?;
    }
    Ok(Ty::from("%Integer").into())
}

// What takes a branch of `$SELECT` or `$CASE`.
enum Taken<'e> {
    If(&'e Ranged<Expr>),
    Equal(&'e PowerTy, PowerTy),
    Always,
}

// The type of the branches' values, each typed where its branch is taken, its condition true
// and the earlier ones false, as `If` does, so a `$DATA(x)` guards the `x` of its branch; `flow`
// goes on from the branches taken, as the path where none is ends in <SELECT> or
// <ILLEGAL VALUE>. Also whether a condition always holds.
fn check_branches<'a, 'e>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    branches: impl IntoIterator<Item = (Taken<'e>, &'e Ranged<Expr>)>,
) -> Result<(Ty, bool), QuasiTypeError> {
    let mut exhaustive = false;
    let mut ty = None;
    let mut taken = vec![];
    let mut values = None;
    let mut covered = vec![];
    let reached = flow.is_live();
    for (condition, value) in branches {
        // The arms after one that is always taken are not evaluated.
        if reached && !flow.is_live() {
            exhaustive = true;
            break;
        }
        let condition = match condition {
            Taken::If(condition) => {
                let ty = condition.to_ranged_power_ty(env, flow)?;
                // A condition is a read like any other, then what the flow splits on.
                ranged_quasi_ty_to_ty(env, flow, &ty, Some(&|| condition.print()))
                    .map_err(QuasiTypeError::WithRange)?;
                ty.into_inner()
            }
            Taken::Equal(target, this) => {
                values.get_or_insert_with(|| values_of(env, target));
                covered.extend(this.consts().into_iter().flatten().cloned());
                let both = (target.as_const(), this.as_const());
                related(target, TermOp::Eq, &this).unwrap_or_else(|| match both {
                    (Some(x), Some(y)) => PowerTy::constant(x.same_value(y).into()),
                    _ => PowerTy::from("%Boolean"),
                })
            }
            Taken::Always => PowerTy::constant(Const::from(true)),
        };
        if let Some(c) = condition.as_const() {
            exhaustive |= c.truthy();
        }
        let if_false = flow.split_on(condition, false);
        let mut if_true = std::mem::replace(flow, if_false);
        if if_true.is_live() {
            let value = value.to_ty(env, &mut if_true)?;
            ty = Some(match ty {
                Some(x) => env.merge_ty(x, value),
                None => value,
            });
        }
        taken.push(if_true);
    }
    // Every value the target can hold is listed: no path falls through.
    if let Some(Some(values)) = values {
        exhaustive |= values
            .iter()
            .all(|v| covered.iter().any(|c| c.same_value(v)));
    }
    flow.handle_void()?;
    for branch in taken {
        flow.merge(branch)?;
    }
    Ok((ty.unwrap_or(Ty::Any), exhaustive))
}

// The values a `$CASE` target can hold, when known: the constants it is one of, or the domain of
// its declared datatype.
fn values_of(env: &CodeEnv<'_>, target: &PowerTy) -> Option<Vec<Const>> {
    match target.consts() {
        Some(cs) => Some(cs.to_vec()),
        None => env.domain(&target.to_ty(env).ok()?),
    }
}

// A true `$ISOBJECT(x)` / `$ISOBJECT($GET(x))` proves `x` holds an object, hence is defined.
fn check_is_object<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    expr: &Ranged<Expr>,
) -> Result<PowerTy, QuasiTypeError> {
    let ty = check_read_args(env, flow, [Some(expr)], "%Boolean")?;
    if let Some(variable) = expr.as_variable().or_else(|| get_of_variable(expr))
        && let Left(local) = variable.as_local(env, flow)?
        && local.subs.is_empty()
    {
        let old_ty = flow.handle_get(local.clone())?.to_maybe_ty(env);
        // A value already known to be of an object class keeps that (more precise) class.
        let object_ty = match old_ty.maybe_defined() {
            Some(ty @ Ty::OREF(cls)) if env.is_datatype(cls.name()) == Some(false) => ty.clone(),
            _ => Ty::Any,
        };
        let var = flow.fresh();
        let cases = vec![("0", old_ty), ("1", MaybeTy::Plain(object_ty))];
        flow.handle_refine(local, PowerTy::case(var, cases, None))?;
        return Ok(PowerTy::bind(var));
    }
    Ok(ty)
}

fn get_of_variable(expr: &Expr) -> Option<&Variable> {
    if let AtomicExpr::FunctionCall(call) = expr.as_atomic()?
        && let FunctionCall::Get { args, .. } = call.deref()
        && let GetTarget::Var(variable) = args.variable.deref().deref()
    {
        return Some(variable);
    }
    None
}

fn check_get<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    target: &Ranged<GetTarget>,
    default: Option<&Ranged<Expr>>,
) -> Result<PowerTy, QuasiTypeError> {
    let default = if let Some(default) = default {
        default.to_ty(env, flow)?
    } else {
        Ty::from("%String")
    };
    match target.deref() {
        GetTarget::Var(target) => match target.as_local(env, flow)? {
            Left(local) => {
                let ty = flow.handle_get(local)?.to_maybe_ty(env);
                Ok(match ty.maybe_defined() {
                    Some(defined) if ty.maybe_undefined() => env.merge_ty(defined.clone(), default),
                    Some(defined) => defined.clone(),
                    None => default,
                }
                .into())
            }
            Right(ty) => match &target.base {
                AllowMacro::Plain(VariableBase::Public(_) | VariableBase::RowInstance(_)) => Ok(ty),
                AllowMacro::Plain(VariableBase::Instance(_)) if target.subs.is_some() => Ok(ty),
                _ => stored_or(env, "%DataType", default),
            },
        },
        // `Member`/`Indirection`/`Sub` are never flow-tracked locals -- read the plain type.
        target => target.to_power_ty(env, flow),
    }
}

pub(super) fn stored_or(
    env: &CodeEnv<'_>,
    ty: &str,
    default: Ty,
) -> Result<PowerTy, QuasiTypeError> {
    let datatype = default == Ty::EmptyStr
        || matches!(default, Ty::OREF(cls) if env.is_datatype(cls.name()).unwrap_or(true));
    Ok(if datatype { ty.into() } else { Ty::Any.into() })
}

pub(super) fn check_number(number: &Number) -> Result<PowerTy, QuasiTypeError> {
    match number {
        // Too big for a constant is still a number, just not a known one.
        Number::FromDigit(numeric, None, None) => Ok(str::parse(&numeric.print())
            .map_or(PowerTy::from("%DataType"), |n| {
                PowerTy::constant(types::Const::Integer(n))
            })),
        _ => Ok(PowerTy::from("%DataType")),
    }
}

// `power_ty` used somewhere a string is expected (e.g. `$ZSTRIP`'s `action`, which the docs
// describe as "specified as a quoted string"). A constant integer coerces to its canonical
// string form at runtime like any other number-to-string conversion, but a bare number in one
// of these enumerated-string arguments is rarely intentional, so it's worth a warning even
// though it isn't wrong.
fn const_as_string(power_ty: &PowerTy, flow: &Flow<'_>) -> Option<String> {
    let c = power_ty.as_const()?;
    if matches!(c, types::Const::Integer(_)) {
        flow.add_soft_diagnostic(
            TypeErrorKind::NumberImplicitlyConvertedToString {
                value: c.as_string(),
            }
            .into(),
        );
    }
    Some(c.as_string())
}

// An argument with its own little syntax (`$ZSTRIP`'s action, `$FNUMBER`'s format): a constant
// is validated by `check`, and a failure reported through `invalid`.
fn check_code_arg<'a, R>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    code: &Ranged<Expr>,
    check: impl FnOnce(&str) -> Result<(), R>,
    invalid: impl FnOnce(String, R) -> TypeErrorKind,
) -> Result<Ty, QuasiTypeError> {
    flow.with_range(env.range(code), |flow| {
        let ty = code.to_power_ty(env, flow)?;
        if let Some(text) = const_as_string(&ty, flow)
            && let Err(reason) = check(&text)
        {
            return Err(invalid(text, reason).into());
        }
        flow.value(&ty, || code.print())
    })
}

// `$ZSTRIP`'s `action` is an action code (`*`, or a subset of `<`/`>`/`=`) followed by zero or
// more mask codes (`E`/`A`/`P`/`C`/`N`/`L`/`U`/`W`, each optionally negated with a leading `'`,
// with every non-negated one preceding every negated one) -- see
// https://docs.intersystems.com/irislatest/csp/docbook/DocBook.UI.Page.cls?KEY=RCOS_fzstrip
fn check_zstrip_action(action: &str) -> Result<(), &'static str> {
    let rest = if let Some(rest) = action.strip_prefix('*') {
        rest
    } else {
        let mut rest = action;
        let mut seen = std::collections::HashSet::new();
        while let Some(c) = rest.chars().next()
            && matches!(c, '<' | '>' | '=')
            && seen.insert(c)
        {
            rest = &rest[1..];
        }
        rest
    };
    if !rest.is_empty() && rest.len() == action.len() {
        return Err("mask codes must follow an action code (*, <, > or =)");
    }
    let mut has_negated = false;
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        let negated = c == '\'';
        let letter = if negated {
            chars
                .next()
                .ok_or("a Unary Not (') must be followed by a mask code")?
        } else {
            c
        };
        if !"EAPCNLUW".contains(letter.to_ascii_uppercase()) {
            return Err("mask codes must be one of E, A, P, C, N, L, U, W");
        }
        if negated {
            has_negated = true;
        } else if has_negated {
            return Err("mask codes without a Unary Not (') must all precede the ones with one");
        }
    }
    Ok(())
}

// `$FNUMBER`'s `format` is zero or more single-character codes (`+ - , . D E G L N O P T`, the
// letters case-insensitive), usable singly or in any combination -- except for the pairs IRIS
// documents as producing a real `<SYNTAX>`/`<FUNCTION>` error when combined. See
// https://docs.intersystems.com/irislatest/csp/docbook/DocBook.UI.Page.cls?KEY=RCOS_ffnumber
fn check_fnumber_format(format: &str) -> Result<(), String> {
    const INCOMPATIBLE: &[(char, char)] = &[
        ('-', 'p'),
        (',', '.'),
        (',', 'n'),
        ('.', 'o'),
        ('l', 'p'),
        ('l', 't'),
        ('p', 't'),
        ('p', '+'),
        ('e', 'g'),
    ];
    let mut seen = Vec::new();
    for c in format.chars() {
        let code = c.to_ascii_lowercase();
        if !"+-,.deglnopt".contains(code) {
            return Err(format!("'{c}' is not a recognized format code"));
        }
        if let Some(&(a, b)) = INCOMPATIBLE
            .iter()
            .find(|&&(a, b)| (code == a && seen.contains(&b)) || (code == b && seen.contains(&a)))
        {
            return Err(format!(
                "'{}' and '{}' cannot be combined",
                a.to_ascii_uppercase(),
                b.to_ascii_uppercase()
            ));
        }
        seen.push(code);
    }
    Ok(())
}

fn check_data<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    variable: &Ranged<GetTarget>,
    target: Option<&Ranged<Variable>>,
) -> Result<PowerTy, QuasiTypeError> {
    let variable = match target_as_local(env, flow, variable)? {
        Left(local) if local.subs.is_empty() => local,
        // Individual subscripts aren't tracked, so a subscripted local is as opaque as a glvn --
        // though still a read of the variable.
        Left(local) => {
            flow.handle_get(local)?;
            return check_data_opaque(env, flow, target);
        }
        Right(_) => return check_data_opaque(env, flow, target),
    };
    let new_ty = flow.handle_get(variable.clone())?.to_maybe_ty(env);
    if new_ty.maybe_defined().is_none() {
        let (name, subs) = (variable.name.clone(), vec![Ty::Any]);
        flow.handle_get(Local { name, subs })?;
    }
    let subscripts = flow.subscripts(&variable.name)?;
    // `$DATA` is 10 on a path with descendants and no value. Past a line that is not followed,
    // where each of the two is only a maybe, no such path is known.
    let valueless =
        !flow.unseen()? || new_ty.maybe_defined().is_none() || !subscripts.maybe_undefined();
    let var = flow.fresh();
    let mut cases = vec![];
    let nodes = subscripts.maybe_defined().map(|_| ("10", "11", valueless));
    for (undefined, defined, known) in once(("0", "1", true)).chain(nodes) {
        if known && new_ty.maybe_undefined() {
            cases.push((undefined, MaybeTy::Undefined));
        }
        if let Some(ty) = new_ty.maybe_defined() {
            cases.push((defined, MaybeTy::Plain(ty.clone())));
        }
    }
    flow.handle_refine(variable, PowerTy::case(var, cases.clone(), None))?;
    if let Some(target) = target {
        let target_range = env.range(target);
        if let Left(target) = target.as_local(env, flow)? {
            let old_ty = flow.handle_get(target.clone())?.to_maybe_ty(env);
            for (_, ty) in cases.iter_mut().filter(|(_, ty)| *ty == MaybeTy::Undefined) {
                *ty = old_ty.clone();
            }
            let refined = PowerTy::case(var, cases.clone(), None);
            if refined.to_maybe_ty(env).maybe_defined().is_some() {
                flow.handle_set(target, refined, target_range)?;
            }
        }
    }
    Ok(match cases.as_slice() {
        [(value, _)] => PowerTy::constant(types::Const::String(value.to_string())),
        _ => PowerTy::bind(var),
    })
}

// `$DATA` of something nothing is known about: the value is only tied to `target` (when there
// is one) so conditions on it refine the target's definedness.
fn check_data_opaque<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    target: Option<&Ranged<Variable>>,
) -> Result<PowerTy, QuasiTypeError> {
    if let Some(target) = target
        && let Left(local) = target.as_local(env, flow)?
    {
        let cases = |old_ty: MaybeTy| {
            vec![
                ("0", old_ty.clone()),
                ("1", MaybeTy::Plain(Ty::Any)),
                ("10", old_ty),
                ("11", MaybeTy::Plain(Ty::Any)),
            ]
        };
        return bind_out_var(env, flow, local, env.range(target), cases, None);
    }
    Ok(PowerTy::union(
        0.into(),
        vec![1.into(), 10.into(), 11.into()],
    ))
}

fn check_order<'a>(
    env: &CodeEnv<'a>,
    flow: &mut Flow<'a>,
    variable: &Ranged<GetTarget>,
    direction: Option<&Ranged<Expr>>,
    target: Option<&Ranged<Variable>>,
) -> Result<PowerTy, QuasiTypeError> {
    require_public(env, flow, variable.deref(), "$ORDER", false)?;
    let new_ty = variable
        .to_maybe_ty(env, flow)?
        .maybe_defined()
        .cloned()
        .unwrap_or_default();
    check_read_args(env, flow, [direction], "%DataType")?;
    if let Some(target) = target
        && let Left(local) = target.as_local(env, flow)?
    {
        let target_range = env.range(target);
        let cases = |old_ty| vec![("", old_ty)];
        let new_ty = Some(MaybeTy::Plain(new_ty));
        return bind_out_var(env, flow, local, target_range, cases, new_ty);
    }
    Ok(PowerTy::from("%DataType"))
}
