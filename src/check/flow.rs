//! Flow-sensitive state for one code block: which local variables are defined on the current
//! path, with what type, and whether they have been read yet; and the namespace the path is in.
//!
//! `Flow` is forked at `If`/`Else`, loops, `Try`/`Catch` and `Quit`/`Return`, and the branches
//! are merged back with `merge_bindings`. That merge is where "may be undefined", "assigned
//! but never read" and "inconsistent declaration across branches" diagnostics come from. Driven
//! by the command rules in `mod.rs`; produces `types.rs` values; reports through `errors.rs`.

use crate::bindings;
use crate::bindings::Location;
use crate::bindings::RefMode;
use crate::check::env::*;
use crate::check::errors::*;
use crate::check::sql::Hosts;
use crate::check::types::*;
use crate::check::{CheckCommand, unimplemented};
use crate::details::WithRange;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;

// Its `bool` in `Shared::reading_list` is `false` until read, then `true`.
#[derive(PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Written {
    name: String,
    range: bindings::Range,
}

impl Written {
    fn new(name: String, range: bindings::Range) -> Self {
        Self { name, range }
    }
}

// A parameter passed by reference (`ByRef` or `Output`) and how the body used it: read needing
// its incoming value, read tolerating its absence, written (assigned, merged into, killed or
// handed on by reference).
struct RefParam {
    name: String,
    range: bindings::Range,
    mode: RefMode,
    needed: bool,
    read: bool,
    written: bool,
}

// The handler that used it: `handle_ref`, `handle_get`, or any write.
enum RefUse {
    Ref,
    Get,
    Set,
}

struct Shared<'a> {
    env: &'a CodeEnv<'a>,
    // Whether a name this flow has not seen may already hold a value: a free label's publics, or
    // a nested label's privates, set by the block before the label was reached. False for a
    // procedure's own body, which starts with its parameters and public list alone, and for a
    // trap handler that is its procedure block's only label, which starts from the body's state.
    may_exist: bool,
    // `None` is for subroutines and procedures only. It means that the output expectation
    // is unclear until the first return/quit command. Shared (the `Rc`) with the labels that
    // return for this body (see `check_block_body`).
    output: OutputCell,
    ty_var: Cell<u32>,
    reading_list: RefCell<BTreeMap<Written, bool>>,
    // The entries of `reading_list` that are information rather than a warning when never read.
    inherited: RefCell<HashSet<Written>>,
    // In declaration order, for a deterministic diagnostic when more than one qualifies.
    ref_params: RefCell<Vec<RefParam>>,
    // Visible in the signature already, so excluded from `creates` below.
    known_names: HashSet<String>,
    // Every not-`New`'d (`new != Some(true)`) variable written anywhere in the procedure, i.e.
    // one whose value silently leaks into the caller's scope on return.
    creates: RefCell<HashSet<String>>,
    // Every variable written, for a nested label whose block reads them after a `Do` of it.
    // `None` once a line was not followed: any name.
    writes: RefCell<Option<HashSet<String>>>,
    // The inputs each embedded SQL cursor's `OPEN` reads and the `INTO` list its `FETCH` assigns.
    cursors: RefCell<HashMap<String, Hosts>>,
    // Set once an `if` branch's checking failed partway (see `check_branch`): the deferred "never
    // read"/"never assigned" reports can't be trusted after that.
    incomplete: Cell<bool>,
    // Set at a label inside braces, which ascot does not follow: a statement that no path
    // reaches after it ends the body's check.
    label_in_block: Cell<bool>,
}

struct LoopContext {
    range: bindings::Range,
    quits: Vec<WithRange<Bindings>>,
    continues: Vec<Bindings>,
}

impl LoopContext {
    fn new(range: bindings::Range) -> Self {
        Self {
            range,
            quits: vec![],
            continues: vec![],
        }
    }
}

// What a flow's returns are held to, once one establishes it: shared by the labels that return
// for the same caller.
pub(crate) type OutputCell = Rc<RefCell<Option<WithRange<Option<Ty>>>>>;

// What a body did to its variables, for whoever shares them.
pub(crate) struct Effects {
    // The not-`New`'d variables it assigned: what leaks into the caller's scope on return.
    pub(crate) creates: Vec<String>,
    // Every variable it assigned, including the block's privates. `None`: any name.
    pub(crate) writes: Option<HashSet<String>>,
}

// The special variable that armed a trap, and so the one whose reset disarms it.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum TrapVar {
    ZTrap,
    ETrap,
}

impl TrapVar {
    fn name(self) -> &'static str {
        match self {
            TrapVar::ZTrap => "$ZTRAP",
            TrapVar::ETrap => "$ETRAP",
        }
    }
}

// The error traps a flow arms. `active` is where an error on this path goes: a label of this
// body, or (`None`) the handler this flow is, entered with the trap still naming it. `joins` is,
// per handler label, the merge of every state it can be entered from, deposited in the `CodeEnv`
// at the body's end for the label's own check.
#[derive(Clone, Default)]
struct Traps {
    active: Option<(TrapVar, Option<String>)>,
    joins: HashMap<String, Join>,
    // The `Try` blocks this path is in, innermost last: each the merge of every state its `Catch`
    // can be entered from.
    catches: Vec<Bindings>,
}

impl Traps {
    fn merge(
        &mut self,
        them: Traps,
        env: &WorkspaceEnv<'_>,
        undeclared: &Binding,
    ) -> Result<(), QuasiTypeError> {
        if self.active.is_none() {
            self.active = them.active;
        }
        for (label, join) in them.joins {
            self.join(label, join, env, undeclared)?;
        }
        for (mine, theirs) in self.catches.iter_mut().zip(them.catches) {
            mine.merge(Some(theirs), env, undeclared)?;
        }
        Ok(())
    }

    // `join` is one more state `label`'s handler can be entered from.
    fn join(
        &mut self,
        label: String,
        join: Join,
        env: &WorkspaceEnv<'_>,
        undeclared: &Binding,
    ) -> Result<(), QuasiTypeError> {
        match self.joins.get_mut(&label) {
            Some(mine) => mine.bindings.merge(Some(join.bindings), env, undeclared),
            None => {
                self.joins.insert(label, join);
                Ok(())
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Join {
    var: TrapVar,
    bindings: Bindings,
}

// The namespace a path runs in: the one its body was entered in, or one switched to.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum IrisNamespace {
    #[default]
    Entry,
    // Still the one on entry, which a condition on `$NAMESPACE` says has this name.
    EntryNamed(String),
    Named(String),
    Unknown,
}

impl IrisNamespace {
    // The namespace where a path in `self` and one in `that` meet; `None` when they differ.
    fn join(&self, that: &Self) -> Option<Self> {
        use IrisNamespace::*;
        match (self, that) {
            (Unknown, _) | (_, Unknown) => Some(Unknown),
            (EntryNamed(entry), Named(name)) | (Named(name), EntryNamed(entry)) => {
                (entry == name).then(|| Named(name.clone()))
            }
            (Entry | EntryNamed(_), Entry | EntryNamed(_)) if self != that => Some(Entry),
            _ => (self == that).then(|| self.clone()),
        }
    }
}

impl std::fmt::Display for IrisNamespace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IrisNamespace::Entry | IrisNamespace::EntryNamed(_) => write!(f, "the one on entry"),
            IrisNamespace::Named(name) => write!(f, "'{name}'"),
            IrisNamespace::Unknown => write!(f, "an unknown one"),
        }
    }
}

// The life time 'a is for the entire code block (i.e., method body or a stand-alone expression)
pub struct Flow<'a> {
    shared: Rc<Shared<'a>>,
    // `None` once this path has concluded (`Return`, `Quit`, or otherwise) — every operation
    // that ends a path must clear this. Reading past that point is dead code (see `bindings()`).
    bindings: Option<Bindings>,
    loop_context: Option<LoopContext>,
    current_range: bindings::Range,
    traps: Traps,
    // A bare or exclusive `New` was issued: every name created from here on lives in this frame.
    new_all: bool,
    // Past a `ZQuit`: the frames below are gone, so what this path returns is nobody's to check.
    detached: bool,
}

