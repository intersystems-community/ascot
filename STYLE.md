# Style rules

A style is a JSON file passed with `--style <file>` to `ascot analyze`, `format` and `lsp`; the MCP `create_workspace` call and the JavaScript `createWorkspace` take the same object. Each key switches one rule on; code that breaks it gets a warning whose code starts with `S`.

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

## What format fixes

`ascot format`, the editor's formatting and the quick fixes rewrite what the keyword `form` and `case` rules, `spaceAfterComma`, `indent` and the brace rules report, unless the [diagnostics filter](README.md#diagnostics-filter) switches the finding off. Every other rule is reported only.

A brace fix adds or removes a line, so it is offered only where no `Label+offset` can reach: in a class's procedure-block method, unless a method that is none comes after it by name, and in a routine's procedure that no label, command line or comment line outside a procedure follows.

One that adds a line also needs `indent.unit`, or the editor's own unit, to indent it. One that joins lines moves the brace around a `//` or `;` comment where it can (`If x { // why`) and is not offered otherwise.

## Where ascot leaves code alone

These are neither reported nor rewritten:

- What a macro generates, a macro call's arguments and `##lit(...)`.
- A line that `#if` drops and an abstract method's body: IRIS compiles neither.
- The rest of a method or routine after a macro call, `#include` or `#if` that ascot cannot resolve: what IRIS compiles there is unsure.
- Function names, system variables and commas in code no path reaches; `analyze` reports the cause.
- For `indent`: embedded SQL or HTML, `#;` comments, a `///` comment at column 0 and the inner lines of a `/* */` comment.
- For the brace rules: a block on the line of a brace-less `If`, `Else` or `For`: IRIS compiles it only on that line.

A fix that would make a line longer than IRIS takes (32,767 characters in a class, 65,535 in a routine) is not offered.

## Version

`version` is the style format's version the file is written for. Write your ascot's:

| Version | Since ascot | What it holds |
|---|---|---|
| `0.1.0` | 0.8.0 | Every key on this page. `requireDescription.minBodyLines` became `minBodyCommands`; the old key is refused. |

ascot reads every version whose first two numbers are its own (from `1.0.0` on, the first number) and refuses any other:

```
this style is format "0.3.0"; this ascot reads "0.1.0"
```

A style without `version` is read as `"0.1.0"`. An unknown key or value is refused whatever the version. Versions below `1.0.0` are drafts that ascot 1.0.0 may stop reading.

## Keywords

`command` applies to every command, `function` to every intrinsic function, `variable` to every system variable. Adding a keyword's full name, capitalized and without `$`, overrides it field by field for that keyword: `commandDo`, `functionListbuild`, `variableHorolog`.

| Field, code | Values | Reports |
|---|---|---|
| `form` [S2839](docs/unreleased/S2839.md) | `long`, `short` | `s` under `long`, `Set` under `short`. |
| `case` [S2839](docs/unreleased/S2839.md) | `lower`, `upper`, `pascal` | `SET` under `pascal`, which spells a keyword as the documentation does (`TStart`, `$HOROLOG`, `LB` for `ListBuild`). |
| `allowPostconditionOnArgument` (commands only) [S6307](docs/unreleased/S6307.md) | boolean | Under `false`, a postconditional on an argument (`Do ^R:x`) instead of the keyword (`Do:x ^R`). |

## Code shape

| Key, code | Values | Reports |
|---|---|---|
| `allowBracelessControlFlow` [S2684](docs/unreleased/S2684.md) | boolean | Under `false`, an `If`, `Else` or `For` without a `{ }` block: `If x Set y = 1`. No fix: unlike a block, it sets or reads `$TEST`. |
| `allowQuitForReturn` [S4151](docs/unreleased/S4151.md) | boolean | Under `false`, a `Quit` that leaves the method or procedure, not one that leaves a loop or `Try` block. |
| `allowRequiredAfterOptional` [S6174](docs/unreleased/S6174.md) | boolean | Under `false`, an argument without a default after one with a default: `M(a = "", b)`. No fix: moving it changes every call. |
| `conditionAnd` [S7442](docs/unreleased/S7442.md) | `double-ampersand`, `comma` | Conditions of `If`, `ElseIf` and `While` joined the other way: `If a, b` under `double-ampersand`, `If a && b` under `comma`. An `&&` with `\|\|` after it is exempt. |
| `maxNewPerBlock` [S3918](docs/unreleased/S3918.md) | count | Each `New` past the count in one body or `{ }` block. |
| `maxCommandsPerLine` [S5260](docs/unreleased/S5260.md) | count | Each command past the count on one line. A brace-less `If`, `Else` or `For` with what it governs is one. |
| `requireDescription.minBodyCommands` [S7126](docs/unreleased/S7126.md) | count | A method, or a routine label with an argument list, of at least that many commands and no description: `///` or comment lines right above it. Commands in blocks count; a macro call is one. Private methods are exempt. |
| `openBrace.newlineBefore` [S8215](docs/unreleased/S8215.md) | boolean | `true`: a block's `{` on its own line. `false`: `If x {`. |
| `openBrace.newlineAfter` [S4933](docs/unreleased/S4933.md) | boolean | `true`: the first command on the line after `{`. `false`: on the same. |
| `closeBrace.newlineBefore` [S3627](docs/unreleased/S3627.md) | boolean | `true`: `}` on its own line. `false`: on the last command's. |
| `closeBrace.newlineAfter` [S9048](docs/unreleased/S9048.md) | boolean | `false`: `} Else {`. `true`: `Else`, `ElseIf` or `Catch` on the next line. |
| `spaceAfterComma` [S5583](docs/unreleased/S5583.md) | boolean | `true`: one space after a list's comma, none before (`$lb(1, 2)`). `false`: none on either side. A comma beside an omitted argument or a line break is exempt. |
| `indent.unit` [S6829](docs/unreleased/S6829.md) | one level: spaces or a tab | A line whose first command, comment, `{` or `}` isn't at its depth. A method's or label's commands sit one level in; each `{ }` block adds one, its braces at the block's own depth. A line that continues a command, parentheses or a JSON literal sits one level deeper than the line that began it, a closing bracket level with it. |
