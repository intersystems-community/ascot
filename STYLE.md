# Style rules

A style is a JSON file passed with `--style <file>` to `analyze`, `format` and `lsp`; the MCP `create_workspace` call and the JavaScript `createWorkspace` take the same record directly. Its schema is the `style` record in [ascot.wit](src/wit/ascot.wit). Every key is optional, and only what's set is checked; what's written otherwise is reported as a warning whose code starts with `S`, so `-d off:S2839` or a severity filter sets style apart from the checker's own diagnostics. `ascot format`, and the LSP formatting request, rewrite what the `command` keyword rules and the `openBrace`/`closeBrace` rules report, inside procedure blocks and method bodies, and what `indent` reports anywhere; the other rules are reported alone.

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
  "requireDescription": { "minBodyLines": 5 },
  "openBrace": { "newlineBefore": false, "newlineAfter": true },
  "closeBrace": { "newlineBefore": true, "newlineAfter": false },
  "spaceAfterComma": true,
  "indent": { "unit": "    " }
}
```

`version` says which version of this format the style is written for, so that ascot can tell a style it reads from one it doesn't. A style is read while the part of its version before the dot is ascot's own, `1` today: `"1.0"` and `"1.7"` are read, and `"2.0"` is refused with a message naming both versions. A style without `version` is read as `"1.0"`, and a style file with a key this ascot doesn't know is refused whatever its version.

## Keywords

`command` applies to every command keyword, and `command<Name>` (the full name, capitalized: `commandDo`, `commandTstart`) completes it field by field for one; `function` and `function<Name>` do the same for intrinsic functions, `variable` and `variable<Name>` for system variables (`variableHorolog`), both without the `$`.

| Field | Values | Reports |
|---|---|---|
| `form` | `long`, `short` | `s` under `long`, `Set` under `short`; a keyword with no short form is never reported. |
| `case` | `lower`, `upper`, `pascal` | `SET` under `pascal`. `pascal` spells a keyword as the documentation does (`TStart`, `ZWrite`, `$HOROLOG`) and an abbreviation from its full name (`Li` for `List`, `LB` for `ListBuild`). |
| `allowPostconditionOnArgument` (commands only) | `true`, `false` | Under `false`, a postconditional on an argument (`Do ^R:x`, `Goto L:x`, `Xecute c:x`) rather than on the keyword (`Do:x ^R`). |

With `form` alone, any casing passes; with `case` alone, the form written is kept.

## Code shape

| Key | Values | Reports |
|---|---|---|
| `allowBracelessControlFlow` | `true`, `false` | Under `false`, an `If`, `Else` or `For` that governs the rest of its line instead of a `{ }` block: `If x Set y = 1`, `Else  Set y = 2`, `For i=1:1:3 Write i`. The formatter adds no braces: the legacy `If` sets `$TEST` and the legacy `Else` reads it, which the block forms do not. |
| `allowQuitForReturn` | `true`, `false` | Under `false`, a `Quit` that leaves the method or procedure, where `Return` belongs. A `Quit` that leaves a loop or a `Try` block is what `Quit` is for. |
| `allowRequiredAfterOptional` | `true`, `false` | Under `false`, a formal argument without a default after one with a default: `M(a As %String = "", b As %String)`. IRIS compiles it; a caller passing the first argument alone leaves the required one undefined. |
| `conditionAnd` | `double-ampersand`, `comma` | Conditions of `If`, `ElseIf` and `While` joined the other way: `If a, b` under `double-ampersand`, `If a && b` under `comma`. |
| `maxNewPerBlock` | a count | Each `New` past the count in one block or routine body. A nested `{ }` block counts its own. |
| `maxCommandsPerLine` | a count | Each command past the count on one line. A brace-less `If`, `Else` or `For` and the commands it governs count as one. |
| `requireDescription.minBodyLines` | a count | A method, or a routine label with a parameter list, whose body has at least that many lines and no description: `///` lines right above the method, comment lines right above the label. `0` asks it of every one; private methods are exempt. |
| `openBrace.newlineBefore` | `true`, `false` | A line break missing or present between a command and its block's `{`: `true` wants the `{` on its own line, `false` wants `If x {`. The four brace rules leave alone a block that a brace-less `If`, `Else` or `For` governs, as in `For i=1:1:3 If i=2 { Set x=i }`: IRIS compiles it only whole on that line. |
| `openBrace.newlineAfter` | `true`, `false` | Likewise between a block's `{` and its first command: `true` wants the body to start on the next line. |
| `closeBrace.newlineBefore` | `true`, `false` | Likewise between a block's last command and its `}`: `true` wants the `}` on its own line. |
| `closeBrace.newlineAfter` | `true`, `false` | Likewise between a block's `}` and an `Else`, `ElseIf` or `Catch` that follows: `false` wants `} Else {`, `true` wants the keyword on the next line. |
| `spaceAfterComma` | `true`, `false` | A list's comma spaced the other way: `true` wants one space after and none before (`$lb(1, 2)`, `If a, b`), `false` none on either side (`$lb(1,2)`). Two commas touching omit an argument and are left alone. |
| `indent.unit` | one level of indentation: spaces or a tab | A line whose first command, or whose `{` or `}`, isn't at its depth: a method body's or a label's commands sit one level in, each `{ }` block adds one, and a brace on a line of its own sits at its block's depth. Lines inside `&sql(...)`, `&html<...>` and other embedded languages, comments and a command's continuation lines are left alone. |