// A local variable name plus its literal subscript keys (checked types, in order, unused today
// beyond their count) — what `get`/`set`/`kill`/`invalidate` address.
#[derive(Clone)]
pub struct Local {
    pub name: String,
    pub subs: Vec<Ty>,
}

impl Local {
    pub fn bare(name: String) -> Local {
        Local { name, subs: vec![] }
    }
}

impl<'a> Flow<'a> {
    pub(crate) fn fresh(&mut self) -> u32 {
        self.shared.ty_var.replace(self.shared.ty_var.get() + 1)
    }

    pub(crate) fn with_range<T>(
        &mut self,
        range: bindings::Range,
        handler: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let range = std::mem::replace(&mut self.current_range, range);
        let out = handler(self);
        self.current_range = range;
        out
    }

    // Falls back to `current_range` for a `QuasiTypeError` that never picked up a more specific
    // one (e.g. it isn't tied to the expression currently being checked). A no-op during a
    // quiet pass (see `WorkspaceEnv::quietly`).
    pub(crate) fn add_soft_diagnostic(&self, err: QuasiTypeError) {
        self.shared.env.add_soft_error(err, self.current_range);
    }

    // `ty` read as a value (`text` is its source): an undefined one is reported softly and read
    // as `Any`, so the rest of the body is still checked.
    pub(crate) fn value(
        &self,
        ty: &PowerTy,
        text: impl FnOnce() -> String,
    ) -> Result<Ty, QuasiTypeError> {
        let maybe = ty.to_maybe_ty(self.shared.env);
        let defined = maybe.maybe_defined().cloned().unwrap_or_default();
        maybe.to_ty().or_else(|err| {
            self.add_soft_diagnostic(err.with_expr_text(text));
            Ok(defined)
        })
    }

    pub(crate) fn mark_label_in_block(&self) {
        self.shared.label_in_block.set(true);
    }

    pub(crate) fn mark_incomplete(&self) {
        self.shared.incomplete.set(true);
    }

    // A statement no path reaches ends the walk of its block, not the check: what follows the
    // block is reached by the block's other ways out. `None` for such a walk.
    pub(crate) fn dead_end<T>(&self, walked: Result<T, TypeError>) -> Result<Option<T>, TypeError> {
        match walked {
            Err(err)
                if matches!(err.kind, TypeErrorKind::Unreachable)
                    && !self.shared.label_in_block.get() =>
            {
                self.shared.env.soft_diagnostic(err);
                self.mark_incomplete();
                Ok(None)
            }
            walked => walked.map(Some),
        }
    }

    // The label `entry`, held to its output (see `LabelEntry::output`), or lines under no label;
    // an error handler starts from `join`, the states it can be entered from (see `Traps`). Its
    // `body` falls through to `next`. Returns what it creates.
    pub(crate) fn with_label(
        env: &'a CodeEnv<'a>,
        range: bindings::Range,
        args: Vec<WithRange<FormalArg>>,
        entry: Option<&LabelEntry>,
        mut join: Option<Join>,
        body: &impl CheckCommand,
        next: Option<&LabelEntry>,
    ) -> Result<Effects, TypeError> {
        let output = entry.map(|entry| entry.output.get_or_init(Default::default).clone());
        let elsewhere = entry.is_some_and(|entry| entry.elsewhere.get());
        // Another label of the block runs under the trap too, and its state is not in `join`.
        if let Some(join) = &mut join
            && !env.only_label()
        {
            join.bindings.widen(env);
        }
        let handler = |flow: &mut Self| {
            if let (true, Some(bindings)) = (elsewhere, &mut flow.bindings) {
                bindings.namespace = IrisNamespace::Unknown;
            }
            let checked = body.check(env, flow);
            env.deposit_traps(flow.take_traps());
            checked?;
            flow.tail_call(next, range)
        };
        let output = output.unwrap_or_default();
        Self::run(env, range, args, None, output, join, handler, false, false)
    }

    pub(crate) fn is_procedure_block(&self) -> bool {
        self.shared.env.in_procedure_block()
    }

    // Whether the procedure block has private variables, every local it uses. A flow that may not
    // know them all (a label `Do`ne or `Goto`ne) can only say yes.
    pub(crate) fn private_variables(&mut self) -> Result<Option<bool>, QuasiTypeError> {
        if !self.shared.env.in_procedure_block() {
            return Ok(None);
        }
        let any = self.bindings()?.bindings.values().any(|b| b.private);
        Ok((any || !self.shared.may_exist).then_some(any))
    }

    // `ZQuit`: the frames below are gone, and this code goes on without them (measured).
    pub(crate) fn detach(&mut self) -> Result<(), QuasiTypeError> {
        self.invalidate_all()?;
        self.detached = true;
        Ok(())
    }

    // `label` returns for this flow, so its returns are held to this flow's.
    pub(crate) fn share_output(&self, label: &OnceCell<OutputCell>) {
        if self.is_live() {
            let _ = label.set(self.shared.output.clone());
        }
    }

    // This path goes on at `label`, whose own check starts in the namespace of entry.
    pub(crate) fn run_into(&self, label: &LabelEntry) {
        if !self.in_entry() {
            label.elsewhere.set(true);
        }
    }

    // Falling off the end of a body is a tail call of the label that follows it: that label
    // returns for this body, and reads what it assigned (so the deferred "never read" reports
    // can't be trusted). With nothing to run into, that's worth a word.
    pub(crate) fn tail_call(
        &mut self,
        next: Option<&LabelEntry>,
        range: bindings::Range,
    ) -> Result<(), TypeError> {
        if self.bindings.is_none() {
            return Ok(());
        }
        match next {
            Some(next) => {
                self.share_output(&next.output);
                self.run_into(next);
                self.mark_incomplete();
            }
            None if self.bindings.as_ref().is_some_and(|it| it.unseen) => {}
            None => self.add_soft_diagnostic(TypeErrorKind::MissingQuit.at(range).into()),
        }
        self.handle_void()
    }

    pub(crate) fn with_procedure(
        env: &'a CodeEnv<'a>,
        range: bindings::Range,
        args: Vec<WithRange<FormalArg>>,
        public_list: ProcedureBlock,
        output: WithRange<Option<Option<Ty>>>,
        handler: impl FnOnce(&mut Self) -> Result<(), TypeError>,
        // Whether the signature can say `Output`: a method's can, a label's can't.
        output_keyword: bool,
    ) -> Result<Vec<String>, TypeError> {
        let output = Rc::new(RefCell::new(
            output.it.map(|it| WithRange::new(it, output.range)),
        ));
        Self::run(
            env,
            range,
            args,
            public_list,
            output,
            None,
            handler,
            true,
            output_keyword,
        )
        .map(|effects| effects.creates)
    }

