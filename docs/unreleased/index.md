# ascot diagnostics

Every diagnostic ascot reports, from the checker's own definitions (`ascot diagnostics`). A code's page gives its severity and message, when it fires, what IRIS does with such code, what to change, and an example, in which a line ending in `//! A1234` is where that diagnostic lands. A code can be dropped or re-ranked with `-d`, as in `-d off:A1234`; see the README's Diagnostics Filter. The style rules are in STYLE.md, and [style.json](style.json) is the recommended style file: commands long and lowercase, functions and system variables long and uppercase, one tab per level of indentation.

## Errors

| Code | Message |
| --- | --- |
| [A1073](A1073.md) | Label '{label}' is outside this procedure block, which GOTO cannot leave |
| [A1431](A1431.md) | The IRIS documentation forbids a %Collection class as a property's type: IRIS creates and saves no collection for '{cls}'; declare the property 'As list Of' or 'As array Of' a type |
| [A1727](A1727.md) | Syntax error {scope}: {detail} |
| [A1935](A1935.md) | Too many arguments: '{name}' takes {takes}; the statement fails when it runs |
| [A2357](A2357.md) | '{name}' is not a parameter of {class}{hint} |
| [A2521](A2521.md) | A CALL argument cannot name a column: '{column}' has no table to come from |
| [A2684](A2684.md) | Only the first superclass passes on its class type; the {class_type} class '{cls}' gives its members only |
| [A2716](A2716.md) | Too many arguments to the macro '{name}', which takes {expected} |
| [A2733](A2733.md) | $CASE needs a case:value arm or a :default after its target |
| [A2746](A2746.md) | Property '{name}' is not MultiDimensional, so it stands for no variable here |
| [A2797](A2797.md) | The macro '{name}' is undefined{suggestions} |
| [A2957](A2957.md) | No {used} '{name}': no method or class query of the schema's package is SqlProc under that name{suggestions} |
| [A3119](A3119.md) | Member '{name}' is defined twice |
| [A3139](A3139.md) | Cannot find member '{mem}' in {cls}{suggestions}{dynamic} |
| [A3261](A3261.md) | Table '{table}' not found; the statement gets SQLCODE -30 when it runs{suggestions} |
| [A3286](A3286.md) | '{action}' is not a valid $ZSTRIP action: {reason} |
| [A3473](A3473.md) | The length of '{name}' must be a literal or a host variable; the statement fails when it runs |
| [A3485](A3485.md) | {function} can't take the private variable '{name}' |
| [A3604](A3604.md) | Method '{name}' overrides {cls}'s but {difference} |
| [A3825](A3825.md) | Option '{option}' is given twice; TRUNCATE TABLE and LOAD accept each option once |
| [A3850](A3850.md) | ${name} is not a recognized function{suggestions} |
| [A3942](A3942.md) | MultiDimensional property '{name}' takes a subscript, not empty parentheses |
| [A3963](A3963.md) | '{entry}' contradicts {with} |
| [A4025](A4025.md) | The callee's public list names '{name}', which is private here |
| [A4304](A4304.md) | {what} is not allowed in {context} (IRIS: {iris}) |
| [A4439](A4439.md) | Cannot find routine '{routine}' in the workspace or on the IRIS instance |
| [A4652](A4652.md) | $ZCONVERT's fourth argument must be an unsubscripted local variable |
| [A4912](A4912.md) | %SAMPLE_PERCENT takes a number greater than 0 and at most 1, or a percentage such as '50%', not {value} |
| [A4963](A4963.md) | Quit inside a loop or Try block takes no value; this one carries {actual} |
| [A4983](A4983.md) | Variable '{name}' is already declared |
| [A5086](A5086.md) | Label '{label}' is not listed among the applicable tables; the statement gets SQLCODE -23 when it runs |
| [A5089](A5089.md) | A projection's class must extend %Projection.AbstractProjection, and '{cls}' does not, which IRIS refuses (ERROR #5089) |
| [A5090](A5090.md) | The macro '{name}' expands recursively without end |
| [A5254](A5254.md) | Cannot inherit from final class '{cls}' |
| [A5268](A5268.md) | {function} takes no by-reference argument |
| [A5272](A5272.md) | Cannot change final {kind} '{name}' of {cls} |
| [A5431](A5431.md) | A Caché Direct callback raises `<_CALLBACK SYNTAX>`: IRIS has no client to call |
| [A5491](A5491.md) | A relationship's class must be persistent, and '{cls}' has class type {class_type}, which IRIS refuses (ERROR #{error}) |
| [A5523](A5523.md) | Too many arguments: the callee takes {takes} |
| [A5789](A5789.md) | CONTINUE is not within a loop |
| [A5967](A5967.md) | {source} is incompatible with {target} |
| [A6042](A6042.md) | A class is not a value: call a method of it |
| [A6071](A6071.md) | Wrong number of arguments: '{name}' takes {takes}; the statement fails when it runs |
| [A6127](A6127.md) | Not enough arguments to the macro '{name}', which takes {expected} |
| [A6319](A6319.md) | Parameter '{name}' is a constant: it takes no arguments |
| [A6408](A6408.md) | An `As COSEXPRESSION` parameter needs an expression in quotes as its value |
| [A6418](A6418.md) | '{name}' is a {actual}, which cannot serve as a {used}; the statement fails when it runs |
| [A6442](A6442.md) | Method '{name}' has the name of a label in include file '{include}', which IRIS refuses (`<LABELREDEF>`) |
| [A6587](A6587.md) | Invalid macro argument: {reason} |
| [A6734](A6734.md) | Index option '{option}' is out of order: they go PAD_INDEX, FILLFACTOR, IGNORE_DUP_KEY, DROP_EXISTING, STATISTICS_NORECOMPUTE, each once |
| [A6781](A6781.md) | Returns nothing where '{wanted}' is declared |
| [A6851](A6851.md) | Cannot find label '{label}' in {routine} |
| [A6866](A6866.md) | Cannot NEW the private variable '{name}' in a procedure block |
| [A7095](A7095.md) | This value is undefined{expr} |
| [A7139](A7139.md) | Only $CASE's last argument may omit the value before its colon |
| [A7217](A7217.md) | An offset cannot enter the procedure block at label '{label}' (IRIS: `<NOLINE>`) |
| [A7316](A7316.md) | DEFAULTGLOBAL takes a global name with its caret, like "^Demo.Data", not {value} |
| [A7340](A7340.md) | Field '{field}' not found in the applicable tables ({tables}); the statement gets SQLCODE -29 when it runs{suggestions} |
| [A7342](A7342.md) | Argument {position} of {function} can't be left empty |
| [A7415](A7415.md) | Argument default '{default}' is neither a literal nor an expression in braces, which IRIS refuses (ERROR #5559) |
| [A7461](A7461.md) | No superclass of {cls} has a method '{method}' for ##super to call |
| [A7471](A7471.md) | No function '{name}': SQL provides no ObjectScript function of that name; the statement fails when it runs |
| [A7604](A7604.md) | Label '{label}' has no formal argument list, so $$ cannot call it (IRIS: `<PARAMETER>`) |
| [A7693](A7693.md) | '{name}' has a syntax of its own, which this call does not follow; the statement fails when it runs |
| [A7831](A7831.md) | Cannot find include file '{name}' in the workspace or on the IRIS instance |
| [A7895](A7895.md) | '{format}' is not a valid $FNUMBER format: {reason} |
| [A8061](A8061.md) | Cannot find class '{cls}' in the workspace or on the IRIS instance |
| [A8073](A8073.md) | Syntax error {scope}: {detail} |
| [A8496](A8496.md) | Property '{name}' is not MultiDimensional, so it takes no subscripts |
| [A8820](A8820.md) | SET $VECTOR needs its third argument, the type |
| [A8823](A8823.md) | The SQL name '{name}' is already taken by {kind} '{other}' |
| [A8892](A8892.md) | Variable '{name}' is {ty1} in one branch but {ty2} in another |
| [A8914](A8914.md) | Cannot reference instance member '{name}' from a class method |
| [A9180](A9180.md) | Cannot assign {source} to '{name}' declared as {target} |
| [A9322](A9322.md) | '{entry}' is not {kind} keyword IRIS accepts |
| [A9399](A9399.md) | ${name} is not a recognized special variable{suggestions} |

## Warnings

| Code | Message |
| --- | --- |
| [A1203](A1203.md) | Unreachable: every path before this statement has quit, returned or thrown |
| [A1368](A1368.md) | Not in a class context; this relies on `$this` being set when it runs |
| [A1817](A1817.md) | Variable '{name}' is already NEW'd; this NEW discards its current value |
| [A1841](A1841.md) | Method '{name}' overrides {cls}'s {difference} |
| [A2764](A2764.md) | Parameter '{name}' is declared As {has} here, but {declares} in superclass {cls} |
| [A3236](A3236.md) | $CASE without a default raises `<ILLEGAL VALUE>` when no case matches |
| [A3303](A3303.md) | Cannot find routine '{routine}' in the workspace; there is no IRIS environment to check against |
| [A3372](A3372.md) | '{name}' is not a parameter of {class}, the type of {of}{hint} |
| [A3717](A3717.md) | Class '{name}' is also declared in {other_uri} |
| [A3904](A3904.md) | The macro '{name}' is defined in the body of method '{method}', which only the methods compiled after it see |
| [A3962](A3962.md) | '{entry}' has no effect: {reason} |
| [A4344](A4344.md) | An error here re-enters the handler {var} still names |
| [A4418](A4418.md) | {call} is a legacy $ZUTIL call{replacement} |
| [A4476](A4476.md) | Output formal argument '{name}' is never assigned |
| [A4608](A4608.md) | {what} '{name}' is an SQL reserved word: SQL must quote it{advice} |
| [A4718](A4718.md) | Cannot find member '{mem}' in {cls}, an abstract class whose subclass here may have it{suggestions} |
| [A5127](A5127.md) | Parameter '{name}' is declared As {meta_type} ({target}), but its value {value} is {source} |
| [A5156](A5156.md) | ${function} is documented to take at most {documented} argument(s), but was given {given}; IRIS tolerates the extra |
| [A5306](A5306.md) | Cannot find parameter '{mem}' in {cls}, so the read gives ""{suggestions} |
| [A5579](A5579.md) | Passing {actual} argument to '{name}', which is {wanted} formal argument |
| [A5713](A5713.md) | The IRIS documentation says "Relationships can only be defined for persistent classes", and '{cls}' is not persistent |
| [A5718](A5718.md) | Variable '{name}' is assigned but never read |
| [A6194](A6194.md) | {what} is not documented, though IRIS compiles it |
| [A6203](A6203.md) | '{entry}' is not a class keyword as written, though IRIS compiles it |
| [A6274](A6274.md) | Assigning a {source} to '{name}' declared as {target} |
| [A6613](A6613.md) | ZQUIT takes an integer of 1 or more; {value} acts as a bare ZQUIT and clears the whole stack |
| [A6627](A6627.md) | Host variable ':{name}' is undefined here; embedded SQL reads it as NULL |
| [A6705](A6705.md) | Too few arguments: '{next_arg}' may be required |
| [A6826](A6826.md) | This '{ty}' value may be undefined{expr} |
| [A7155](A7155.md) | ObjectScript evaluates operators strictly left to right, without precedence; this may not compute what you expect |
| [A7318](A7318.md) | {what} is deprecated |
| [A7408](A7408.md) | Label '{label}' is inside braces, where ascot does not follow labels, so the checks after it may be incomplete |
| [A7548](A7548.md) | No QUIT or RETURN at the end of the body |
| [A7731](A7731.md) | {value} doesn't match the pattern of {what} |
| [A8139](A8139.md) | {source} is abstract, so this value may not be the {target} it is taken for |
| [A8456](A8456.md) | This condition is always {value} |
| [A8997](A8997.md) | Returns a '{actual}' where no return type is declared |
| [A9241](A9241.md) | $SELECT without a default raises `<SELECT>` when no condition holds |
| [A9421](A9421.md) | {value} is a number here, implicitly converted to the string "{value}" |
| [S2684](S2684.md) | Give this `{keyword}` a `{ }` block |
| [S2839](S2839.md) | {kind} `{found}` should be written `{expected}` |
| [S3627](S3627.md) | Put {wanted} before `}` |
| [S3918](S3918.md) | The style allows {max} `New` per block; this is one more |
| [S4151](S4151.md) | Use `Return` to leave a method or procedure; `Quit` is for loops and `Try` blocks |
| [S4933](S4933.md) | Put {wanted} after `{` |
| [S5260](S5260.md) | The style allows {max} command(s) per line; this is one more |
| [S5583](S5583.md) | This comma wants {wanted} |
| [S6174](S6174.md) | Argument '{name}' has no default but follows one that has |
| [S6307](S6307.md) | Put the postconditional on the command keyword, not on its argument |
| [S6829](S6829.md) | Indent this line {wanted}, not {found} |
| [S7126](S7126.md) | Describe this {kind}: its body is {commands} command(s) |
| [S7442](S7442.md) | Join these conditions with `{wanted}` |
| [S8215](S8215.md) | Put {wanted} before `{` |
| [S9048](S9048.md) | Put {wanted} between `}` and `{keyword}` |

## Information

| Code | Message |
| --- | --- |
| [A1054](A1054.md) | Cannot find class '{cls}' in the workspace or on the IRIS instance |
| [A3391](A3391.md) | ascot does not evaluate this macro, which IRIS computes at compile time; its code is not checked |
| [A3794](A3794.md) | The labels of routine '{routine}' aren't known, so calls into it can't be checked precisely |
| [A3913](A3913.md) | {what} is beyond what ascot checks |
| [A4043](A4043.md) | Type checking not implemented for '{what}' |
| [A4172](A4172.md) | '.#' on a string reads a parameter of the class the string names: write $Parameter(class, "NAME") |
| [A4269](A4269.md) | Inherited formal argument '{name}' is never read |
| [A4471](A4471.md) | Cannot look up {lookup} on the IRIS instance ({reason}), so it is taken on trust |
| [A4556](A4556.md) | Do discards the {class} this call returns |
| [A5213](A5213.md) | The label exists, but ascot does not follow the offset, so the call is not checked |
| [A5362](A5362.md) | '{name}' is a user-defined command (^%ZLANGC00), so the call is not checked |
| [A5540](A5540.md) | Cannot decide `{directive} {condition}`{expansion} at compile time, so its branch is assumed taken |
| [A6037](A6037.md) | ${name} is not documented for IRIS, so the call is not checked |
| [A6204](A6204.md) | '{name}' is a ByRef formal argument and gets a copy of the argument: an assignment the callee makes to it stays there, which may be intended |
| [A7914](A7914.md) | The target is chosen at run time, so what is known of every variable is forgotten from here |
| [A8172](A8172.md) | ascot cannot confirm {what}: the IRIS environment in use carries no SQL names |
| [A9360](A9360.md) | Cannot confirm '{mem}' exists on {on}{cls}: its hierarchy includes {unseen} |
| [A9472](A9472.md) | This loop holds a label inside its braces; ascot does not check such a loop |

## Hints

| Code | Message |
| --- | --- |
| [A1765](A1765.md) | A $ETRAP that only jumps to a label is what `Set $ZTrap = "{label}"` does; $ZTRAP is scoped to this frame, where $ETRAP is inherited by callees |
| [A5541](A5541.md) | Unused code: the preprocessor skips this branch |
| [A5780](A5780.md) | ZQUIT unwinds here only because this procedure block has no private variables; with any, it fails with `<COMMAND>` |
| [A5847](A5847.md) | {call} is not documented for IRIS; $ZUTIL was superseded by class methods and special variables |
| [A7762](A7762.md) | '{name}' is never read before it is assigned; `Output` fits better than `ByRef` |
| [A7781](A7781.md) | '{name}' is read before it is assigned; `ByRef` fits better than `Output` |

