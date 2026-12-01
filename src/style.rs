//! Workspace-wide style rules (`bindings::Style`, declared in the WIT): `--style <file>` on the
//! CLI, the `style` setting of the LSP and MCP servers, or the second argument of a JS
//! `createWorkspace`.

use crate::bindings::{
    CommandStyle, FunctionStyle, KeywordCase, KeywordForm, Style, VariableStyle,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::collections::HashMap;
use tygr_objectscript::cos::{KeywordKind, KeywordUse};

/// The style format's version, semver: a style is readable while it is of this version's
/// `series`. STYLE.md lists the versions, and CONTRIBUTING.md says which part a change bumps.
const STYLE_VERSION: &str = "0.2.0";

/// What a style without a version is: the format before it had versions, read as this one is.
const UNVERSIONED: &str = "0.0.0";

/// Why a style that still names the count as the formats before "0.2.0" did is refused.
const RENAMED: &str = "`requireDescription.minBodyLines` was renamed `requireDescription.minBodyCommands` in format \"0.2.0\": the count is in commands";

// A `Style`, resolved once per workspace: `rules` as given, keyword styles merged.
pub struct Styles {
    pub rules: Style,
    pub keywords: KeywordStyles,
    // What indents a line a fix adds: the style's own `indent.unit`, or else the host's.
    pub unit: Option<String>,
}

impl Styles {
    pub fn new(style: &Style, unit: Option<String>) -> Self {
        Styles {
            rules: style.clone(),
            keywords: KeywordStyles::new(style),
            unit: style.indent.as_ref().map(|i| i.unit.clone()).or(unit),
        }
    }
}

// A `Style`'s keyword rules: each `<kind><Name>` field merged with its `<kind>` default, keyed by
// the name lowercased (`do`, `listbuild`).
pub struct KeywordStyles {
    commands: Kind<CommandStyle>,
    functions: Kind<FunctionStyle>,
    variables: Kind<VariableStyle>,
}

struct Kind<T> {
    default: T,
    by_name: HashMap<String, T>,
}

impl<T: DeserializeOwned> Kind<T> {
    // The `<prefix>` and `<prefix><Name>` fields of `fields`, the latter completed by the former.
    fn new(fields: &Map<String, Value>, prefix: &str) -> Self {
        let default = fields.get(prefix).cloned().unwrap_or(Value::Null);
        let by_name = fields
            .iter()
            .filter_map(|(key, value)| {
                let name = named(key, prefix)?;
                let mut merged = default.as_object().cloned().unwrap_or_default();
                for (field, value) in value.as_object()? {
                    if !value.is_null() {
                        merged.insert(field.clone(), value.clone());
                    }
                }
                Some((name, serde_json::from_value(Value::Object(merged)).ok()?))
            })
            .collect();
        let default = serde_json::from_value(default)
            .or_else(|_| serde_json::from_value(Value::Object(Map::new())))
            .expect("a record of optional fields deserializes from an empty object");
        Kind { default, by_name }
    }

    fn of(&self, name: &str) -> &T {
        self.by_name.get(name).unwrap_or(&self.default)
    }
}

// `do` for `commandDo`: `None` for a key that names no keyword, `command` itself included.
fn named(key: &str, prefix: &str) -> Option<String> {
    let name = key.strip_prefix(prefix)?;
    name.chars().next().filter(char::is_ascii_uppercase)?;
    Some(name.to_ascii_lowercase())
}

impl KeywordStyles {
    pub fn new(style: &Style) -> Self {
        let Ok(Value::Object(fields)) = serde_json::to_value(style) else {
            unreachable!("a record serializes to an object")
        };
        KeywordStyles {
            commands: Kind::new(&fields, "command"),
            functions: Kind::new(&fields, "function"),
            variables: Kind::new(&fields, "variable"),
        }
    }

    // How `kw` should have been written, or `None` if it already conforms.
    pub fn expected(&self, kw: &KeywordUse) -> Option<String> {
        let name = kw.full.to_ascii_lowercase();
        let (form, case) = match kw.kind {
            KeywordKind::Command => {
                let style = self.commands.of(&name);
                (style.form, style.case)
            }
            KeywordKind::Function => {
                let style = self.functions.of(&name);
                (style.form, style.case)
            }
            KeywordKind::Variable => {
                let style = self.variables.of(&name);
                (style.form, style.case)
            }
        };
        expected(form, case, kw)
    }

    // Whether `command` (its full name, lowercased) may put a postconditional on an argument.
    pub fn allows_postcondition_on_argument(&self, command: &str) -> bool {
        self.commands.of(command).allow_postcondition_on_argument != Some(false)
    }
}

fn expected(
    form: Option<KeywordForm>,
    case: Option<KeywordCase>,
    kw: &KeywordUse,
) -> Option<String> {
    let full = kw.full.to_string();
    // An abbreviation as `pascal` spells it: the full name's own casing where it's a prefix of it
    // (`Li` for `List`), capitals otherwise (`LB` for `ListBuild`).
    let abbr = kw.abbr.map(|abbr| match kw.full.get(..abbr.len()) {
        Some(prefix) if prefix.eq_ignore_ascii_case(abbr) => prefix.to_string(),
        _ => abbr.to_ascii_uppercase(),
    });
    let base = match form {
        Some(KeywordForm::Long) => full,
        None if kw.text.eq_ignore_ascii_case(kw.full) => full,
        Some(KeywordForm::Short) | None => abbr.unwrap_or(full),
    };
    let expected = match case {
        Some(KeywordCase::Lower) => base.to_ascii_lowercase(),
        Some(KeywordCase::Upper) => base.to_ascii_uppercase(),
        None if kw.text.eq_ignore_ascii_case(&base) => return None,
        Some(KeywordCase::Pascal) | None => base,
    };
    (kw.text != expected).then_some(expected)
}

// `{"command": {"form": "long"}, "functionPiece": {"form": "short"}}`: camelCase keys and
// lowercase values, the JS binding's spelling of the record, so one style file serves every binding.
pub fn parse(json: &str) -> Result<Style, String> {
    from_value(serde_json::from_str(json).map_err(|err| err.to_string())?)
}

pub fn from_value(input: Value) -> Result<Style, String> {
    // Before the keys are read: a style of another format may hold some this ascot doesn't know.
    check_version(&input["version"])?;
    if input["requireDescription"].get("minBodyLines").is_some() {
        return Err(RENAMED.to_string());
    }
    let unknown = |what: String| match input["version"].as_str() {
        None | Some(UNVERSIONED | STYLE_VERSION) => what,
        // Likely new in the stated format, not a typo: the versions say to upgrade ascot.
        Some(version) => {
            format!("{what} in a style of format {version:?}; this ascot reads \"{STYLE_VERSION}\"")
        }
    };
    let style: Style =
        serde_json::from_value(input.clone()).map_err(|err| unknown(err.to_string()))?;
    // The generated types ignore keys they don't know; a misspelled one must not silently do
    // nothing, so compare against what was actually understood.
    let known = serde_json::to_value(&style).map_err(|err| err.to_string())?;
    if let Some(key) = unknown_key(&input, &known, "") {
        return Err(unknown(format!("unknown field `{key}`")));
    }
    validate(&style)?;
    Ok(style)
}

/// Why `style` can't be applied, if it can't: its format version isn't one this ascot reads, or
/// one of its values doesn't hold.
pub(crate) fn validate(style: &Style) -> Result<(), String> {
    check_version(&serde_json::json!(style.version))?;
    if style.indent.as_ref().is_some_and(|i| !is_indent(&i.unit)) {
        return Err("`indent.unit` must be spaces or a tab".to_string());
    }
    Ok(())
}

// `version` as the JSON holds it: null is a style without one, and a number is no version.
fn check_version(version: &Value) -> Result<(), String> {
    match version {
        Value::Null => Ok(()),
        Value::String(v) if v == UNVERSIONED || series(v) == series(STYLE_VERSION) => Ok(()),
        Value::String(_) => Err(format!(
            "this style is format {version}; this ascot reads \"{STYLE_VERSION}\""
        )),
        _ => Err(format!(
            "a style's `version` is a string, such as \"{STYLE_VERSION}\""
        )),
    }
}

// A version's series, which one ascot reads whole: the major part and, while that is 0, the
// minor part too, since before 1.0 a minor bump may break.
fn series(version: &str) -> (&str, Option<&str>) {
    let mut parts = version.split('.');
    let major = parts.next().unwrap_or_default();
    (major, parts.next().filter(|_| major == "0"))
}

/// Whether `unit` can indent a line: spaces or a tab, not nothing, which would make commands labels.
pub fn is_indent(unit: &str) -> bool {
    !unit.is_empty() && unit.chars().all(|ch| ch == ' ' || ch == '\t')
}

fn unknown_key(input: &Value, known: &Value, path: &str) -> Option<String> {
    let (Value::Object(input), Value::Object(known)) = (input, known) else {
        return None;
    };
    input.iter().find_map(|(key, value)| {
        let path = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        match known.get(key) {
            None => Some(path),
            Some(known) => unknown_key(value, known, &path),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kw(text: &str, full: &'static str, abbr: Option<&'static str>) -> KeywordUse {
        KeywordUse {
            kind: KeywordKind::Command,
            start: 0,
            text: text.to_string(),
            full,
            abbr,
        }
    }

    fn style(
        form: Option<KeywordForm>,
        case: Option<KeywordCase>,
    ) -> impl Fn(&KeywordUse) -> Option<String> {
        move |kw| expected(form, case, kw)
    }

    fn function(text: &str, full: &'static str, abbr: Option<&'static str>) -> KeywordUse {
        KeywordUse {
            kind: KeywordKind::Function,
            ..kw(text, full, abbr)
        }
    }

    #[test]
    fn form_alone_accepts_any_casing_and_suggests_the_documented_one() {
        let long = style(Some(KeywordForm::Long), None);
        assert_eq!(long(&kw("SET", "Set", Some("S"))), None);
        assert_eq!(long(&kw("s", "Set", Some("S"))).as_deref(), Some("Set"));
        let short = style(Some(KeywordForm::Short), None);
        assert_eq!(short(&kw("Set", "Set", Some("S"))).as_deref(), Some("S"));
        assert_eq!(short(&kw("while", "While", None)), None);
    }

    #[test]
    fn case_alone_keeps_the_form_written() {
        let lower = style(None, Some(KeywordCase::Lower));
        assert_eq!(lower(&kw("S", "Set", Some("S"))).as_deref(), Some("s"));
        assert_eq!(lower(&kw("set", "Set", Some("S"))), None);
        let pascal = style(None, Some(KeywordCase::Pascal));
        assert_eq!(
            pascal(&kw("tstart", "TStart", Some("Ts"))).as_deref(),
            Some("TStart")
        );
        assert_eq!(
            pascal(&kw("ts", "TStart", Some("Ts"))).as_deref(),
            Some("TS")
        );
    }

    #[test]
    fn pascal_spells_an_abbreviation_from_its_full_name() {
        let short = style(Some(KeywordForm::Short), Some(KeywordCase::Pascal));
        let expected = |text, full, abbr| short(&function(text, full, Some(abbr)));
        assert_eq!(expected("list", "List", "LI").as_deref(), Some("Li"));
        assert_eq!(
            expected("ListBuild", "ListBuild", "LB").as_deref(),
            Some("LB")
        );
        assert_eq!(
            expected("zdth", "ZDateTimeH", "ZDTH").as_deref(),
            Some("ZDTH")
        );
        assert_eq!(expected("ZIncr", "ZIncrement", "ZINCR"), None);
    }

    // `commandDo` for `do`.
    fn field(prefix: &str, name: &str) -> String {
        let (head, tail) = name.split_at(1);
        format!("{prefix}{}{tail}", head.to_ascii_uppercase())
    }

    fn fields_match(prefix: &str, names: &[String]) {
        let json: serde_json::Map<String, Value> = names
            .iter()
            .map(|name| (field(prefix, name), serde_json::json!({})))
            .collect();
        parse(&Value::Object(json).to_string()).expect("every name has a field");
        let Value::Object(fields) = serde_json::to_value(parse("{}").unwrap()).unwrap() else {
            unreachable!()
        };
        for name in fields.keys().filter_map(|key| named(key, prefix)) {
            assert!(names.contains(&name), "{name} names no {prefix}");
        }
    }

    #[test]
    fn unset_style_accepts_everything() {
        assert_eq!(expected(None, None, &kw("sEt", "Set", Some("S"))), None);
    }

    #[test]
    fn a_command_overrides_the_default_field_by_field() {
        let styles = KeywordStyles::new(
            &parse(r#"{"command": {"form": "long", "case": "pascal"}, "commandDo": {"form": "short"}}"#)
                .unwrap(),
        );
        assert_eq!(
            styles.expected(&kw("do", "Do", Some("D"))).as_deref(),
            Some("D")
        );
        assert_eq!(
            styles.expected(&kw("s", "Set", Some("S"))).as_deref(),
            Some("Set")
        );
        assert!(styles.allows_postcondition_on_argument("do"));
        let styles = KeywordStyles::new(
            &parse(r#"{"command": {"allowPostconditionOnArgument": false}, "commandDo": {"allowPostconditionOnArgument": true}}"#)
                .unwrap(),
        );
        assert!(styles.allows_postcondition_on_argument("do"));
        assert!(!styles.allows_postcondition_on_argument("goto"));
    }

    // The WIT's `command-<name>` fields and the grammar's command keywords must list the same
    // commands: one missing a field couldn't be styled on its own; a field without a command
    // would never apply.
    #[test]
    fn every_command_has_a_style_field_and_every_field_a_command() {
        use tygr_objectscript::cos::COMMAND_NAMES;
        let names: Vec<String> = COMMAND_NAMES
            .iter()
            .map(|(name, _)| *name)
            .filter(|name| name.chars().all(|ch| ch.is_ascii_alphabetic()) && name.len() > 1)
            .map(|name| name.to_ascii_lowercase())
            .collect();
        fields_match("command", &names);
    }

    // The functions with a spelling (`FUNCTION_KEYWORDS` and `SIMPLE_FUNCTIONS`) are exactly
    // those `FUNCTION_NAMES` lists, and the WIT has one field for each.
    #[test]
    fn every_function_has_a_style_field_and_every_field_a_function() {
        use tygr_objectscript::cos::{FUNCTION_KEYWORDS, FUNCTION_NAMES, SIMPLE_FUNCTIONS};
        let spelled: Vec<&str> = FUNCTION_KEYWORDS
            .iter()
            .map(|(full, _)| *full)
            .chain(SIMPLE_FUNCTIONS.iter().map(|f| f.names[0]))
            .collect();
        let abbreviations: Vec<&str> = FUNCTION_KEYWORDS
            .iter()
            .filter_map(|(_, abbr)| *abbr)
            .chain(
                SIMPLE_FUNCTIONS
                    .iter()
                    .filter_map(|f| f.names.get(1).copied()),
            )
            .collect();
        for name in FUNCTION_NAMES {
            assert!(
                spelled
                    .iter()
                    .chain(&abbreviations)
                    .any(|s| s.eq_ignore_ascii_case(name)),
                "{name} has no spelling"
            );
        }
        for name in &spelled {
            assert!(
                FUNCTION_NAMES.iter().any(|n| n.eq_ignore_ascii_case(name)),
                "{name} is missing from FUNCTION_NAMES"
            );
        }
        let names: Vec<String> = spelled.iter().map(|f| f.to_ascii_lowercase()).collect();
        fields_match("function", &names);
    }

    #[test]
    fn commands_and_functions_have_their_own_defaults() {
        let styles = KeywordStyles::new(
            &parse(
                r#"{"command": {"form": "short"}, "function": {"form": "long"}, "functionPiece": {"form": "short"}}"#,
            )
            .unwrap(),
        );
        let set = kw("Set", "Set", Some("S"));
        assert_eq!(styles.expected(&set).as_deref(), Some("S"));
        let length = function("L", "Length", Some("L"));
        assert_eq!(styles.expected(&length).as_deref(), Some("Length"));
        let piece = function("Piece", "Piece", Some("P"));
        assert_eq!(styles.expected(&piece).as_deref(), Some("P"));
    }

    #[test]
    fn parse_rejects_unknown_keys_and_values() {
        let err = parse(r#"{"command": {"from": "long"}}"#).unwrap_err();
        assert!(err.contains("unknown field `command.from`"), "{err}");
        let err = parse(r#"{"commandSett": {}}"#).unwrap_err();
        assert!(err.contains("unknown field `commandSett`"), "{err}");
        let err = parse(r#"{"command": {"form": "Long"}}"#).unwrap_err();
        assert!(
            err.contains("unknown variant `Long`, expected `long` or `short`"),
            "{err}"
        );
        let err = parse(r#"{"indent": {"unit": ""}}"#).unwrap_err();
        assert_eq!(err, "`indent.unit` must be spaces or a tab");
        assert!(parse("{}").is_ok());
    }

    #[test]
    fn parse_reads_its_own_series_or_no_version_and_refuses_another() {
        assert!(parse("{}").is_ok());
        for version in ["null", r#""0.0.0""#, r#""0.2.0""#, r#""0.2.4""#, r#""0.2""#] {
            let json = format!(r#"{{"version": {version}}}"#);
            assert!(parse(&json).is_ok(), "{json}");
        }
        // Whatever else the style holds: `rule` may be a key of the format it was written in.
        for version in ["0.1.0", "0.3.0", "0.0.1", "1.0", "1.0.0", "10.1.0", "", "0"] {
            let err = parse(&format!(r#"{{"version": "{version}", "rule": true}}"#)).unwrap_err();
            assert_eq!(
                err,
                format!(r#"this style is format "{version}"; this ascot reads "{STYLE_VERSION}""#)
            );
        }
        for version in ["0.2", "1", "true"] {
            let err = parse(&format!(r#"{{"version": {version}, "rule": true}}"#)).unwrap_err();
            assert_eq!(
                err,
                format!(r#"a style's `version` is a string, such as "{STYLE_VERSION}""#)
            );
        }
        // From 1.0 on, which `STYLE_VERSION` can't show yet, the major part alone is the series.
        assert_eq!(series("1.2.0"), series("1.7"));
    }

    #[test]
    fn an_unknown_key_or_value_names_both_versions_if_the_style_states_another() {
        for (rest, unknown) in [
            (r#""newRule": true"#, "unknown field `newRule`"),
            (
                r#""command": {"form": "medium"}"#,
                "unknown variant `medium`, expected `long` or `short`",
            ),
        ] {
            let refused = |version: &str| parse(&format!("{{{version}{rest}}}")).unwrap_err();
            assert_eq!(
                refused(r#""version": "0.2.4", "#),
                format!(
                    r#"{unknown} in a style of format "0.2.4"; this ascot reads "{STYLE_VERSION}""#
                )
            );
            // A line break in the stated version is printed escaped.
            assert!(refused(r#""version": "0.2.\n", "#).contains(r#"format "0.2.\n";"#));
            let own = format!(r#""version": "{STYLE_VERSION}", "#);
            let unversioned = format!(r#""version": "{UNVERSIONED}", "#);
            for version in ["", r#""version": null, "#, &unversioned, &own] {
                assert_eq!(refused(version), unknown, "{version}");
            }
        }
    }

    #[test]
    fn the_key_that_was_renamed_is_refused_by_its_new_name() {
        assert!(parse(r#"{"requireDescription": {"minBodyCommands": 5}}"#).is_ok());
        // Without a version, at this one, and beside the new key: never read as a synonym.
        for style in [
            r#"{"requireDescription": {"minBodyLines": 5}}"#,
            r#"{"version": "0.0.0", "requireDescription": {"minBodyLines": 5}}"#,
            r#"{"version": "0.2.0", "requireDescription": {"minBodyLines": 5}}"#,
            r#"{"requireDescription": {"minBodyLines": 5, "minBodyCommands": 5}}"#,
        ] {
            assert_eq!(parse(style).unwrap_err(), RENAMED, "{style}");
        }
        // The format that had the old key is refused as a whole.
        assert_eq!(
            parse(r#"{"version": "0.1.0", "requireDescription": {"minBodyLines": 5}}"#)
                .unwrap_err(),
            format!(r#"this style is format "0.1.0"; this ascot reads "{STYLE_VERSION}""#)
        );
    }

    #[test]
    fn the_preset_is_written_for_this_version() {
        let preset = parse(crate::reference::STYLE_PRESET).unwrap();
        assert_eq!(preset.version.as_deref(), Some(STYLE_VERSION));
    }
}