    // Runs `handler` in a fresh flow for a body with `args`; returns what the body creates.
    #[allow(clippy::too_many_arguments)]
    fn run(
        env: &'a CodeEnv<'a>,
        range: bindings::Range,
        args: Vec<WithRange<FormalArg>>,
        public_list: ProcedureBlock,
        output: OutputCell,
        join: Option<Join>,
        handler: impl FnOnce(&mut Self) -> Result<(), TypeError>,
        auto_return: bool,
        output_keyword: bool,
    ) -> Result<Effects, TypeError> {
        let procedure_block = env.in_procedure_block();
        let may_exist = public_list.is_none() && (join.is_none() || !env.only_label());
        let mut bindings = HashMap::new();
        let mut reading_list = BTreeMap::new();
        let mut ref_params = Vec::new();
        let mut known_names = HashSet::new();
        for WithRange {
            it:
                FormalArg {
                    mode,
                    name,
                    ty,
                    variadic,
                    default,
                    ..
                },
            range,
        } in args
        {
            known_names.insert(name.clone());
            if is_percent_variable(&name) {
                continue;
            }
            // A default spelled as a constant is held to the parameter's PATTERN as an argument is.
            if let (Some(default), Some(ty)) = (&default, &ty)
                && let Some(constant) = Const::from_literal(default)
            {
                env.check_pattern(&PowerTy::constant(constant), ty, range, Some(&name));
            }
            let ty = ty.unwrap_or_default();
            let binding = {
                let (assigned, subscript_assigned, new) = match mode {
                    None => {
                        reading_list.insert(Written::new(name.clone(), range), false);
                        (ty.clone().into(), variadic.then_some(Ty::Any).into(), true)
                    }
                    Some(RefMode::ByRef) => (ty.clone().into(), MaybeTy::Plain(Ty::Any), false),
                    // The caller need not pass a value, so there is none until the body assigns
                    // one.
                    Some(RefMode::Output) => (PowerTy::undefined(), MaybeTy::Plain(Ty::Any), false),
                };
                if let Some(mode) = mode {
                    ref_params.push(RefParam {
                        name: name.clone(),
                        range,
                        mode,
                        needed: false,
                        read: false,
                        written: false,
                    });
                }
                Binding {
                    assigned,
                    subscript_assigned,
                    new,
                    new_at: None,
                    incoming: mode.is_some(),
                    private: procedure_block,
                    declared: Some(WithRange::new(ty, range)),
                    assigned_at: HashSet::from([range]),
                }
            };
            if let Some(previous_definition) = bindings.insert(name.clone(), binding) {
                return Err(TypeError::redeclare_variable(
                    name,
                    range,
                    Location::new(
                        env.uri().to_string(),
                        previous_definition.declared.unwrap().range,
                    ),
                ));
            }
        }
        if let Some(public_list) = public_list {
            for public in public_list {
                known_names.insert(public.it.clone());
                match bindings.get_mut(public.as_str()) {
                    Some(public) => public.private = false,
                    None => {
                        bindings.insert(public.it, Binding::public(public.range));
                    }
                }
            }
        }
        // A handler's trap still names it when it is entered.
        let is_handler = join.is_some();
        let (bindings, traps) = match join {
            Some(Join { var, bindings }) => (
                bindings,
                Traps {
                    active: Some((var, None)),
                    ..Traps::default()
                },
            ),
            None => (
                Bindings {
                    bindings,
                    ..Bindings::default()
                },
                Traps::default(),
            ),
        };
        let mut flow = Self {
            shared: Rc::new(Shared {
                env,
                may_exist,
                output,
                ty_var: Cell::new(0),
                reading_list: RefCell::new(reading_list),
                inherited: RefCell::new(HashSet::new()),
                ref_params: RefCell::new(ref_params),
                known_names,
                creates: RefCell::new(HashSet::new()),
                writes: RefCell::new(Some(HashSet::new())),
                cursors: RefCell::new(HashMap::new()),
                // A handler, or any nested label, may hand what it assigns on to another label or
                // back to its block, so its deferred reports can't be trusted.
                incomplete: Cell::new(is_handler || (may_exist && procedure_block)),
                label_in_block: Cell::new(false),
            }),
            bindings: Some(bindings),
            loop_context: None,
            current_range: range,
            traps,
            new_all: false,
            detached: false,
        };
        handler(&mut flow)?;
        // A loop that was not checked may never be left.
        if flow.bindings.as_ref().is_some_and(|it| !it.unseen) && auto_return {
            flow.handle_return(WithRange::new(None, bindings::Range::point(range.end)))?;
        }
        // Deferred until every split flow has run: still `false` means never read.
        if !flow.shared.incomplete.get() {
            let list = flow.shared.reading_list.borrow();
            for (w, _) in list.iter().filter(|(_, read)| !**read) {
                flow.add_soft_diagnostic(flow.unread(w.name.clone(), w.range).into());
            }
            // The caller reads a by-reference parameter, and need not set an `Output` one, so the
            // body's own use says which mode fits: a `ByRef` written without its incoming value
            // ever being needed is `Output` in all but name, an `Output` read before it is
            // written is `ByRef`; an untouched `ByRef` is unused.
            for param in flow.shared.ref_params.borrow().iter() {
                let (name, range) = (param.name.clone(), param.range);
                let err = match (param.mode, param.needed, param.written, param.read) {
                    (RefMode::ByRef, false, true, _) if output_keyword => {
                        TypeErrorKind::ByRefNeverRead { name }.at(range)
                    }
                    (RefMode::ByRef, false, false, false) => flow.unread(name, range),
                    (RefMode::Output, true, true, _) => {
                        TypeErrorKind::OutputReadFirst { name }.at(range)
                    }
                    _ => continue,
                };
                flow.add_soft_diagnostic(err.into());
            }
            // Likewise deferred: an `Output` parameter never assigned on any path leaves its
            // caller an undefined value.
            if let Some(param) = (flow.shared.ref_params.borrow().iter())
                .find(|param| param.mode == RefMode::Output && !param.written)
            {
                return Err(TypeErrorKind::OutputNeverAssigned {
                    name: param.name.clone(),
                }
                .at(param.range));
            }
        }
        let mut creates: Vec<String> = flow
            .shared
            .creates
            .borrow()
            .iter()
            .filter(|name| !flow.shared.known_names.contains(*name))
            .cloned()
            .collect();
        creates.sort();
        Ok(Effects {
            creates,
            writes: flow.shared.writes.borrow().clone(),
        })
    }

    pub(crate) fn with_loop(
        &mut self,
        range: bindings::Range,
        optional: bool,
        infinite: bool,
        env: &CodeEnv,
        handler: impl Fn(&mut Self) -> Result<Option<Self>, TypeError>,
    ) -> Result<(), QuasiTypeError> {
        self.bindings()?;
        let before = self.split();
        let outer = self.loop_context.replace(LoopContext::new(range));
        // A label inside braces earlier in the body ends the check at a dead statement; not in
        // a loop, whose passes decide what stays unreachable.
        let label = self.shared.label_in_block.replace(false);
        let result = self.run_loop_passes(range, infinite, env, handler);
        self.shared.label_in_block.set(label);
        // Restored even when a pass failed: an enclosing `if` branch may swallow that failure
        // (`check_branch`) and carry on, and a leaked context would then trip its `merge`.
        let quits = std::mem::replace(&mut self.loop_context, outer).map(|context| context.quits);
        let exit = result?;
        self.merge_states(quits.unwrap_or_default())?;
        if let Some(mut exit) = exit {
            // Split inside the loop, its context is the loop's own, and empty at the condition.
            exit.loop_context = (self.loop_context.as_ref()).map(|c| LoopContext::new(c.range));
            self.merge(exit)?;
        }
        if optional {
            self.merge(before)?;
        }
        Ok(())
    }

    fn run_loop_passes(
        &mut self,
        range: bindings::Range,
        infinite: bool,
        env: &CodeEnv,
        handler: impl Fn(&mut Self) -> Result<Option<Self>, TypeError>,
    ) -> Result<Option<Self>, QuasiTypeError> {
        // Each pass is an iteration: the first from the state before the loop, the next from
        // that joined with what the passes before it left at the head, until nothing is new.
        let state = |flow: &Self| {
            let active = flow.traps.active.clone();
            (flow.bindings.clone(), active, flow.new_all, flow.detached)
        };
        let (start, mut heads) = (env.mark(), vec![]);
        loop {
            heads.push(state(self));
            let (mark, incomplete) = (env.mark(), self.shared.incomplete.get());
            let last = handler(self).and_then(|exit| {
                // A `Continue` heads back to the loop head like falling off the end of the body.
                self.merge_continues(range)?;
                let head = heads.last().and_then(|head| head.0.clone());
                let end = std::mem::replace(&mut self.bindings, head);
                self.merge_bindings(end.clone()).with_range(|| range)?;
                // An earlier head counts: two classes that extend each other join to either one.
                let last = heads.contains(&state(self));
                if last {
                    self.bindings = end.filter(|_| !infinite);
                }
                Ok((last, exit))
            });
            let ended = last.as_ref().ok().map(|last| last.0);
            env.end_pass(start[0], mark, heads.len() == 1, ended);
            if let (true, exit) = last? {
                return Ok(exit);
            }
            // What this pass found dead the next may reach; only the last pass's `Quit`s leave.
            self.shared.incomplete.set(incomplete);
            self.loop_context = Some(LoopContext::new(range));
        }
    }

