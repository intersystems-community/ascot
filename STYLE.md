# Style rules

A style is a JSON file passed with `--style <file>` to `analyze`, `format` and `lsp`; the MCP `create_workspace` call and the JavaScript `createWorkspace` take the same record directly. Its schema is the `style` record in [ascot.wit](src/wit/ascot.wit). Every key is optional, and only what's set is checked; what's written otherwise is reported as a warning whose code starts with `S`, so `-d off:S2839` or a severity filter sets style apart from the checker's own diagnostics. `ascot format`, a host's formatting request and the quick fixes fix what the `command`, `function` and `variable` rules, `spaceAfterComma`, `indent` and the rules under [Code shape](#code-shape) report and the [filter](README.md#diagnostics-filter) leaves reported: a finding that `-d` or an `@ascot:` line switches off is not fixed. A fix that keeps its line is made anywhere. A fix that adds or removes a line is made only where no `Label+offset` can reach: in a class, in a method that is a procedure block, unless a method that is none comes after it by name; in a routine, in a procedure that no label, command line or comment line outside a procedure follows: IRIS keeps a `;`, `//` or `/* */` comment line as a line, which an offset can land on, and keeps none for a `#;` or `##;` comment, a `///` at column 0 or a `;` or `//` comment that an include file holds, which do not count. No fix makes a line longer than IRIS takes, 65,535 characters in a routine and 32,767 in a class: formatting adds to a line only when the line its edits leave fits, and a finding has no quick fix when the fixes of its line could together pass the limit. Reported alone are the `allowRequiredAfterOptional` and `requireDescription` rules and a brace-less `If` or `Else`.

Every rule reads the code with its macros expanded, as IRIS compiles it: a line in a branch that `#if` drops is not checked, what a macro generates, the arguments of a macro call and a `##lit(...)` are neither reported nor rewritten, and neither is the body of an abstract method, which IRIS does not compile; `maxCommandsPerLine` and `maxNewPerBlock` count what the document writes. From the first macro call that has no definition, a wrong number of arguments or its definition in another method's body, `#include` that is not found or `#if` that cannot be decided, the commands in the rest of a method body or routine are not checked against the `command`, `function` and `variable` rules or the rules under [Code shape](#code-shape), and neither are the method bodies of a class whose `Include` is not found: ascot is not sure of what IRIS compiles there. Behind a macro that IRIS computes at compile time and that stands as a command, those rules leave the rest of the line alone, past the `}` of a block written on it too, nothing is joined to a line that holds such a macro, and a block that stands whole on its line behind such a macro stays there, with an `Else` or `Catch` behind it; a line whose macro call expands to nothing is left as written. A fix that adds a line needs `indent.unit`, which indents it; where the style states none, a host may give its own unit with the style, such as the editor's, which indents the lines a fix adds and switches no rule on. Function names, system variables and commas are found as the type check reads each expression: behind the error that ends the check of a method or label, and in code no path reaches, they are neither reported nor rewritten; `analyze` reports the cause.

```json
{
  "version": "0.1.0",
  "command": { "form": "long", "case": "pascal", "allowPostconditionOnArgument": false },
  "commandDo": { "form": "short", "allowPostconditionOnArgument": true },
  "function": { "form": "long", "case": "pascal" },
  "functionListbuild": { "form": "short" },
  "variable": { "form": "long", "case": "upper" },
  "allowBracelessControlFlow": false,
  "allowQuitForReturn": false,
  "allowRequiredAfterOptional": false,
  "conditionAnd": "double-ampersand",
  "maxNewPerBlock": 1,
  "maxCommandsPerLine": 1,
  "requireDescription": { "minBodyCommands": 5 },
  "openBrace": { "newlineBefore": false, "newlineAfter": true },
  "closeBrace": { "newlineBefore": true, "newlineAfter": false },
  "spaceAfterComma": true,
  "indent": { "unit": "    " }
}
```

## Version

`version` says which version of the style format a style is written for:

```json
{ "version": "0.1.0", "command": { "form": "long" } }
```

Each ascot release is at one version, which the table below lists; that is the one to write. ascot refuses a style of a version it doesn't read, rather than guess what the keys mean:

```
this style is format "0.3.0"; this ascot reads "0.1.0"
```

A style without `version` is version `"0.0.0"`: the format as it was before versions were written down. ascot reads it by the same rules as `"0.1.0"`, so a key that the table below says was renamed is refused in it too.

ascot reads `"0.0.0"` and every version whose first two numbers are those of its own. An ascot at `0.1.0` reads `"0.1.0"`, `"0.1.4"` and `"0.1"`, and refuses `"0.2.0"`, `"0.3.0"`, `"0.0.1"` and `"1.0.0"`. From `1.0.0` on, only the first number has to match.

The versions below `1.0.0` are drafts: the format becomes `1.0.0` when ascot does, and ascot 1.0.0 may stop reading them, `"0.0.0"` included.

A style file with a key or value this ascot doesn't know is refused whatever its version. If that version is neither `"0.0.0"` nor ascot's own, as with `"0.1.4"`, the message names both versions: the key or value is probably new, and a newer ascot reads it.

| Version | Since ascot | What it holds |
|---|---|---|
| `0.1.0` | 0.8.0 | Every key on this page. A style without a version called `requireDescription.minBodyCommands` `minBodyLines`; it counts commands, so a style that still has the old key is refused, and the message names the new one. |

## Keywords

`command` applies to every command keyword, and `command<Name>` (the full name, capitalized: `commandDo`, `commandTstart`) completes it field by field for one; `function` and `function<Name>` do the same for intrinsic functions, `variable` and `variable<Name>` for system variables (`variableHorolog`), both without the `$`.

| Field | Values | Reports |
|---|---|---|
| `form` | `long`, `short` | `s` under `long`, `Set` under `short`; a keyword with no short form is never reported. |
| `case` | `lower`, `upper`, `pascal` | `SET` under `pascal`. `pascal` spells a keyword as the documentation does (`TStart`, `ZWrite`, `$HOROLOG`) and an abbreviation from its full name (`Li` for `List`, `LB` for `ListBuild`). |
| `allowPostconditionOnArgument` (commands only) | `true`, `false` | Under `false`, a postconditional on an argument (`Do ^R:x`, `Goto L:x`, `Xecute c:x`) rather than on the keyword (`Do:x ^R`). The formatter moves the condition where IRIS evaluates nothing of the argument before it, and makes one command of each of several arguments. |

With `form` alone, any casing passes; with `case` alone, the form written is kept.

## Code shape

| Key | Values | Reports |
|---|---|---|
| `allowBracelessControlFlow` | `true`, `false` | Under `false`, an `If`, `Else` or `For` that governs the rest of its line instead of a `{ }` block: `If x Set y = 1`, `Else  Set y = 2`, `For i=1:1:3 Write i`. The formatter gives a `For` its block, in the layout the brace rules ask. It leaves an `If` or `Else`: the legacy `If` sets `$TEST` and the legacy `Else` reads it, which the block forms do not. |
| `allowQuitForReturn` | `true`, `false` | Under `false`, a `Quit` that leaves the method or procedure, where `Return` belongs. A `Quit` that leaves a loop or a `Try` block is what `Quit` is for, and so is one under a label inside a loop's block. |
| `allowRequiredAfterOptional` | `true`, `false` | Under `false`, a formal argument without a default after one with a default: `M(a As %String = "", b As %String)`. IRIS compiles it; a caller passing the first argument alone leaves the required one undefined. Reported alone: moving an argument changes every call that passes it by position, and IRIS refuses an override that reorders them. |
| `conditionAnd` | `double-ampersand`, `comma` | Conditions of `If`, `ElseIf` and `While` joined the other way: `If a, b` under `double-ampersand`, `If a && b` under `comma`. Under `comma`, an `&&` is reported where a comma means the same: when only `&&` follows it in its condition, so not in `If a && b \|\| c`. A condition that is an indirection alone keeps its comma, and one of several lines that needs parentheses behind `&&` is left to you. So is one in an `If` without braces unless variables, literals and operators are all that follows the comma or `&&`: that `If` sets `$TEST` behind each comma. |
| `maxNewPerBlock` | a count | Each `New` past the count in one block or routine body. A nested `{ }` block counts its own. The formatter gathers a `New` into the `New` right before it. |
| `maxCommandsPerLine` | a count | Each command past the count on one line. A brace-less `If`, `Else` or `For` and the commands it governs count as one, a block among them included. A command behind a macro that IRIS computes at compile time is not counted. |
| `requireDescription.minBodyCommands` | a count | A method, or a routine label with a formal argument list, whose body has at least that many commands and no description: `///` lines right above the method, comment lines right above the label. The count is in commands, not lines, those in blocks included, so dividing the lines another way leaves it alone; what one macro call expands to counts once, and a body that is no ObjectScript counts none. `0` asks it of every one; private methods are exempt. In a routine, a description of `;` or `//` lines is a line IRIS keeps, so the procedures before it gain or lose no line in a fix; `#;` lines and `///` lines at column 0 leave them free. Reported alone: the description is its author's to write. |
| `openBrace.newlineBefore` | `true`, `false` | A line break missing or present between a command and its block's `{`: `true` wants the `{` on its own line, `false` wants `If x {`. The four brace rules leave alone a block that a brace-less `If`, `Else` or `For` governs, as in `For i=1:1:3 If i=2 { Set x=i }`: IRIS compiles it only whole on that line. A `/* */` comment in the way of a fix stays where it is. Over a `//` or `;` comment a brace moves: `{` in front of it (`If x { // why`), `}` behind it, down to its `Else`. In a style that joins a block's body to its braces, a line comment there is left to you, and so is one at column 0. |
| `openBrace.newlineAfter` | `true`, `false` | Likewise between a block's `{` and its first command: `true` wants the body to start on the next line. |
| `closeBrace.newlineBefore` | `true`, `false` | Likewise between a block's last command and its `}`: `true` wants the `}` on its own line. |
| `closeBrace.newlineAfter` | `true`, `false` | Likewise between a block's `}` and an `Else`, `ElseIf` or `Catch` that follows: `false` wants `} Else {`, `true` wants the keyword on the next line. |
| `spaceAfterComma` | `true`, `false` | A list's comma spaced the other way: `true` wants one space after and none before (`$lb(1, 2)`, `If a, b`), `false` none on either side (`$lb(1,2)`). A comma beside an omitted argument or a line break is left alone, and so is a comment beside the comma: only the blanks that touch the comma count. |
| `indent.unit` | one level of indentation: spaces or a tab | A line whose first command, or whose `{` or `}`, isn't at its depth: a method body's or a label's commands sit one level in, each `{ }` block adds one, and a brace on a line of its own sits at its block's depth. A comment line of its own (`//`, `;`, a `/* */` of one line) sits at the depth of the code around it. A line on which a command continues sits one level deeper than the command. Inside parentheses or a JSON literal's `{ }` or `[ ]` that an earlier line left open, it sits one level deeper than the line that opened them, and a line that starts with the closing `)`, `}` or `]` sits level with that line: after `Set o = {`, the line `"a": 1` is one level deeper than the `Set` and the `}` is level with it. A command behind its block's `{` on one line counts as a line at its own depth. Such a line that starts at column 0 is left alone unless it begins with `;`, `{` or `}`: IRIS refuses any other there. Lines inside `&sql(...)`, `&html<...>` and other embedded languages, `#;` and `##;` comments, a `///` comment at column 0 and the lines of a longer `/* */` comment are left alone: IRIS keeps no line for a `///` at column 0 and keeps one once it is indented, which would move what a `Label+offset` lands on. |