    pub(crate) fn merge_continues(&mut self, range: bindings::Range) -> Result<(), TypeError> {
        let continues = std::mem::take(&mut self.loop_context.as_mut().unwrap().continues);
        self.merge_states(continues.into_iter().map(|b| WithRange::new(b, range)))
    }

    // A `Try`/`Catch` block: an argumentless `Quit` leaves it (to just after the `Catch`), an
    // argumented one is IRIS's compile error (`quit_x_in_control`), and a `Continue` still
    // targets the enclosing loop.
    pub(crate) fn with_block(
        &mut self,
        range: bindings::Range,
        handler: impl FnOnce(&mut Self) -> Result<(), TypeError>,
    ) -> Result<(), QuasiTypeError> {
        let outer = self.loop_context.replace(LoopContext::new(range));
        let result = handler(self);
        let context = std::mem::replace(&mut self.loop_context, outer);
        result?;
        let Some(context) = context else {
            return Ok(());
        };
        self.merge_states(context.quits)?;
        if !context.continues.is_empty() {
            let outer = (self.loop_context.as_mut()).ok_or(TypeErrorKind::ContinueNotInLoop)?;
            outer.continues.extend(context.continues);
        }
        Ok(())
    }

    pub(crate) fn split(&mut self) -> Self {
        Self {
            shared: self.shared.clone(),
            bindings: self.bindings.clone(),
            loop_context: self
                .loop_context
                .as_ref()
                .map(|context| LoopContext::new(context.range)),
            current_range: self.current_range,
            traps: self.traps.clone(),
            new_all: self.new_all,
            detached: self.detached,
        }
    }

    // The condition is always `value`, so one branch is dead: the false one if it's true, else
    // this one.
    fn settle(&mut self, value: bool, report: bool) -> Flow<'a> {
        let mut false_branch = self.split();
        if report {
            self.add_soft_diagnostic(TypeErrorKind::ConditionAlways { value }.into());
        }
        if value {
            false_branch.bindings = None;
        } else {
            self.bindings = None;
        }
        false_branch
    }

    // `report`: raise `condition_always` on a statically true/false condition. Off for a
    // loop's own condition (`while 1 { ... quit }` is an idiom, not a mistake); still on for
    // an `If`.
    pub(crate) fn split_on(&mut self, condition_ty: PowerTy, report: bool) -> Self {
        match &condition_ty {
            PowerTy::Term { target, term } => {
                let mut false_branch = self.split();
                self.refine_on_prop(*target, term);
                false_branch.refine_on_prop(*target, &term.clone().negate());
                false_branch
            }
            // Never in a quiet pass, which is there to see every assignment the code can make.
            ty if let Some([fst, rst @ ..]) = ty.consts()
                && !self.shared.env.is_quiet() =>
            {
                let always = fst.truthy();
                if rst.iter().all(|c| c.truthy() == always) {
                    self.settle(always, report)
                } else {
                    self.split()
                }
            }
            _ => self.split(),
        }
    }

    // `term` holds of the value `target` stands for: of `$NAMESPACE` as last read, it names the
    // namespace this path is in.
    fn refine_on_prop(&mut self, target: u32, term: &Term) {
        let named = term
            .equal_to()
            .map(|name| self.namespace_named(name.as_string()));
        if let Some(bindings) = &mut self.bindings {
            bindings.refine_on_prop(target, term);
            let tested = Some((target, bindings.namespace.clone()));
            if let Some(named) = named.filter(|_| bindings.namespace_tested == tested) {
                use IrisNamespace::*;
                bindings.namespace = match (std::mem::take(&mut bindings.namespace), named) {
                    (switched @ Named(_), _) => switched,
                    (Entry | EntryNamed(_), Named(name)) => EntryNamed(name),
                    (_, named) => named,
                };
            }
        }
    }

    // Each of `states` (a loop's `Quit`s or `Continue`s) joins this path, at its own range.
    fn merge_states(
        &mut self,
        states: impl IntoIterator<Item = WithRange<Bindings>>,
    ) -> Result<(), TypeError> {
        for WithRange { it, range } in states {
            self.merge_bindings(Some(it)).with_range(|| range)?;
        }
        Ok(())
    }

    fn merge_bindings(&mut self, that: Option<Bindings>) -> Result<(), QuasiTypeError> {
        let undeclared = self.undeclared();
        if let (Some(this), Some(that)) = (&self.bindings, &that)
            && this.namespace.join(&that.namespace).is_none()
        {
            let mut joined = [this.namespace.clone(), that.namespace.clone()];
            // One order, so a join reported twice (a loop's head and its exit) reads the same.
            joined.sort();
            let [one, other] = joined;
            self.add_soft_diagnostic(TypeErrorKind::NamespacesJoin { one, other }.into());
        }
        match &mut self.bindings {
            Some(this) => this.merge(that, self.shared.env, &undeclared),
            None => {
                self.bindings = that;
                Ok(())
            }
        }
    }

    pub(crate) fn merge(&mut self, them: Self) -> Result<(), QuasiTypeError> {
        self.merge_bindings(them.bindings)?;
        let undeclared = self.undeclared();
        self.traps.merge(them.traps, self.shared.env, &undeclared)?;
        self.new_all &= them.new_all;
        self.detached |= them.detached;
        match (&mut self.loop_context, them.loop_context) {
            (Some(mine), Some(theirs)) => {
                mine.quits.extend(theirs.quits);
                mine.continues.extend(theirs.continues);
            }
            (None, None) => {}
            (Some(_), None) | (None, Some(_)) => {
                return Err(unimplemented("Internal error: inconsistent loop context"));
            }
        }
        Ok(())
    }

    pub(crate) fn handle_continue(&mut self) -> Result<(), QuasiTypeError> {
        self.bindings()?;
        let context = (self.loop_context.as_mut()).ok_or(TypeErrorKind::ContinueNotInLoop)?;
        context.continues.push(self.bindings.take().unwrap());
        Ok(())
    }

    pub(crate) fn handle_quit(
        &mut self,
        val: WithRange<Option<PowerTy>>,
    ) -> Result<(), QuasiTypeError> {
        self.bindings()?;
        let WithRange { it, range } = val;
        match (&mut self.loop_context, it) {
            // Not inside any loop: a quit is just a return.
            (None, it) => Ok(self.handle_return(WithRange::new(it, range))?),
            // A quit with a value only makes sense as a procedure-level return, not as a
            // loop's exit.
            (Some(context), Some(actual)) => Err(QuasiTypeError::quit_x_in_control(
                actual.to_ty(self.shared.env).unwrap_or_default(),
                Location::new(self.shared.env.uri().to_string(), context.range),
            )),
            // Breaking a loop hands control to whatever follows it, still within this same
            // procedure — our caller hasn't seen anything yet.
            (Some(context), None) => {
                let bindings = self.bindings.take().unwrap();
                context.quits.push(WithRange::new(bindings, range));
                Ok(())
            }
        }
    }

    pub(crate) fn handle_return(
        &mut self,
        val: WithRange<Option<PowerTy>>,
    ) -> Result<(), TypeError> {
        let WithRange { it, range } = val;
        self.read_olds().map_err(|err| err.into_error(|| range))?;
        if self.detached {
            self.bindings = None;
            return Ok(());
        }
        self.leave_frame(range);
        // A lazily-established kind uses `%Any`: we only need every branch to agree on
        // *whether* a value comes back, not on one exact type.
        let established = (self.shared.output.borrow_mut())
            .get_or_insert_with(|| WithRange::new(it.as_ref().map(|_| Ty::Any), range))
            .clone();
        let checked = match (&established.it, it) {
            (Some(wanted), Some(actual)) => {
                self.shared.env.check_value(&actual, wanted, range, None);
                Ok(())
            }
            (Some(wanted), None) => Err(QuasiTypeError::return_nothing_for_x(
                wanted.clone(),
                Location::new(self.shared.env.uri().to_string(), established.range),
            )),
            (None, actual) => {
                if let Some(actual) = actual {
                    self.add_soft_diagnostic(QuasiTypeError::return_x_for_nothing(
                        actual.to_ty(self.shared.env).unwrap_or_default(),
                        Location::new(self.shared.env.uri().to_string(), established.range),
                    ));
                }
                Ok(())
            }
        };
        // Right or wrong, the value leaves: the path ends before the failure is raised, so the
        // rest of the body is checked as what follows a return, not as its continuation.
        self.bindings = None;
        checked.map_err(|err| err.into_error(|| range))
    }

    // The frame ends at `range`, by a return or an error that nothing in the body catches. Measured:
    // either way the caller goes on in the namespace of this moment unless `New $NAMESPACE` ran.
    fn leave_frame(&self, range: bindings::Range) {
        let leaves = |it: &Bindings| it.restored.as_ref().unwrap_or(&it.namespace).clone();
        if let Some(IrisNamespace::Named(namespace)) = self.bindings.as_ref().map(leaves) {
            let kind = TypeErrorKind::ReturnsElsewhere { namespace };
            self.add_soft_diagnostic(kind.at(range).into());
        }
    }

    // Whether a path still runs here: a `Quit`, `Return` or `Throw` on every way in ends it.
    pub(crate) fn is_live(&self) -> bool {
        self.bindings.is_some()
    }

    // `Throw`, `Halt`, a `Goto` out of the body: this path is done, with none of
    // `handle_quit`/`handle_return`'s output-type/loop-context bookkeeping.
    pub(crate) fn handle_void(&mut self) -> Result<(), TypeError> {
        self.bindings = None;
        Ok(())
    }

    // An error raised on purpose: from inside the handler the trap still names, it comes right
    // back, unless a `Try` around it catches it first.
    pub(crate) fn raise(&mut self, in_try: bool) -> Result<(), QuasiTypeError> {
        if let Some((var, None)) = self.traps.active
            && !in_try
        {
            self.add_soft_diagnostic(TypeErrorKind::TrapReenters { var: var.name() }.into());
        }
        if !in_try && !matches!(self.traps.active, Some((_, Some(_)))) {
            self.leave_frame(self.current_range);
        }
        Ok(self.handle_void()?)
    }

    // `var` now names `label`, a handler of this body. A trap can fire anywhere from here on, so
    // this state and each one after it (`step_traps`) join into what the handler is checked from;
    // it may also read what this body assigns, so the deferred reports can't be trusted.
    pub(crate) fn arm_trap(&mut self, var: TrapVar, label: String) -> Result<(), QuasiTypeError> {
        let bindings = self.bindings()?.clone();
        let undeclared = self.undeclared();
        self.mark_incomplete();
        self.traps.active = Some((var, Some(label.clone())));
        let join = Join { var, bindings };
        self.traps.join(label, join, self.shared.env, &undeclared)
    }

    // `var` is cleared or unknown. `$ZTRAP` takes precedence, so clearing `$ETRAP` under it
    // changes nothing.
    pub(crate) fn disarm_trap(&mut self, var: TrapVar) {
        if matches!(self.traps.active, Some((active, _)) if active == var) {
            self.traps.active = None;
        }
    }

    // A `Try` block starts: an error anywhere in it enters its `Catch`, so this state and each one
    // after it (`step_traps`) join into what the catch block is checked from.
    pub(crate) fn enter_try(&mut self) -> Result<(), QuasiTypeError> {
        let bindings = self.bindings()?.clone();
        self.traps.catches.push(bindings);
        Ok(())
    }

    // The `Try` block ended: the flow its `Catch` block is checked from.
    pub(crate) fn leave_try(&mut self) -> Flow<'a> {
        let caught = self.traps.catches.pop();
        let mut catch = self.split();
        catch.bindings = caught;
        catch
    }

    pub(crate) fn step_traps(&mut self) -> Result<(), QuasiTypeError> {
        let undeclared = self.undeclared();
        for join in &mut self.traps.catches {
            join.merge(self.bindings.clone(), self.shared.env, &undeclared)?;
        }
        let Some((_, Some(label))) = &self.traps.active else {
            return Ok(());
        };
        let Some(join) = self.traps.joins.get_mut(label) else {
            return Ok(());
        };
        join.bindings
            .merge(self.bindings.clone(), self.shared.env, &undeclared)
    }

    // The handlers this body armed, each with its join, for `CodeEnv::deposit_traps`.
    pub(crate) fn take_traps(&mut self) -> HashMap<String, Join> {
        std::mem::take(&mut self.traps.joins)
    }

    fn bindings(&mut self) -> Result<&mut Bindings, QuasiTypeError> {
        self.bindings
            .as_mut()
            .ok_or_else(|| TypeErrorKind::Unreachable.into())
    }

    fn lookup(&mut self, name: String) -> Result<&mut Binding, QuasiTypeError> {
        let undeclared = self.undeclared();
        let bindings = self.bindings()?;
        let unbound = bindings.unbound(&undeclared);
        Ok(bindings.bindings.entry(name).or_insert(unbound))
    }

    // The binding of a name this flow has not seen: private in a procedure block, public outside
    // one; holding a value it may already have (see `Shared::may_exist`), unless a bare `New` has
    // made this frame the home of every public name from here on.
    fn undeclared(&self) -> Binding {
        let private = self.shared.env.in_procedure_block();
        Binding::undeclared(
            private,
            self.shared.may_exist && (private || !self.new_all),
            private || self.new_all,
        )
    }

    // Made public by embedded SQL; unlike a `PublicList` entry, holding no value on entry.
    pub(crate) fn make_public(
        &mut self,
        names: impl IntoIterator<Item = String>,
    ) -> Result<(), QuasiTypeError> {
        for name in names {
            self.lookup(name)?.private = false;
        }
        Ok(())
    }

    // Unconditionally (re-)declares `name`, overwriting any existing binding — must be able to
    // re-scope an existing parameter or public variable, not just a fresh name. `New` carries no
    // type, so there's nothing to take but the range.
    pub(crate) fn handle_new(
        &mut self,
        name: String,
        range: bindings::Range,
    ) -> Result<(), QuasiTypeError> {
        if is_percent_variable(&name) {
            return Ok(());
        }
        // IRIS refuses to `New` a private variable of a procedure block (#1038), parameters
        // included, in every frame of the block; only a public one may be.
        if self.lookup(name.clone())?.private {
            self.add_soft_diagnostic(TypeErrorKind::NewInProcedureBlock { name }.at(range).into());
            return Ok(());
        }
        let uri = self.shared.env.uri().to_string();
        let binding = self.lookup(name.clone())?;
        let previous = binding.new_at;
        binding.new = true;
        binding.new_at = Some(range);
        binding.kill();
        if let Some(previous) = previous {
            self.add_soft_diagnostic(
                TypeError::redundant_new(name, range, Location::new(uri, previous)).into(),
            );
        }
        Ok(())
    }

    // The bare and exclusive forms `New` every public not kept, undefined from here, and make this
    // frame the home of every name created later. A procedure block's privates are untouched, and
    // naming one is the error `New` of it gives (#1038).
    pub(crate) fn handle_new_except(
        &mut self,
        keep: &[String],
        range: bindings::Range,
    ) -> Result<(), QuasiTypeError> {
        for name in keep {
            if !is_percent_variable(name) && self.lookup(name.clone())?.private {
                self.add_soft_diagnostic(
                    TypeErrorKind::NewInProcedureBlock { name: name.clone() }
                        .at(range)
                        .into(),
                );
            }
        }
        for name in self.other_names(keep)? {
            let binding = self.lookup(name)?;
            if binding.private {
                continue;
            }
            binding.new = true;
            binding.new_at = Some(range);
            binding.kill();
        }
        self.new_all = true;
        Ok(())
    }

    // The namespace `name`: where the body was entered when that is the environment's own.
    // Measured: IRIS upper-cases the name.
    fn namespace_named(&self, name: String) -> IrisNamespace {
        let name = name.to_uppercase();
        let iris = self.shared.env.workspace.iris.as_ref();
        let entry = iris.and_then(|iris| iris.default_namespace());
        if entry.is_some_and(|entry| entry.to_uppercase() == name) {
            IrisNamespace::Entry
        } else {
            IrisNamespace::Named(name)
        }
    }

    // A switch to the namespace `name`. Measured: an empty one switches nowhere.
    pub(crate) fn switch_namespace(&mut self, name: &PowerTy) -> Result<(), QuasiTypeError> {
        let namespace = match (name, name.as_const().map(Const::as_string)) {
            (PowerTy::Namespace(saved), _) => saved.clone(),
            (_, Some(name)) if name.is_empty() => return Ok(()),
            (_, Some(name)) => self.namespace_named(name),
            (_, None) => IrisNamespace::Unknown,
        };
        self.bindings()?.namespace = namespace;
        Ok(())
    }

    // `$NAMESPACE` read: the name of the namespace this path is in.
    pub(crate) fn read_namespace(&self) -> PowerTy {
        match &self.bindings {
            Some(bindings) => PowerTy::Namespace(bindings.namespace.clone()),
            None => Ty::Any.into(),
        }
    }

    // A namespace's name as an operand of a comparison: a variable that a condition on it
    // refines that namespace by.
    pub(crate) fn tested(&mut self, operand: &PowerTy) -> Option<PowerTy> {
        let PowerTy::Namespace(namespace) = operand else {
            return None;
        };
        let var = self.fresh();
        self.bindings.as_mut()?.namespace_tested = Some((var, namespace.clone()));
        Some(PowerTy::bind(var))
    }

    // `New $NAMESPACE`. Measured: the exit of the frame restores the namespace of this moment,
    // not of a later `New $NAMESPACE` in the frame; a bare `New` restores nothing.
    pub(crate) fn restore_namespace(&mut self) -> Result<(), QuasiTypeError> {
        let bindings = self.bindings()?;
        let namespace = bindings.namespace.clone();
        bindings.restored.get_or_insert(namespace);
        Ok(())
    }

    // Whether this path is in the namespace the body was entered in, the environment's.
    pub(crate) fn in_entry(&self) -> bool {
        use IrisNamespace::*;
        let entry = |bindings: &Bindings| matches!(bindings.namespace, Entry | EntryNamed(_));
        self.bindings.as_ref().is_none_or(entry)
    }

    // Whether `name`, a class or routine named in code, is the environment's: a `%` one is in
    // every namespace (measured), another only where the body was entered.
    pub(crate) fn resolves(&self, name: &str) -> bool {
        name.starts_with('%') || self.in_entry()
    }

    pub(crate) fn invalidate_all(&mut self) -> Result<(), QuasiTypeError> {
        for name in self.other_names(&[])? {
            self.invalidate(Local::bare(name), Ty::Any.into())?;
        }
        self.new_all = false;
        Ok(())
    }

    // What a command leaves behind whose target is named at run time: any name may hold any
    // value. One that might be undefined still might, as might every public one where the
    // command `kills`. Measured: such a name reaches no private variable of a procedure block.
    pub(crate) fn forget_values(&mut self, kills: bool) -> Result<(), QuasiTypeError> {
        let (env, range) = (self.shared.env, self.current_range);
        for name in self.other_names(&[])? {
            let binding = self.lookup(name.clone())?;
            let public = !binding.private;
            let killed = kills && public;
            let maybe = killed || binding.assigned.to_maybe_ty(env).maybe_undefined();
            let any = if maybe {
                MaybeTy::Maybe(Ty::Any)
            } else {
                MaybeTy::Plain(Ty::Any)
            };
            binding.assign(env, &name, any.into(), range);
            binding.subscript_assigned = if killed {
                MaybeTy::Maybe(Ty::Any)
            } else {
                MaybeTy::Plain(Ty::Any)
            };
            // Measured: the name may mention a public variable, `Set @"arr(a)"=1` reads `a`.
            if public {
                self.note_ref_param(&name, RefUse::Get)?;
                self.read(&name)?;
            }
        }
        self.new_all = false;
        Ok(())
    }

    // What a line that is not followed leaves behind: any name may hold any value, every earlier
    // write may have been read, and the body may have ended.
    pub(crate) fn forget_all(&mut self) -> Result<(), QuasiTypeError> {
        self.invalidate_all()?;
        self.bindings()?.unseen = true;
        self.shared.writes.take();
        self.mark_incomplete();
        Ok(())
    }

    pub(crate) fn handle_kill_except(&mut self, keep: &[String]) -> Result<(), QuasiTypeError> {
        for name in self.other_names(keep)? {
            self.handle_kill(Local::bare(name))?;
        }
        Ok(())
    }

    fn other_names(&mut self, keep: &[String]) -> Result<Vec<String>, QuasiTypeError> {
        Ok(self
            .bindings()?
            .names_where(|name, _| !keep.contains(name) && !is_percent_variable(name)))
    }

    pub(crate) fn has_binding(&mut self, name: &str) -> Result<bool, QuasiTypeError> {
        Ok(self.bindings()?.bindings.contains_key(name))
    }

    pub(crate) fn range(&self) -> bindings::Range {
        self.current_range
    }

    // #Dim attaches a compile-time type annotation; unlike `New` it doesn't affect scope or
    // runtime value — an overlay on whatever binding already exists, defaulting to an ordinary
    // local if there wasn't one.
    pub(crate) fn handle_dim(
        &mut self,
        name: String,
        ty: WithRange<Ty>,
    ) -> Result<(), QuasiTypeError> {
        let binding = self.lookup(name)?;
        if !binding.private && binding.assigned == Ty::Any.into() {
            binding.assigned = ty.it.clone().into();
        }
        binding.declared = Some(ty);
        Ok(())
    }

    // An assignment at `range` that is information rather than a warning when never read.
    pub(crate) fn note_inherited(&self, name: String, range: bindings::Range) {
        self.shared
            .inherited
            .borrow_mut()
            .insert(Written::new(name, range));
    }

    fn unread(&self, name: String, range: bindings::Range) -> TypeError {
        let inherited = self.shared.inherited.borrow();
        if inherited.contains(&Written::new(name.clone(), range)) {
            TypeErrorKind::UnreadRequired { name }.at(range)
        } else {
            TypeErrorKind::UnreadAssignment { name }.at(range)
        }
    }

    pub(crate) fn handle_set(
        &mut self,
        local: Local,
        mut ty: PowerTy,
        range: bindings::Range,
    ) -> Result<(), QuasiTypeError> {
        let Local { name, subs } = local;
        self.note_ref_param(&name, RefUse::Set)?;
        let env = self.shared.env;
        if ty.to_maybe_ty(env).maybe_defined().is_none() {
            self.add_soft_diagnostic(QuasiTypeError::undefined());
            ty = PowerTy::plain(Ty::Any);
        }
        let binding = self.lookup(name.clone())?;
        let new = binding.new;
        if subs.is_empty() {
            binding.assign(env, &name, ty, range);
            binding.assigned_at = HashSet::from([range]);
            binding.incoming = false;
            // `or_insert`, not a blind `insert`: the only way this exact (name, range) pair is
            // set twice is a loop body walked once per pass — if an earlier pass's write was
            // already marked read, that must survive a later pass re-executing the same `Set`.
            self.shared
                .reading_list
                .borrow_mut()
                .entry(Written::new(name.clone(), range))
                .or_insert(false);
        } else {
            binding.subscript_assigned = MaybeTy::Plain(Ty::Any);
        }
        self.note_write(&name, new);
        Ok(())
    }

    fn note_write(&self, name: &str, new: bool) {
        if let Some(writes) = &mut *self.shared.writes.borrow_mut() {
            writes.insert(name.to_string());
        }
        if !new {
            self.shared.creates.borrow_mut().insert(name.to_string());
        }
    }

    // Narrows what is known about `local` without counting as a write (`$DATA`-style probes
    // only observe definedness, so they must not show up as assignments).
    pub(crate) fn handle_refine(
        &mut self,
        Local { name, subs }: Local,
        ty: PowerTy,
    ) -> Result<(), QuasiTypeError> {
        if subs.is_empty() {
            self.lookup(name.clone())?.assigned = ty;
        }
        Ok(())
    }

    // MERGE always writes opaquely into the target's subtree, regardless of its own literal
    // subscript depth — unlike `handle_set`, which only takes the subtree branch when the
    // reference itself was subscripted. The node comes along only if the source has one.
    pub(crate) fn handle_merge(
        &mut self,
        local: Local,
        source: PowerTy,
        range: bindings::Range,
    ) -> Result<(), QuasiTypeError> {
        self.note_ref_param(&local.name, RefUse::Set)?;
        let env = self.shared.env;
        let node = match source.to_maybe_ty(env) {
            MaybeTy::Undefined => None,
            MaybeTy::Plain(_) => Some(source),
            MaybeTy::Maybe(ty) => {
                Some(env.merge_power_ty(self.handle_get(local.clone())?, ty.into()))
            }
        };
        if let Some(node) = node {
            self.handle_set(local.clone(), node, range)?;
        }
        let binding = self.lookup(local.name.clone())?;
        binding.subscript_assigned = MaybeTy::Plain(Ty::Any);
        let is_new = binding.new;
        if !is_new {
            self.shared.creates.borrow_mut().insert(local.name);
        }
        Ok(())
    }

    // A callee may have mutated this variable on our behalf — not a real assignment in the
    // caller's source, so it doesn't need a fresh read to avoid the "unread" lint. Still counts
    // as consuming whatever was pending, and marks the subscript as assigned since every call
    // site wants both. A subscripted `local` is a node: the variable itself keeps what it held
    // (measured: after `$LISTDATA(l, 1, x(1))`, `$DATA(x)` is 10).
    pub(crate) fn invalidate(&mut self, local: Local, ty: PowerTy) -> Result<(), QuasiTypeError> {
        self.invalidate_used(local, ty, RefUse::Ref)
    }

    // The same for a callee's `Output` parameter, which disclaims the prior value: no read of
    // what came in, so handing on one of our own `Output` params is not A7781.
    pub(crate) fn invalidate_output(
        &mut self,
        local: Local,
        ty: PowerTy,
    ) -> Result<(), QuasiTypeError> {
        self.invalidate_used(local, ty, RefUse::Get)
    }

    fn invalidate_used(
        &mut self,
        local: Local,
        ty: PowerTy,
        used: RefUse,
    ) -> Result<(), QuasiTypeError> {
        self.note_ref_param(&local.name, used)?;
        self.note_ref_param(&local.name, RefUse::Set)?;
        self.read(&local.name)?;
        let (env, range) = (self.shared.env, self.current_range);
        let binding = self.lookup(local.name.clone())?;
        if local.subs.is_empty() {
            binding.assign(env, &local.name, ty, range);
        }
        binding.subscript_assigned = MaybeTy::Plain(Ty::Any);
        let new = binding.new;
        // Delegating one of our own `Output` params to a callee (`Do Other(.x)`) counts as
        // assigning it — the callee is trusted to write it, same as any other by-ref/output arg.
        self.note_write(&local.name, new);
        Ok(())
    }

    // Killing the whole variable wipes it entirely, including subscript knowledge. Killing a
    // specific path only removes that path — since individual subscripts aren't tracked, the
    // scalar and other subscripts might still exist, so both are left untouched.
    pub(crate) fn handle_kill(&mut self, local: Local) -> Result<(), QuasiTypeError> {
        self.note_ref_param(&local.name, RefUse::Set)?;
        if local.subs.is_empty() {
            let binding = self.lookup(local.name)?;
            binding.kill();
            binding.incoming = false;
        }
        Ok(())
    }

    // ZKILL removes only a node's own value, never its descendants — unlike `KILL`, this never
    // touches `subscript_assigned`, regardless of whether the target itself was subscripted.
    pub(crate) fn handle_zkill(&mut self, local: Local) -> Result<(), QuasiTypeError> {
        self.note_ref_param(&local.name, RefUse::Set)?;
        if local.subs.is_empty() {
            let binding = self.lookup(local.name)?;
            binding.assigned = PowerTy::undefined();
            binding.assigned_at = HashSet::new();
        }
        Ok(())
    }

    // `dead_is_error`: whether a call that no path reaches is reported from here.
    pub(crate) fn read_write_publics(&mut self, dead_is_error: bool) -> Result<(), QuasiTypeError> {
        if !dead_is_error && !self.is_live() {
            return Ok(());
        }
        for name in self.bindings()?.names_where(|_, b| !b.private) {
            // A callee may read what a `ByRef` formal brought in; an `Output` one brings nothing.
            let by_ref = |p: &RefParam| p.name == name && p.mode == RefMode::ByRef;
            let by_ref = self.shared.ref_params.borrow().iter().any(by_ref);
            let used = if by_ref { RefUse::Ref } else { RefUse::Set };
            self.invalidate_used(Local::bare(name.clone()), Ty::Any.into(), used)?;
            self.lookup(name)?.incoming = false;
        }
        self.new_all = false;
        Ok(())
    }

    fn read_olds(&mut self) -> Result<(), QuasiTypeError> {
        for name in self.bindings()?.names_where(|_, b| !b.new) {
            self.read(&name)?
        }
        Ok(())
    }

    // Records a use of `name` if it is a parameter passed by reference; every read and write of
    // a local passes through here. A read needs the incoming value only while the binding still
    // holds it, i.e. before this path's first write.
    fn note_ref_param(&mut self, name: &str, used: RefUse) -> Result<(), QuasiTypeError> {
        let Some(i) = self
            .shared
            .ref_params
            .borrow()
            .iter()
            .position(|param| param.name == name)
        else {
            return Ok(());
        };
        let incoming = self.lookup(name.to_string())?.incoming;
        let mut params = self.shared.ref_params.borrow_mut();
        let param = &mut params[i];
        match used {
            RefUse::Ref => {
                param.needed |= incoming;
                param.read = true;
            }
            RefUse::Get => param.read = true,
            RefUse::Set => param.written = true,
        }
        Ok(())
    }

    pub(crate) fn read(&mut self, name: &str) -> Result<(), QuasiTypeError> {
        let binding = self.lookup(name.to_string())?;
        for pending in std::mem::take(&mut binding.assigned_at) {
            let written = Written::new(name.to_string(), pending);
            if let Some(read) = self.shared.reading_list.borrow_mut().get_mut(&written) {
                *read = true;
            }
        }
        Ok(())
    }

    pub(crate) fn handle_ref(&mut self, local: Local) -> Result<PowerTy, QuasiTypeError> {
        self.handle_access(local, RefUse::Ref)
    }

    // A read that tolerates an absent value (`$Get`, `$Data`, a target's old value).
    pub(crate) fn handle_get(&mut self, local: Local) -> Result<PowerTy, QuasiTypeError> {
        self.handle_access(local, RefUse::Get)
    }

    fn handle_access(
        &mut self,
        Local { name, subs }: Local,
        used: RefUse,
    ) -> Result<PowerTy, QuasiTypeError> {
        self.note_ref_param(&name, used)?;
        self.read(&name)?;
        let binding = self.lookup(name)?;
        Ok(if subs.is_empty() {
            binding.assigned.clone()
        } else {
            let nodes = binding.subscript_assigned.clone();
            // Individual subscripts aren't tracked: past a read or probe of one, all count as set.
            binding.subscript_assigned = nodes.maybe_defined().cloned().into();
            nodes.into()
        })
    }

    pub(crate) fn declare_cursor(&self, cursor: String, hosts: Hosts) {
        self.shared.cursors.borrow_mut().insert(cursor, hosts);
    }

    pub(crate) fn cursor(&self, cursor: Option<String>) -> Hosts {
        let cursors = self.shared.cursors.borrow();
        let declared = cursor.and_then(|cursor| cursors.get(&cursor).cloned());
        declared.unwrap_or_default()
    }

    pub(crate) fn subscripts(&mut self, name: &str) -> Result<MaybeTy, QuasiTypeError> {
        Ok(self.lookup(name.to_string())?.subscript_assigned.clone())
    }

    pub(crate) fn unseen(&mut self) -> Result<bool, QuasiTypeError> {
        Ok(self.bindings()?.unseen)
    }

    pub(crate) fn declared_ty(&mut self, name: &str) -> Result<Option<Ty>, QuasiTypeError> {
        Ok((self.lookup(name.to_string())?.declared.as_ref()).map(|declared| declared.it.clone()))
    }

    pub(crate) fn is_public(&mut self, name: &str) -> Result<bool, QuasiTypeError> {
        Ok(!self.lookup(name.to_string())?.private)
    }
}

#[derive(Clone, PartialEq)]
struct Binding {
    declared: Option<WithRange<Ty>>,
    assigned: PowerTy,
    // A set: both sides of a merge usually carry the same pending writes, and a `Vec` doubling
    // on every `If` merge under nested loops is exponential (#42).
    assigned_at: HashSet<bindings::Range>,
    subscript_assigned: MaybeTy,
    private: bool,
    // Whether every path here has `New`'d it.
    new: bool,
    // Where the most recent explicit `New` (re-)scoped this variable, if any — `None` when
    // `new` came from elsewhere (a by-value parameter, or an undeclared variable's
    // default in a procedure-block routine). Only an explicit `New` on top of another explicit
    // `New` is reported; re-scoping a parameter/public variable is legitimate (see `handle_new`).
    new_at: Option<bindings::Range>,
    // A parameter passed by reference that this body hasn't written yet (see `RefParam`).
    incoming: bool,
}

// Untracked, like a global: `Variable::as_local` never yields one, by-name entry points skip it.
pub(crate) fn is_percent_variable(name: &str) -> bool {
    name.starts_with('%')
}

impl Binding {
    fn assign(&mut self, env: &WorkspaceEnv, name: &str, mut ty: PowerTy, range: bindings::Range) {
        let declared = self
            .declared
            .as_ref()
            .map_or(&Ty::Any, |declared| &declared.it);
        env.check_value(&ty, declared, range, Some(name.to_string()));
        if matches!(ty.to_ty(env), Ok(value) if !env.can_assign_to(&value, declared)) {
            ty = declared.clone().into();
        } else if let PowerTy::Plain(MaybeTy::Plain(value) | MaybeTy::Maybe(value)) = &mut ty
            && (*value == Ty::Any || !env.can_assign_to(value, declared))
        {
            *value = declared.clone();
        }
        self.assigned = ty;
    }

    fn kill(&mut self) {
        self.assigned = PowerTy::undefined();
        self.assigned_at = HashSet::new();
        self.subscript_assigned = MaybeTy::Undefined;
    }

    fn public(range: bindings::Range) -> Binding {
        Binding {
            assigned_at: HashSet::from([range]),
            ..Binding::undeclared(false, true, false)
        }
    }

    fn undeclared(private: bool, exists: bool, new: bool) -> Self {
        Self {
            declared: None,
            assigned: if exists {
                Ty::Any.into()
            } else {
                PowerTy::undefined()
            },
            assigned_at: HashSet::new(),
            subscript_assigned: exists.then_some(Ty::Any).into(),
            private,
            new,
            new_at: None,
            incoming: false,
        }
    }

    // `declared`/`private` are set once and must agree across branches; `assigned`,
    // `subscript_assigned`, and `pending` are genuinely joined.
    fn merge(self, that: Self, env: &WorkspaceEnv, name: &str) -> Result<Self, QuasiTypeError> {
        // Compared by type only: each branch's `New`/`#Dim` carries its own source range, so
        // comparing the whole `WithRange` would falsely disagree even when the type matches.
        // A `#Dim` in only one branch is scoped to it, like a `New` there: past the merge the
        // variable is undeclared again. Only two different declared types disagree.
        let declared = match (self.declared, that.declared) {
            (Some(this_d), Some(that_d)) if this_d.it == that_d.it => Some(this_d),
            (Some(_), None) | (None, Some(_)) | (None, None) => None,
            (this_d, that_d) => {
                return Err(TypeErrorKind::InconsistentDeclaration {
                    name: name.to_string(),
                    ty1: Declared(this_d.map(|d| d.it)),
                    ty2: Declared(that_d.map(|d| d.it)),
                }
                .into());
            }
        };
        let new = self.new && that.new;
        // Ambiguous after a merge either way — which branch's `New` (if any) "most recently"
        // scoped this is no longer a single, reportable fact.
        let new_at = self.new_at.filter(|&at| that.new_at == Some(at));
        let mut pending = self.assigned_at;
        pending.extend(that.assigned_at);
        Ok(Self {
            declared,
            assigned: env.merge_power_ty(self.assigned, that.assigned),
            assigned_at: pending,
            subscript_assigned: env
                .merge_maybe_ty(self.subscript_assigned, that.subscript_assigned),
            private: self.private,
            new,
            new_at,
            incoming: self.incoming || that.incoming,
        })
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct Bindings {
    bindings: HashMap<String, Binding>,
    // Past a loop that was not checked, which may have set a name that is not bound here.
    unseen: bool,
    namespace: IrisNamespace,
    // What the exit of the frame restores, once a `New $NAMESPACE` ran.
    restored: Option<IrisNamespace>,
    // The variable that stands for the name of a namespace in the comparison last made of one.
    namespace_tested: Option<(u32, IrisNamespace)>,
}

impl Bindings {
    fn unbound(&self, undeclared: &Binding) -> Binding {
        match self.unseen {
            true => Binding::undeclared(undeclared.private, true, undeclared.new),
            false => undeclared.clone(),
        }
    }

    fn names_where(&self, keep: impl Fn(&String, &Binding) -> bool) -> Vec<String> {
        self.bindings
            .iter()
            .filter(|(name, binding)| keep(name, binding))
            .map(|(name, _)| name.clone())
            .collect()
    }

    // What each name holds becomes unknown; only a sure value is still known to exist.
    fn widen(&mut self, env: &WorkspaceEnv<'_>) {
        for binding in self.bindings.values_mut() {
            let any = match binding.assigned.to_maybe_ty(env) {
                MaybeTy::Plain(_) => MaybeTy::Plain(Ty::Any),
                _ => MaybeTy::Maybe(Ty::Any),
            };
            binding.assigned = any.into();
        }
    }

    // Merges another path's state in: a name bound on one side only is undeclared on the other.
    fn merge(
        &mut self,
        that: Option<Bindings>,
        env: &WorkspaceEnv<'_>,
        undeclared: &Binding,
    ) -> Result<(), QuasiTypeError> {
        let Some(mut that) = that else {
            return Ok(());
        };
        // Sorted, so which inconsistent declaration is reported first doesn't depend on hash order.
        let all_names: BTreeSet<String> = self
            .bindings
            .keys()
            .chain(that.bindings.keys())
            .cloned()
            .collect();
        for name in all_names {
            let this_binding =
                (self.bindings.remove(&name)).unwrap_or_else(|| self.unbound(undeclared));
            let that_binding =
                (that.bindings.remove(&name)).unwrap_or_else(|| that.unbound(undeclared));
            let merged = this_binding.merge(that_binding, env, &name)?;
            self.bindings.insert(name, merged);
        }
        self.unseen |= that.unseen;
        let join = |this: &IrisNamespace, that| this.join(that).unwrap_or(IrisNamespace::Unknown);
        self.namespace = join(&self.namespace, &that.namespace);
        self.restored = match (&self.restored, &that.restored) {
            (None, None) => None,
            (Some(this), Some(that)) => Some(join(this, that)),
            _ => Some(IrisNamespace::Unknown),
        };
        if self.namespace_tested != that.namespace_tested {
            self.namespace_tested = None;
        }
        Ok(())
    }

    fn refine_on_prop(&mut self, target: u32, term: &Term) {
        for binding in self.bindings.values_mut() {
            binding.assigned = binding.assigned.clone().refine_on_prop(target, term);
        }
    }
}
