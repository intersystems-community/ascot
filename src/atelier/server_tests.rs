//! What ascot guarantees about the server behind an `Atelier`, where what it holds of it is
//! validated: bindings/js/README.md states each property in full, for a host. Here each has
//! the module of its name, tested against a fake server whose classes and documents a test
//! changes and which lists the requests made of it; tests/iris.rs shows them on a live one.
//!
//! 1. `current_answers`: a call that reads a check answers from what the server holds during
//!    that call: a copy ascot held from an earlier call is asked about first.
//! 2. `whole_classes`: a class is read between two readings of its state, and taken only if
//!    they agree and no compile is writing the class's own members.
//! 3. `followed_changes`: a document that used what has changed on the server is checked
//!    again at its next call, unedited; so is one whose lookup failed, once the server answers.
//! 4. `not_gone_while_compiling`: a class held is gone only if its definition is too, a
//!    document only if a second request has none either.
//! 5. `bounded_asking`: with nothing changed a call asks one query for all the classes, one
//!    conditional request for each document and each SQL name again; no name twice, and none
//!    that a source ahead of the server answers.
//! 6. `failure`: a request that fails changes nothing held, and a second ends the call's
//!    validation; what could not be looked up is taken on trust, and asked about again.
//! 7. `native_builds`: an answer is held for an hour, and nothing is validated.

use std::sync::Arc;

use super::*;
use crate::bindings::GuestWorkspace;
use crate::tests::assert_clean;
use crate::{DocDetails, Workspace, bindings, style};

// A server whose classes and documents a test changes; it lists the requests made of it.
#[derive(Default)]
struct FakeServer {
    // By name: `TimeChanged` and the class methods.
    classes: Mutex<HashMap<String, (String, Vec<&'static str>)>>,
    // By name: the definition's `TimeChanged`, and whether the class's last compile failed.
    definitions: Mutex<HashMap<String, (String, bool)>>,
    // By document name: `ts` and the text.
    docs: Mutex<HashMap<String, (String, String)>>,
    // By `SCHEMA.NAME`: the class projected as the table, or declaring the procedure.
    tables: Mutex<HashMap<String, String>>,
    // How many more readings of a class's members a compile of the class follows, and a save.
    compiles: AtomicU64,
    saves: AtomicU64,
    // By name: how many of the class's methods the compile under way has written so far.
    written: Mutex<HashMap<String, usize>>,
    // By name: how many more answers are right, and how many after them say there is no such
    // document, or no row of such a class.
    gone: Mutex<HashMap<String, (u64, u64)>>,
    requests: Mutex<Vec<String>>,
    down: AtomicBool,
    // The requests that fail as all do when it is down: those that start with one of these.
    failing: Mutex<Vec<String>>,
}

impl FakeServer {
    // The lookups through this server, validated at each request.
    fn context(self: &std::sync::Arc<Self>) -> AtelierContext {
        AtelierContext::validating(self.clone())
    }

    fn class(&self, name: &str, version: &str, methods: &[&'static str]) {
        let class = (version.to_string(), methods.to_vec());
        self.classes.lock().unwrap().insert(name.to_string(), class);
    }

    fn doc(&self, name: &str, version: &str, text: &str) {
        let doc = (version.to_string(), text.to_string());
        self.docs.lock().unwrap().insert(name.to_string(), doc);
    }

    fn table(&self, name: &str, class: &str) {
        let mut tables = self.tables.lock().unwrap();
        tables.insert(name.to_string(), class.to_string());
    }

    fn remove(&self, name: &str) {
        self.classes.lock().unwrap().remove(name);
        self.docs.lock().unwrap().remove(name);
        self.tables.lock().unwrap().remove(name);
    }

    // The next `answers` about `name` say there is none, as IRIS does while it compiles or saves.
    fn gone(&self, name: &str, answers: u64) {
        self.gone_after(0, name, answers);
    }

    // The same once `right` more answers about it are given.
    fn gone_after(&self, right: u64, name: &str, answers: u64) {
        let mut gone = self.gone.lock().unwrap();
        gone.insert(name.to_string(), (right, answers));
    }

    fn down(&self, down: bool) {
        self.down.store(down, Ordering::Relaxed);
    }

    fn failing(&self, requests: &[&str]) {
        let failing = requests.iter().map(|request| request.to_string());
        *self.failing.lock().unwrap() = failing.collect();
    }

    // `name`'s definition was saved at `version`, and its last compile `failed` or not. A
    // compile gives the class that `TimeChanged` until it has written the class's own members.
    fn saved(&self, name: &str, version: &str, failed: bool) {
        let mut definitions = self.definitions.lock().unwrap();
        definitions.insert(name.to_string(), (version.to_string(), failed));
    }

    // A compile of the class follows each of the next `readings` of a class's members.
    fn compile_during(&self, readings: u64) {
        self.compiles.store(readings, Ordering::Relaxed);
    }

    // A save of the class follows each of the next `readings` of a class's members.
    fn save_during(&self, readings: u64) {
        self.saves.store(readings, Ordering::Relaxed);
    }

    // A compile has written `methods` of the class's methods, and writes one more after each
    // reading of its members, all under one `TimeChanged`.
    fn writing(&self, name: &str, methods: usize) {
        let mut written = self.written.lock().unwrap();
        written.insert(name.to_string(), methods);
    }

    // The requests made since this was last asked.
    fn requests(&self) -> Vec<String> {
        std::mem::take(&mut self.requests.lock().unwrap())
    }

    fn request(&self, request: String) -> Result<(), String> {
        let failing = self.failing.lock().unwrap();
        let fails = self.down.load(Ordering::Relaxed)
            || failing.iter().any(|start| request.starts_with(start));
        self.requests.lock().unwrap().push(request);
        if fails {
            return Err("down".to_string());
        }
        Ok(())
    }

    fn is_gone(&self, name: &str) -> bool {
        let mut gone = self.gone.lock().unwrap();
        let (right, answers) = gone.entry(name.to_string()).or_default();
        let is_gone = *right == 0 && *answers > 0;
        match *right {
            0 => *answers = answers.saturating_sub(1),
            _ => *right -= 1,
        }
        is_gone
    }
}

impl Atelier for std::sync::Arc<FakeServer> {
    fn query(&self, sql: &str, params: &[&str]) -> Result<String, String> {
        use serde_json::json;
        let name = params[0];
        let mut classes = self.classes.lock().unwrap();
        let mut definitions = self.definitions.lock().unwrap();
        let mut written = self.written.lock().unwrap();
        let one = |row: Option<Value>| row.into_iter().collect::<Vec<_>>();
        let (request, rows) = if sql.starts_with("SELECT TimeChanged,") {
            let state = |(version, methods): &(String, Vec<&str>)| {
                let members = written.get(name).map_or(methods.len(), |written| *written);
                let (defined, failed) = definitions.get(name).cloned().unwrap_or_default();
                let error = if failed { "0 failed" } else { "" };
                json!({
                    "TimeChanged": version, "Defined": defined, "ClassCompileError": error,
                    "Members": members,
                })
            };
            let class = classes.get(name).filter(|_| !self.is_gone(name));
            (format!("state {name}"), one(class.map(state)))
        } else if sql.starts_with("SELECT Name, TimeChanged") {
            let version = |name: &&str| {
                let (version, _) = classes.get(*name).filter(|_| !self.is_gone(name))?;
                Some(json!({"Name": name, "TimeChanged": version}))
            };
            // A class has one row, however often the list names it.
            let names: BTreeSet<&str> = params.iter().copied().collect();
            let rows = names.iter().filter_map(version).collect();
            (format!("versions {}", params.join(",")), rows)
        } else if sql.contains("FROM %Dictionary.CompiledClass WHERE Name") {
            let row = json!({"Name": name, "ClassType": "persistent"});
            (format!("class {name}"), one(classes.get(name).map(|_| row)))
        } else if sql.contains("FROM %Dictionary.ClassDefinition") {
            let row = classes.get(name).map(|_| json!({"Name": name}));
            (format!("defined {name}"), one(row))
        } else if sql.contains("FROM %Dictionary.CompiledMethod WHERE Parent") {
            let row = |method: &&str| {
                json!({
                    "Parent": name, "Name": method, "MemberType": "method", "Description": "",
                    "FormalSpec": "", "ReturnType": "", "ClassMethod": 1, "Deprecated": 0,
                    "SqlProc": 1, "SqlName": method,
                })
            };
            let mut methods = classes
                .get(name)
                .map_or(vec![], |(_, methods)| methods.clone());
            if let Some(written) = written.get_mut(name).filter(|n| **n < methods.len()) {
                methods.truncate(*written);
                *written += 1;
            }
            let left = self.compiles.load(Ordering::Relaxed);
            if let (true, Some((version, _))) = (left > 0, classes.get_mut(name)) {
                self.compiles.store(left - 1, Ordering::Relaxed);
                version.push('+');
            }
            let left = self.saves.load(Ordering::Relaxed);
            if left > 0 {
                self.saves.store(left - 1, Ordering::Relaxed);
                definitions.entry(name.to_string()).or_default().0.push('+');
            }
            (format!("members {name}"), methods.iter().map(row).collect())
        } else if sql.contains("%SQLUPPER(SqlTableName)") || sql.contains("m.SqlProc = 1") {
            let kind = if sql.contains("SqlProc") {
                "proc"
            } else {
                "table"
            };
            let table = format!("{name}.{}", params[1]).to_ascii_uppercase();
            let class = self.tables.lock().unwrap().get(&table).cloned();
            let class = class.filter(|class| !self.is_gone(class));
            let row = class.map(|class| json!({"Name": class}));
            (format!("{kind} {name}.{}", params[1]), one(row))
        } else if sql.contains("StudioOpenDialog") {
            let exists = self.docs.lock().unwrap().contains_key(name);
            (
                format!("obj {name}"),
                one(exists.then(|| json!({"Name": name}))),
            )
        } else {
            (format!("rows {name}"), vec![])
        };
        self.request(request)?;
        Ok(Value::Array(rows).to_string())
    }

    fn get_doc(&self, name: &str, version: Option<&str>) -> Result<Doc, String> {
        self.request(match version {
            Some(version) => format!("doc {name} @{version}"),
            None => format!("doc {name}"),
        })?;
        let gone = self.is_gone(name);
        let docs = self.docs.lock().unwrap();
        Ok(match docs.get(name).filter(|_| !gone) {
            None => Doc::Absent,
            Some((ts, _)) if version == Some(ts) => Doc::Unchanged,
            Some((ts, text)) => Doc::Content(DocText {
                text: text.clone(),
                version: ts.clone(),
            }),
        })
    }
}

// A server and the lookups through it, for what the context itself asks and answers.
fn lookups() -> (Arc<FakeServer>, AtelierContext) {
    let server = Arc::new(FakeServer::default());
    let iris = server.context();
    (server, iris)
}

fn methods(iris: &dyn IrisContext, cls: &str) -> Vec<String> {
    let cls = iris.get_cls(cls).unwrap();
    cls.map_or(vec![], |cls| {
        cls.members.into_iter().map(|member| member.name).collect()
    })
}

// What reading a class asks: its rows, between two readings of its state.
fn reading(cls: &str) -> Vec<String> {
    let requests = ["state", "class", "members", "rows", "rows", "state"];
    (requests.iter())
        .map(|request| format!("{request} {cls}"))
        .collect()
}

fn include(name: &str, define: &str) -> String {
    format!("ROUTINE {name} [Type=INC]\n#define {define}\n")
}

// A workspace over a server whose documents a test changes while nobody edits the workspace's.
fn served(docs: &[(&str, &str)]) -> (Arc<FakeServer>, Workspace) {
    let server = Arc::new(FakeServer::default());
    let workspace = Workspace::native(Some(Box::new(server.context())), None);
    for (uri, text) in docs {
        workspace.open(uri.to_string(), text.to_string());
    }
    (server, workspace)
}

fn messages(workspace: &Workspace, uri: &str) -> Vec<String> {
    let diagnostics = workspace.diagnostics(uri.to_string());
    diagnostics.into_iter().map(|d| d.message).collect()
}

fn has_check(workspace: &Workspace, uri: &str) -> bool {
    let this = workspace.borrow();
    let details = &this.doc(uri).unwrap().borrow().details;
    matches!(
        details,
        Some(Ok(DocDetails::Cls(_, Some(_)) | DocDetails::Rtn(_, Some(_))))
    )
}

// A routine calling `Foo` of each of the server's classes `Lib.C1` to `Lib.C30`.
fn thirty_classes(server: &FakeServer, name: &str, includes: &str) -> String {
    let calls: String = (1..=30)
        .map(|i| {
            server.class(&format!("Lib.C{i}"), "v1", &["Foo"]);
            format!("\tDo ##class(Lib.C{i}).Foo()\n")
        })
        .collect();
    format!("ROUTINE {name}\n{includes}{calls}\tQuit\n")
}

// The server's include file `Macros`, defining `WITH`: another text at each version.
fn with(server: &FakeServer, version: &str, with: u8) {
    let text = format!("ROUTINE Macros [Type=INC]\n#define WITH {with}\n#define {version}\n");
    server.doc("Macros.inc", version, &text);
}

// A routine whose label `Foo` is there if the server's `WITH` is 1.
const UTIL: &str = "ROUTINE Util\n#include Macros\n#if $$$WITH\nFoo()\n\tQuit\n#endif\n";

const NO_LABEL: [&str; 1] = ["Cannot find label 'Foo' in routine 'Util'"];

mod current_answers {
    use super::*;

    // Each is called after the server changed, and asks with the version the call before it met.
    #[test]
    fn every_call_that_reads_a_check_or_an_expansion_is_a_request() {
        let server = Arc::new(FakeServer::default());
        let style = style::parse(r#"{"command": {"form": "long"}}"#).unwrap();
        let workspace = Workspace::native(Some(Box::new(server.context())), Some(style));
        let text = "ROUTINE Use\n#include Macros\n\tDo ##class(Lib.A).Foo()\n\tQuit\n";
        workspace.open("Use.mac".to_string(), text.to_string());
        server.class("Lib.A", "v1", &["Foo"]);
        let uri = || "Use.mac".to_string();
        let at = bindings::Position {
            line: 2,
            character: 20,
        };
        let range = bindings::Range { start: at, end: at };
        let calls: [(&dyn Fn(), bool); 8] = [
            (&|| drop(workspace.diagnostics(uri())), true),
            (&|| drop(workspace.inlay_hint(uri(), range)), true),
            (&|| drop(workspace.code_actions(uri(), range)), true),
            (&|| drop(workspace.definition(uri(), at)), true),
            (&|| drop(workspace.references(uri(), at, false)), true),
            (&|| drop(workspace.hover(uri(), at)), true),
            (&|| drop(workspace.document_symbol(uri())), false),
            (&|| drop(workspace.workspace_symbol(String::new())), false),
        ];
        with(&server, "t0", 1);
        assert_clean(&workspace, "Use.mac");
        server.requests();
        for (i, (call, reads_check)) in calls.iter().enumerate() {
            with(&server, &format!("t{}", i + 1), 1);
            call();
            let mut asked = server.requests();
            asked.sort();
            let class = reads_check.then(|| "versions Lib.A".to_string());
            let asks = [Some(format!("doc Macros.inc @t{i}")), class];
            assert_eq!(asked, asks.into_iter().flatten().collect::<Vec<_>>());
        }
    }

    // The background checking is a request as well: what it checks, it validates.
    #[test]
    fn process_docs_asks_about_what_its_document_took_from_the_server() {
        let text = "ROUTINE Use\n\tDo ##class(Lib.A).Foo()\n\tQuit\n";
        let (server, workspace) = served(&[("Use.mac", text)]);
        server.class("Lib.A", "v1", &["Foo"]);
        assert_clean(&workspace, "Use.mac");
        server.requests();
        server.class("Lib.A", "v2", &["Bar"]);
        // The check goes, and the class stays held as it was.
        workspace.set_inlay_hints(Default::default());
        assert_eq!(workspace.process_docs(1).processed, 1);
        let asked = server.requests();
        assert_eq!(asked.len(), 1 + 6, "{asked:?}");
        assert_eq!(asked[0], "versions Lib.A");
        // The check it made met the class as it is now: the next call reads nothing again.
        let no_method = ["Cannot find member 'Foo' in Class 'Lib.A'; did you mean: Bar?"];
        assert_eq!(messages(&workspace, "Use.mac"), no_method);
        assert_eq!(server.requests(), ["versions Lib.A"]);
    }

    // The server has changed since the check, which each of them leaves as it is.
    #[test]
    fn a_call_that_reads_no_check_asks_the_server_nothing() {
        let text = "ROUTINE Use\n#include Macros\n\tDo ##class(Lib.A).Foo()\n\tQuit\n";
        let (server, workspace) = served(&[("Use.mac", text)]);
        server.class("Lib.A", "v1", &["Foo"]);
        with(&server, "t1", 1);
        assert_clean(&workspace, "Use.mac");
        server.requests();
        server.class("Lib.A", "v2", &["Bar"]);
        with(&server, "t2", 1);
        let options = bindings::FormattingOptions {
            tab_size: 4,
            insert_spaces: false,
        };
        workspace.format("Use.mac".to_string(), options);
        workspace.query_cls("Lib".to_string());
        workspace.query_mem("Lib.A".to_string(), String::new());
        workspace.set_style(None).unwrap();
        workspace.set_inlay_hints(bindings::InlayHintOptions::default());
        workspace.set_diagnostics(vec![]).unwrap();
        workspace.open("Use.mac".to_string(), format!("{text}\n"));
        workspace.close("Use.mac".to_string());
        assert!(server.requests().is_empty());
    }

    // The workspace keeps a server include parsed, so no lookup validates it for its next user.
    #[test]
    fn a_first_check_validates_the_server_include_the_workspace_already_holds() {
        let uses = |name: &str, used: &str| {
            format!("ROUTINE {name}\n#include Macros\n\tWrite $$${used}\n\tQuit\n")
        };
        let (server, workspace) = served(&[("One.mac", &uses("One", "A"))]);
        let inc = |version: &str, defines: &str| {
            let text = format!("ROUTINE Macros [Type=INC]\n{defines}");
            server.doc("Macros.inc", version, &text);
        };
        inc("t1", "#define A 1\n");
        assert_clean(&workspace, "One.mac");
        inc("t2", "#define A 1\n#define B 2\n");
        workspace.open("Two.mac".to_string(), uses("Two", "B"));
        assert_clean(&workspace, "Two.mac");
    }

    // No call answers from a copy held that it has not validated, of whatever kind.
    #[test]
    fn a_first_check_validates_the_routine_and_the_table_it_met_as_they_were_held() {
        let class = |name: &str| {
            format!(
                "Class Demo.{name} {{\nClassMethod M() {{\n do Foo^Far()\n &sql(DELETE FROM Lib.Thing)\n}}\n}}\n"
            )
        };
        let (server, workspace) = served(&[("One.cls", &class("One"))]);
        server.doc("Far.mac", "t1", "ROUTINE Far\nFoo()\n\tQuit\n");
        server.class("Lib.A", "v1", &[]);
        server.table("LIB.THING", "Lib.A");
        assert_clean(&workspace, "One.cls");
        server.doc("Far.mac", "t2", "ROUTINE Far\nBar()\n\tQuit\n");
        server.remove("LIB.THING");
        workspace.open("Two.cls".to_string(), class("Two"));
        let messages = messages(&workspace, "Two.cls");
        assert_eq!(messages[0], "Cannot find label 'Foo' in routine 'Far'");
        assert!(messages[1].contains("Lib.Thing"), "{messages:?}");
    }

    // The scenario: `A` drops its `#include` once the include changed, `X1` meets the next
    // text, and `X2`, the same class, the one after, with `Util` expanded for `X1` still.
    #[test]
    fn a_check_keeps_no_expansion_made_of_an_include_since_changed() {
        let (server, workspace) = served(&[
            ("A.mac", "ROUTINE A\n#include Macros\n\tQuit\n"),
            ("Util.mac", UTIL),
        ]);
        let class = |name: &str| {
            format!(
                "Include Macros\nClass Demo.{name} {{\nClassMethod M() {{\n do Foo^Util()\n}}\n}}\n"
            )
        };
        with(&server, "t1", 1);
        assert_clean(&workspace, "A.mac");
        with(&server, "t2", 1);
        workspace.open("A.mac".to_string(), "ROUTINE A\n\tQuit\n".to_string());
        assert_clean(&workspace, "A.mac");
        with(&server, "t3", 1);
        workspace.open("X1.cls".to_string(), class("X1"));
        assert_clean(&workspace, "X1.cls");
        with(&server, "t4", 0);
        workspace.open("X2.cls".to_string(), class("X2"));
        assert_eq!(messages(&workspace, "X2.cls"), NO_LABEL);
        assert_eq!(messages(&workspace, "X1.cls"), NO_LABEL);
    }

    // Each include file is held for a routine of its own; then the first includes the second,
    // and that one the third, where `WITH` is no longer 1.
    #[test]
    fn an_outline_validates_the_include_files_its_include_files_come_to_include() {
        let (server, workspace) = served(&[("Util.mac", UTIL)]);
        let inc = |name: &str, version: &str, line: &str| {
            let text = format!("ROUTINE {name} [Type=INC]\n{line}\n");
            server.doc(&format!("{name}.inc"), version, &text);
        };
        inc("Macros", "t1", "#define WITH 1");
        inc("Two", "t1", "#define WITH 1");
        inc("Three", "t1", "#define WITH 1");
        for name in ["Two", "Three"] {
            let text = format!("ROUTINE Has{name}\n#include {name}\n\tQuit\n");
            workspace.open(format!("Has{name}.mac"), text);
            assert_clean(&workspace, &format!("Has{name}.mac"));
        }
        let labels = || {
            let symbol = workspace.document_symbol("Util.mac".to_string()).unwrap();
            symbol.members.len()
        };
        assert_eq!(labels(), 1);
        inc("Macros", "t2", "#include Two");
        inc("Two", "t2", "#include Three");
        inc("Three", "t2", "#define WITH 0");
        assert_eq!(labels(), 0);
    }
}

mod whole_classes {
    use super::*;

    #[test]
    fn a_class_compiled_while_it_is_read_is_read_again_three_times_at_most() {
        let (server, iris) = lookups();
        let names = ["Lib.A", "Lib.B"].map(|name| (DocKind::Cls, name.to_string()));
        server.class("Lib.A", "v1", &["Foo"]);
        server.compile_during(2);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert_eq!(server.requests().len(), 3 * 6);
        // The third reading in vain is the failure of a class not held, asked about again.
        server.class("Lib.B", "v1", &["Foo"]);
        server.compile_during(3);
        let kept_changing = "it kept changing while it was read";
        assert_eq!(iris.get_cls("Lib.B").unwrap_err(), kept_changing);
        assert_eq!(server.requests().len(), 3 * 6);
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[1..]);
        assert_eq!(methods(&iris, "Lib.B"), ["Foo"]);
        // One held keeps its copy and its version to the next request, and stops nothing else.
        server.class("Lib.A", "v2", &["Bar"]);
        server.class("Lib.B", "v2", &["Bar"]);
        server.compile_during(3);
        server.requests();
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[1..]);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert_eq!(methods(&iris, "Lib.B"), ["Bar"]);
        assert_eq!(server.requests().len(), 1 + 3 * 6 + 6);
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[..1]);
        assert_eq!(methods(&iris, "Lib.A"), ["Bar"]);
    }

    // The compile sets `TimeChanged` once, then writes the methods one after another.
    #[test]
    fn a_class_whose_members_are_being_written_is_read_again() {
        let (server, iris) = lookups();
        server.class("Lib.A", "v1", &["Foo", "Bar"]);
        server.writing("Lib.A", 1);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo", "Bar"]);
        let twice = [reading("Lib.A"), reading("Lib.A")].concat();
        assert_eq!(server.requests(), twice);
        // Three readings in vain are the failure a class that keeps being compiled is.
        server.class("Lib.B", "v1", &["Foo", "Bar", "Baz", "Qux"]);
        server.writing("Lib.B", 1);
        let kept_changing = "it kept changing while it was read";
        assert_eq!(iris.get_cls("Lib.B").unwrap_err(), kept_changing);
        assert_eq!(server.requests().len(), 3 * 6);
    }

    // The compile writes the class's own members under the definition's `TimeChanged`.
    #[test]
    fn a_class_whose_own_members_a_compile_is_writing_is_not_taken() {
        let (server, iris) = lookups();
        let name = [(DocKind::Cls, "Lib.A".to_string())];
        server.saved("Lib.A", "saved", false);
        server.class("Lib.A", "saved", &["Foo"]);
        let kept_changing = "it kept changing while it was read";
        assert_eq!(iris.get_cls("Lib.A").unwrap_err(), kept_changing);
        assert_eq!(server.requests(), ["state Lib.A"; 3]);
        server.class("Lib.A", "v1", &["Foo", "Bar"]);
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo", "Bar"]);
        // One held keeps its copy while the next compile writes it.
        server.class("Lib.A", "saved", &["Foo"]);
        server.requests();
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(methods(&iris, "Lib.A"), ["Foo", "Bar"]);
        assert_eq!(server.requests()[1..], ["state Lib.A"; 3]);
    }

    // It has its definition's `TimeChanged` too, and the compile's error.
    #[test]
    fn a_class_whose_compile_failed_is_taken_as_the_compile_left_it() {
        let (server, iris) = lookups();
        server.saved("Lib.A", "saved", true);
        server.class("Lib.A", "saved", &["Foo"]);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert_eq!(server.requests(), reading("Lib.A"));
    }

    // The save changes the definition's `TimeChanged`, and what some columns answer.
    #[test]
    fn a_class_saved_while_it_is_read_is_read_again() {
        let (server, iris) = lookups();
        server.class("Lib.A", "v1", &["Foo"]);
        server.save_during(1);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        let twice = [reading("Lib.A"), reading("Lib.A")].concat();
        assert_eq!(server.requests(), twice);
    }
}

mod followed_changes {
    use super::*;

    #[test]
    fn a_class_changed_on_the_server_is_checked_against_again() {
        let (server, workspace) = served(&[
            (
                "Use.cls",
                "Class Demo.Use {\nClassMethod M() {\n do ##class(Lib.A).Foo()\n}\n}\n",
            ),
            ("Other.cls", "Class Demo.Other {\nClassMethod M() {\n}\n}\n"),
        ]);
        server.class("Lib.A", "v1", &["Foo"]);
        assert_clean(&workspace, "Use.cls");
        assert_clean(&workspace, "Other.cls");
        // The next call finds the change in the document nobody edited; one that never used
        // the class keeps its check.
        server.class("Lib.A", "v2", &["Bar"]);
        let no_method = ["Cannot find member 'Foo' in Class 'Lib.A'; did you mean: Bar?"];
        assert_eq!(messages(&workspace, "Use.cls"), no_method);
        assert!(has_check(&workspace, "Other.cls"));
        server.remove("Lib.A");
        let no_class = ["Cannot find class 'Lib.A' in the workspace or on the IRIS instance"];
        assert_eq!(messages(&workspace, "Use.cls"), no_class);
        server.class("Lib.A", "v3", &["Foo"]);
        assert_clean(&workspace, "Use.cls");
        // A compile that changes nothing leaves the check standing.
        server.class("Lib.A", "v4", &["Foo"]);
        workspace.begin_request();
        workspace.borrow().refresh(["Use.cls"], false);
        assert!(has_check(&workspace, "Use.cls"));
    }

    #[test]
    fn a_change_a_first_check_finds_stales_the_documents_checked_before_it() {
        let uses = |name: &str, method: &str| {
            format!("ROUTINE {name}\n\tDo ##class(Lib.A).{method}()\n\tQuit\n")
        };
        let (server, workspace) = served(&[("Old.mac", &uses("Old", "Foo"))]);
        server.class("Lib.A", "v1", &["Foo"]);
        assert_clean(&workspace, "Old.mac");
        server.class("Lib.A", "v2", &["Bar"]);
        workspace.open("New.mac".to_string(), uses("New", "Bar"));
        assert_clean(&workspace, "New.mac");
        assert!(has_check(&workspace, "New.mac"));
        assert!(!has_check(&workspace, "Old.mac"));
        assert_eq!(messages(&workspace, "Old.mac").len(), 1);
    }

    #[test]
    fn an_include_changed_on_the_server_is_expanded_again() {
        let (server, workspace) = served(&[
            (
                "Main.mac",
                "ROUTINE Main\n#include Macros\n\tWrite $$$GREETING\n\tQuit\n",
            ),
            (
                "Use.cls",
                "Include Macros\nClass Demo.Use {\nClassMethod M() {\n write $$$GREETING\n}\n}\n",
            ),
            (
                "Body.cls",
                "Class Demo.Body {\nClassMethod M() {\n#include Macros\n write $$$GREETING\n}\n}\n",
            ),
        ]);
        let inc = |version: &str, define: &str| {
            let text = format!("ROUTINE Macros [Type=INC]\n#define {define}\n");
            server.doc("Macros.inc", version, &text);
        };
        let uris = ["Main.mac", "Use.cls", "Body.cls"];
        inc("t1", "GREETING \"hi\"");
        for uri in uris {
            assert_clean(&workspace, uri);
        }
        inc("t2", "OTHER 1");
        for uri in uris {
            let messages = messages(&workspace, uri);
            let undefined = |m: &String| m.contains("GREETING");
            assert!(messages.iter().any(undefined), "{messages:?}");
        }
        server.remove("Macros.inc");
        for uri in uris {
            let messages = messages(&workspace, uri);
            let missing = |m: &String| m.contains("Cannot find include file 'Macros'");
            assert!(messages.iter().any(missing), "{messages:?}");
        }
        inc("t3", "GREETING \"hi\"");
        for uri in uris {
            assert_clean(&workspace, uri);
        }
    }

    // What every class includes is expanded once for all of them.
    #[test]
    fn an_implicit_include_changed_on_the_server_reaches_the_classes() {
        let text = "Class Demo.Use {\nClassMethod M() {\n write $$$GREETING\n}\n}\n";
        let (server, workspace) = served(&[("Use.cls", text)]);
        let inc = |version: &str, define: &str| {
            let text = format!("ROUTINE %systemInclude [Type=INC]\n#define {define}\n");
            server.doc("%systemInclude.inc", version, &text);
        };
        inc("t1", "OTHER 1");
        assert_eq!(messages(&workspace, "Use.cls").len(), 1);
        inc("t2", "GREETING \"hi\"");
        assert_clean(&workspace, "Use.cls");
    }

    // The labels of a workspace routine are its expansion's, which a server include goes into.
    #[test]
    fn an_include_changed_on_the_server_reaches_who_calls_its_includers_labels() {
        let (server, workspace) = served(&[
            ("Util.mac", UTIL),
            ("Main.mac", "ROUTINE Main\n\tDo Foo^Util()\n\tQuit\n"),
        ]);
        let labels = || {
            let symbol = workspace.document_symbol("Util.mac".to_string()).unwrap();
            let labels = symbol.members.into_iter().map(|label| label.name);
            labels.collect::<Vec<_>>()
        };
        with(&server, "t1", 1);
        assert_clean(&workspace, "Main.mac");
        assert_eq!(labels(), ["Foo"]);
        with(&server, "t2", 0);
        assert_eq!(messages(&workspace, "Main.mac"), NO_LABEL);
        // The outline is the expansion's too, reached without a check.
        with(&server, "t3", 1);
        assert_eq!(labels(), ["Foo"]);
        assert_clean(&workspace, "Main.mac");
    }

    // Without what the include defines the routine does not parse, and has no expansion.
    #[test]
    fn a_routine_whose_expansion_failed_is_expanded_again_once_its_include_changes() {
        let main = [(
            "Main.mac",
            "ROUTINE Main\n#include Macros\n\t$$$SAY \"hi\"\n\tQuit\n",
        )];
        let inc = |server: &FakeServer, version: &str, say: &str| {
            let text = format!("ROUTINE Macros [Type=INC]\n#define SAY {say}\n");
            server.doc("Macros.inc", version, &text);
        };
        // The include is not there, then is; breaks the routine, then is mended.
        let (server, workspace) = served(&main);
        let missing = messages(&workspace, "Main.mac");
        assert!(missing[0].starts_with("Cannot find include"), "{missing:?}");
        inc(&server, "t1", "Write");
        assert_clean(&workspace, "Main.mac");
        inc(&server, "t2", ")))(");
        assert!(workspace.document_symbol("Main.mac".to_string()).is_none());
        assert_eq!(messages(&workspace, "Main.mac").len(), 1);
        inc(&server, "t3", "Write");
        assert!(workspace.document_symbol("Main.mac".to_string()).is_some());
        assert_clean(&workspace, "Main.mac");
        // The server fails at the first call, then answers.
        let (server, workspace) = served(&main);
        inc(&server, "t1", "Write");
        server.down(true);
        let on_trust = messages(&workspace, "Main.mac");
        assert!(on_trust[0].contains("taken on trust"), "{on_trust:?}");
        server.down(false);
        assert_clean(&workspace, "Main.mac");
        // A first expansion meets the text held for another routine, mended since.
        let (server, workspace) = served(&[("One.mac", "ROUTINE One\n#include Macros\n\tQuit\n")]);
        inc(&server, "t1", ")))(");
        assert_clean(&workspace, "One.mac");
        inc(&server, "t2", "Write");
        workspace.open("Main.mac".to_string(), main[0].1.to_string());
        assert_clean(&workspace, "Main.mac");
        // The workspace's own include, broken and mended.
        let workspace = Workspace::native(None, None);
        workspace.open("Main.mac".to_string(), main[0].1.to_string());
        for (say, clean) in [(")))(", false), ("Write", true)] {
            let text = format!("ROUTINE Macros [Type=INC]\n#define SAY {say}\n");
            workspace.open("Macros.inc".to_string(), text);
            assert_eq!(messages(&workspace, "Main.mac").is_empty(), clean);
        }
    }

    #[test]
    fn a_routine_changed_on_the_server_has_its_labels_read_again() {
        let (server, workspace) =
            served(&[("Main.mac", "ROUTINE Main\n\tDo Foo^Util()\n\tQuit\n")]);
        server.doc("Util.mac", "t1", "ROUTINE Util\nFoo()\n\tQuit\n");
        assert_clean(&workspace, "Main.mac");
        server.doc("Util.mac", "t2", "ROUTINE Util\nBar()\n\tQuit\n");
        assert_eq!(messages(&workspace, "Main.mac"), NO_LABEL);
        server.remove("Util.mac");
        let messages = messages(&workspace, "Main.mac");
        assert!(messages[0].contains("'Util'"), "{messages:?}");
        assert_ne!(messages, NO_LABEL);
    }

    #[test]
    fn a_routine_changes_with_its_labels_not_with_its_text() {
        let (server, iris) = lookups();
        let name = [(DocKind::Rtn, "Util".to_string())];
        let labels = || {
            let routine = iris.get_rtn("Util").unwrap()?;
            let labels = routine.labels.unwrap_or_default();
            Some(labels.into_iter().map(|l| l.name).collect::<Vec<_>>())
        };
        server.doc("Util.mac", "t1", "ROUTINE Util\nFoo(a)\n Quit\n");
        assert_eq!(labels().unwrap(), ["Foo"]);
        assert_eq!(server.requests(), ["doc Util.int", "doc Util.mac"]);
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), ["doc Util.int", "doc Util.mac @t1"]);
        // Another body under the same labels is no change to who calls them.
        server.doc("Util.mac", "t2", "ROUTINE Util\nFoo(a)\n Quit 1\n");
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), ["doc Util.int", "doc Util.mac @t1"]);
        // The labels are read from a text once: a mark on those held stays while the text does.
        iris.rtn_cache.lock().unwrap().get_mut("Util").unwrap().1 = Some(RoutineInfo::default());
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(labels().unwrap(), [""; 0]);
        server.doc("Util.mac", "t3", "ROUTINE Util\nBar(a)\n Quit\n");
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(labels().unwrap(), ["Bar"]);
        // Without source, its OBJ says whether it exists: asked again, having no version.
        server.remove("Util.mac");
        server.doc("Util.obj", "", "");
        server.requests();
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(labels().unwrap(), [""; 0]);
        let gone = ["doc Util.int", "doc Util.mac @t3", "doc Util.mac @t3"];
        assert_eq!(server.requests(), [&gone[..], &["obj Util.obj"]].concat());
        server.remove("Util.obj");
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(labels(), None);
        let probed = ["doc Util.int", "doc Util.mac", "obj Util.obj"];
        assert_eq!(server.requests(), probed);
    }

    #[test]
    fn a_table_or_procedure_that_appears_on_the_server_is_found_by_the_sql_using_it() {
        for (sql, name) in [
            ("DELETE FROM Lib.Thing", "LIB.THING"),
            ("CALL Lib.Foo()", "LIB.FOO"),
        ] {
            let text = format!("Class Demo.Use {{\nClassMethod M() {{\n &sql({sql})\n}}\n}}\n");
            let (server, workspace) = served(&[("Use.cls", &text)]);
            let messages = messages(&workspace, "Use.cls");
            assert!(messages[0].contains("Lib."), "{messages:?}");
            server.class("Lib.A", "v1", &["Foo"]);
            server.table(name, "Lib.A");
            assert_clean(&workspace, "Use.cls");
        }
    }
}

mod not_gone_while_compiling {
    use super::*;

    #[test]
    fn a_class_without_a_row_is_gone_only_if_its_definition_is() {
        let (server, iris) = lookups();
        let name = [(DocKind::Cls, "Lib.A".to_string())];
        assert!(methods(&iris, "Lib.A").is_empty());
        assert_eq!(server.requests(), ["state Lib.A"]);
        server.class("Lib.A", "v1", &["Foo"]);
        // A name never asked about costs nothing.
        let both = [name[0].clone(), (DocKind::Cls, "Lib.B".to_string())];
        iris.begin_request();
        assert_eq!(iris.changed(&both), name);
        let appeared = [vec!["versions Lib.A".to_string()], reading("Lib.A")].concat();
        assert_eq!(server.requests(), appeared);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        // One without a row keeps its copy while it has a definition: it is compiling.
        let asked = ["versions Lib.A", "defined Lib.A"];
        server.gone("Lib.A", 2);
        for _ in 0..2 {
            iris.begin_request();
            assert!(iris.changed(&name).is_empty());
            assert_eq!(server.requests(), asked);
            assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        }
        // The same when the row goes while the class, compiled since, is read again.
        server.class("Lib.A", "v2", &["Bar"]);
        server.gone_after(1, "Lib.A", 1);
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        let read = ["versions Lib.A", "state Lib.A", "defined Lib.A"];
        assert_eq!(server.requests(), read);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(methods(&iris, "Lib.A"), ["Bar"]);
        // Without a definition either, it is gone.
        server.remove("Lib.A");
        server.requests();
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert!(methods(&iris, "Lib.A").is_empty());
        assert_eq!(server.requests(), asked);
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), asked[..1]);
    }

    // A compile removes the class's row, and with it the table's, until it ends.
    #[test]
    fn a_class_that_compiles_on_the_server_is_not_gone_and_its_table_neither() {
        let text = "Class Demo.Use {\nClassMethod M() {\n do ##class(Lib.A).Foo()\n &sql(DELETE FROM Lib.Thing)\n}\n}\n";
        let (server, workspace) = served(&[("Use.cls", text)]);
        server.class("Lib.A", "v1", &["Foo"]);
        server.table("LIB.THING", "Lib.A");
        assert_clean(&workspace, "Use.cls");
        server.requests();
        // The class and the table are each asked about, then for the class's definition.
        let about = ["versions Lib.A", "defined Lib.A"];
        let mut compiling = [&about[..], &about, &["table Lib.Thing", "rows Lib"]].concat();
        compiling.extend(["doc %systemInclude.inc"]);
        compiling.sort();
        for _ in 0..2 {
            server.gone("Lib.A", 3);
            assert_clean(&workspace, "Use.cls");
            assert!(has_check(&workspace, "Use.cls"));
            let mut asked = server.requests();
            asked.sort();
            assert_eq!(asked, compiling);
        }
        server.class("Lib.A", "v2", &["Bar"]);
        assert_eq!(messages(&workspace, "Use.cls").len(), 1);
    }

    // A save removes the document for an instant.
    #[test]
    fn a_document_is_gone_only_if_a_second_request_finds_none_either() {
        let (server, iris) = lookups();
        let name = [(DocKind::Inc, "Macros".to_string())];
        server.doc("Macros.inc", "t1", &include("Macros", "A 1"));
        assert!(iris.get_inc("Macros").unwrap().is_some());
        server.requests();
        let twice = ["doc Macros.inc @t1", "doc Macros.inc @t1"];
        server.gone("Macros.inc", 1);
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), twice);
        // Gone, it is asked for without a version from then on.
        server.remove("Macros.inc");
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(iris.get_inc("Macros"), Ok(None));
        assert_eq!(server.requests(), twice);
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), ["doc Macros.inc"]);
    }
}

mod bounded_asking {
    use super::*;

    #[test]
    fn a_class_held_is_validated_by_its_time_changed_once_a_request() {
        let (server, iris) = lookups();
        let name = [(DocKind::Cls, "Lib.A".to_string())];
        server.class("Lib.A", "v1", &["Foo"]);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert_eq!(server.requests(), reading("Lib.A"));
        // The request that read it asks no more about it.
        server.class("Lib.A", "v2", &["Bar"]);
        assert!(iris.changed(&name).is_empty());
        // A lookup takes what is held as it is, in a later request too; `changed` validates it.
        iris.begin_request();
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert!(server.requests().is_empty());
        assert_eq!(iris.changed(&name), name);
        let read_again = [vec!["versions Lib.A".to_string()], reading("Lib.A")].concat();
        assert_eq!(server.requests(), read_again);
        assert_eq!(methods(&iris, "Lib.A"), ["Bar"]);
        // Once in a request, and a change is reported once.
        assert!(iris.changed(&name).is_empty());
        assert!(server.requests().is_empty());
        // Unchanged, it costs its version alone.
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), ["versions Lib.A"]);
        // A compile that changes nothing changes the version, which is no change to its users.
        server.class("Lib.A", "v3", &["Bar"]);
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), read_again);
    }

    #[test]
    fn the_classes_a_document_took_are_validated_in_one_query() {
        let (server, iris) = lookups();
        let names: Vec<Name> = (1..=30)
            .map(|i| (DocKind::Cls, format!("Lib.C{i}")))
            .collect();
        for (_, name) in &names {
            server.class(name, "v1", &["Foo"]);
            assert_eq!(methods(&iris, name), ["Foo"]);
        }
        assert_eq!(server.requests().len(), 30 * 6);
        assert!(iris.changed(&names).is_empty());
        assert!(server.requests().is_empty());
        // The first name again fills the list to a power of two.
        iris.begin_request();
        assert!(iris.changed(&names).is_empty());
        let listed: Vec<&str> = names.iter().map(|(_, name)| name.as_str()).collect();
        let query = format!("versions {},Lib.C1,Lib.C1", listed.join(","));
        assert_eq!(server.requests(), [query]);
        assert!(iris.changed(&names).is_empty());
        assert!(server.requests().is_empty());
        // One that changed is read again; one that is gone is asked for its definition.
        server.class("Lib.C7", "v2", &["Bar"]);
        server.remove("Lib.C8");
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[6..8]);
        let asked = server.requests();
        assert_eq!(asked[1..7], reading("Lib.C7"));
        assert_eq!(asked[7..], ["defined Lib.C8"]);
        assert_eq!(methods(&iris, "Lib.C7"), ["Bar"]);
        assert!(methods(&iris, "Lib.C8").is_empty());
        assert!(server.requests().is_empty());
    }

    #[test]
    fn more_classes_than_a_query_takes_are_validated_in_two() {
        let (server, iris) = lookups();
        let names: Vec<Name> = (0..=CLASSES_PER_QUERY)
            .map(|i| (DocKind::Cls, format!("Lib.C{i}")))
            .collect();
        for (_, name) in &names {
            assert!(methods(&iris, name).is_empty());
        }
        assert_eq!(server.requests().len(), names.len());
        server.class("Lib.C300", "v1", &["Foo"]);
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[300..]);
        let asked = server.requests();
        assert_eq!(asked[1], "versions Lib.C300");
        assert_eq!(asked[2..], reading("Lib.C300"));
    }

    #[test]
    fn an_include_is_validated_by_the_version_its_text_came_with() {
        let (server, iris) = lookups();
        let name = [(DocKind::Inc, "Macros".to_string())];
        let text = || iris.get_inc("Macros").unwrap().map(|source| source.text);
        server.doc("Macros.inc", "t1", &include("Macros", "A 1"));
        assert!(text().unwrap().contains("A 1"));
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), ["doc Macros.inc", "doc Macros.inc @t1"]);
        // A lookup takes the text held as it is; `changed` finds the other, and reports it.
        server.doc("Macros.inc", "t2", &include("Macros", "B 2"));
        assert!(iris.changed(&name).is_empty());
        iris.begin_request();
        assert!(text().unwrap().contains("A 1"));
        assert_eq!(iris.changed(&name), name);
        assert!(text().unwrap().contains("B 2"));
        assert_eq!(server.requests(), ["doc Macros.inc @t1"]);
    }

    #[test]
    fn a_document_is_none_without_content_and_asked_for_without_an_empty_version() {
        let (server, iris) = lookups();
        let name = [(DocKind::Inc, "Bare".to_string())];
        server.doc("Empty.inc", "t1", "");
        assert_eq!(iris.get_inc("Empty"), Ok(None));
        server.doc("Bare.inc", "", &include("Bare", "A 1"));
        assert!(iris.get_inc("Bare").unwrap().is_some());
        server.requests();
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), ["doc Bare.inc"]);
        // A host that answers a text without a version, then that it is unchanged: to no
        // version, that is none.
        struct Once(AtomicBool);
        impl Atelier for Once {
            fn query(&self, _: &str, _: &[&str]) -> Result<String, String> {
                Ok("[]".into())
            }
            fn get_doc(&self, _: &str, _: Option<&str>) -> Result<Doc, String> {
                Ok(match self.0.swap(true, Ordering::Relaxed) {
                    true => Doc::Unchanged,
                    false => Doc::Content(DocText {
                        text: include("Bare", "A 1"),
                        version: String::new(),
                    }),
                })
            }
        }
        let iris = AtelierContext::validating(Once(AtomicBool::new(false)));
        assert!(iris.get_inc("Bare").unwrap().is_some());
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(iris.get_inc("Bare"), Ok(None));
    }

    #[test]
    fn a_sql_name_has_no_version_and_is_asked_again_once_a_request() {
        let (server, iris) = lookups();
        let name = [(DocKind::Cls, crate::sql_key("table", "Lib", "Thing"))];
        assert_eq!(iris.find_cls_by_sql("Lib", "Thing"), Ok(None));
        assert_eq!(server.requests(), ["table Lib.Thing", "rows Lib"]);
        server.table("LIB.THING", "Lib.A");
        assert!(iris.changed(&name).is_empty());
        assert!(server.requests().is_empty());
        iris.begin_request();
        assert_eq!(iris.find_cls_by_sql("Lib", "Thing"), Ok(None));
        assert_eq!(iris.changed(&name), name);
        assert_eq!(server.requests(), ["table Lib.Thing"]);
        let found = Ok(Some("Lib.A".to_string()));
        assert_eq!(iris.find_cls_by_sql("lib", "thing"), found);
        assert!(iris.changed(&name).is_empty());
        assert!(server.requests().is_empty());
        // While its class compiles, without a row and with a definition, the name stands; with
        // the row back, it is asked again.
        let asked = ["table Lib.Thing", "rows Lib", "versions Lib.A"];
        server.class("Lib.A", "v1", &[]);
        for (answers, then) in [(2, "defined Lib.A"), (1, "table Lib.Thing")] {
            server.gone("Lib.A", answers);
            iris.begin_request();
            assert!(iris.changed(&name).is_empty());
            assert_eq!(server.requests(), [&asked[..], &[then]].concat());
            assert_eq!(iris.find_cls_by_sql("Lib", "Thing"), found);
        }
        // A class that is compiled and no longer the table is believed.
        server.remove("LIB.THING");
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(server.requests(), [&asked[..], &asked[..2]].concat());
        assert_eq!(iris.find_cls_by_sql("Lib", "Thing"), Ok(None));
    }

    // Each with nothing changed: a routine by its `.int`, by its `.mac`, by its OBJ alone.
    #[test]
    fn a_routine_costs_one_to_three_requests_and_a_sql_name_one_or_two() {
        let (server, iris) = lookups();
        server.doc("Int.int", "t1", "ROUTINE Int [Type=INT]\nFoo()\n\tQuit\n");
        server.doc("Mac.mac", "t1", "ROUTINE Mac\nFoo()\n\tQuit\n");
        server.doc("Obj.obj", "", "");
        server.class("Lib.A", "v1", &[]);
        server.table("LIB.THING", "Lib.A");
        for name in ["Int", "Mac", "Obj"] {
            assert!(iris.get_rtn(name).unwrap().is_some());
        }
        assert!(iris.find_cls_by_sql("Lib", "Thing").unwrap().is_some());
        assert_eq!(iris.find_cls_by_sql("Lib", "None"), Ok(None));
        server.requests();
        let asked = |name: Name| {
            iris.begin_request();
            assert!(iris.changed(&[name]).is_empty());
            server.requests()
        };
        let routine = |name: &str| asked((DocKind::Rtn, name.to_string()));
        assert_eq!(routine("Int"), ["doc Int.int @t1"]);
        assert_eq!(routine("Mac"), ["doc Mac.int", "doc Mac.mac @t1"]);
        let probed = ["doc Obj.int", "doc Obj.mac", "obj Obj.obj"];
        assert_eq!(routine("Obj"), probed);
        let table = |name: &str| asked((DocKind::Cls, crate::sql_key("table", "Lib", name)));
        assert_eq!(table("Thing"), ["table Lib.Thing"]);
        assert_eq!(table("None"), ["table Lib.None", "rows Lib"]);
    }

    // Through an `Arc` as through the chain.
    #[test]
    fn a_name_a_declaration_file_ahead_answers_is_never_asked_of_the_server() {
        let (server, iris) = lookups();
        let declarations = br#"{"version":"1.0.0","namespace":"%SYS","classes":{"Lib.A":{"header":"Class Lib.A","members":[{"header":"ClassMethod Declared()"}]}},"includes":{},"routines":{}}"#;
        let declarations = crate::Declarations::from_bytes(declarations).unwrap();
        let chain = crate::Chain(vec![Box::new(declarations), Box::new(Arc::new(iris))]);
        server.class("Lib.A", "v1", &["Foo"]);
        server.class("Lib.B", "v1", &["Foo"]);
        let names = ["Lib.A", "Lib.B"].map(|name| (DocKind::Cls, name.to_string()));
        assert_eq!(methods(&chain, "Lib.A"), ["Declared"]);
        assert_eq!(methods(&chain, "Lib.B"), ["Foo"]);
        server.class("Lib.A", "v2", &["Bar"]);
        server.class("Lib.B", "v2", &["Bar"]);
        chain.begin_request();
        assert_eq!(chain.changed(&names), names[1..]);
        assert_eq!(methods(&chain, "Lib.A"), ["Declared"]);
        let asked = server.requests();
        assert!(
            !asked.iter().any(|request| request.contains("Lib.A")),
            "{asked:?}"
        );
    }

    #[test]
    fn a_call_asks_one_query_about_all_the_classes_a_document_took_from_the_server() {
        let (server, workspace) = served(&[("None.mac", "ROUTINE None\n\tQuit\n")]);
        for name in ["Many", "More", "Most"] {
            let text = thirty_classes(&server, name, "");
            workspace.open(format!("{name}.mac"), text);
        }
        // The first check to meet a class reads it. Another's, a call later, takes the classes
        // as they are held, and once it is made asks one query about them all.
        assert_clean(&workspace, "Many.mac");
        assert_eq!(server.requests().len(), 30 * 6);
        assert_clean(&workspace, "More.mac");
        assert_eq!(server.requests().len(), 1);
        // Nothing changed: a call asks one query, and none for a document that took nothing.
        assert_clean(&workspace, "Many.mac");
        let asked = server.requests();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(asked[0].starts_with("versions Lib.C"), "{asked:?}");
        assert_clean(&workspace, "None.mac");
        assert!(server.requests().is_empty());
        // A class that changed is read again, and who else used it is checked again.
        server.class("Lib.C7", "v2", &["Foo", "Bar"]);
        assert_clean(&workspace, "Many.mac");
        assert_eq!(server.requests().len(), 1 + 6);
        assert!(has_check(&workspace, "Many.mac"));
        assert!(!has_check(&workspace, "More.mac"));
        // A first check that met the copy held of a class since changed is made again.
        server.class("Lib.C7", "v3", &["Bar"]);
        let no_method = ["Cannot find member 'Foo' in Class 'Lib.C7'; did you mean: Bar?"];
        assert_eq!(messages(&workspace, "Most.mac"), no_method);
        assert_eq!(server.requests().len(), 1 + 6);
    }

    #[test]
    fn a_call_asks_about_each_document_of_the_servers_by_its_version() {
        let (server, workspace) = served(&[]);
        let text = thirty_classes(&server, "Both", "#include One\n#include Two\n");
        workspace.open("Both.mac".to_string(), text);
        for name in ["One", "Two"] {
            let text = format!("ROUTINE {name} [Type=INC]\n");
            server.doc(&format!("{name}.inc"), "t1", &text);
        }
        assert_clean(&workspace, "Both.mac");
        assert_eq!(server.requests().len(), 2 + 30 * 6);
        assert_clean(&workspace, "Both.mac");
        let mut asked = server.requests();
        asked.sort();
        assert_eq!(asked[..2], ["doc One.inc @t1", "doc Two.inc @t1"]);
        assert_eq!(asked.len(), 3, "{asked:?}");
        server.class("Lib.C7", "v2", &["Foo", "Bar"]);
        assert_clean(&workspace, "Both.mac");
        assert_eq!(server.requests().len(), 3 + 6);
        // A server that fails is asked twice in a call, and the check stands.
        server.down(true);
        assert_clean(&workspace, "Both.mac");
        assert_eq!(server.requests().len(), 2);
    }

    #[test]
    fn a_call_over_several_documents_asks_one_query_about_the_classes_of_them_all() {
        let (server, workspace) = served(&[]);
        for i in 0..10 {
            let calls: String = (0..3)
                .map(|j| {
                    server.class(&format!("Lib.C{i}x{j}"), "v1", &["Foo"]);
                    format!("\tDo ##class(Lib.C{i}x{j}).Foo()\n")
                })
                .collect();
            workspace.open(
                format!("R{i}.mac"),
                format!("ROUTINE R{i}\n{calls}\tQuit\n"),
            );
            assert_clean(&workspace, &format!("R{i}.mac"));
        }
        assert_eq!(server.requests().len(), 30 * 6);
        let position = bindings::Position {
            line: 1,
            character: 20,
        };
        workspace.references("R0.mac".to_string(), position, false);
        let asked = server.requests();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0].matches("Lib.C").count(), 32);
    }

    // An outline is made of the expansion, which took include files alone.
    #[test]
    fn an_outline_asks_about_the_include_files_alone() {
        let (server, workspace) = served(&[]);
        server.class("Lib.A", "v1", &["Foo"]);
        server.doc("Far.mac", "t1", "ROUTINE Far\nFoo()\n\tQuit\n");
        with(&server, "t1", 1);
        for i in 0..3 {
            let text = format!(
                "ROUTINE R{i}\n#include Macros\n\tDo ##class(Lib.A).Foo()\n\tDo Foo^Far()\n\t&sql(DELETE FROM Lib.Thing)\n\tQuit\n"
            );
            workspace.open(format!("R{i}.mac"), text);
            workspace.diagnostics(format!("R{i}.mac"));
        }
        let asked = server.requests();
        for request in ["versions Lib.A", "doc Far.int", "table Lib.Thing"] {
            assert!(asked.contains(&request.to_string()), "{asked:?}");
        }
        assert_eq!(workspace.workspace_symbol(String::new()).len(), 3);
        assert_eq!(server.requests(), ["doc Macros.inc @t1"]);
        workspace.document_symbol("R0.mac".to_string()).unwrap();
        assert_eq!(server.requests(), ["doc Macros.inc @t1"]);
        // The first expansion of a routine meets the workspace's copy of the include.
        with(&server, "t2", 0);
        workspace.open("Util.mac".to_string(), UTIL.to_string());
        let symbol = workspace.document_symbol("Util.mac".to_string()).unwrap();
        assert!(symbol.members.is_empty());
    }
}

mod failure {
    use super::*;

    #[test]
    fn a_request_that_fails_keeps_what_is_held_and_a_second_ends_the_validation() {
        let (server, iris) = lookups();
        let names = [
            (DocKind::Cls, "Lib.A".to_string()),
            (DocKind::Inc, "One".to_string()),
            (DocKind::Inc, "Two".to_string()),
        ];
        server.class("Lib.A", "v1", &["Foo"]);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        for name in ["One", "Two"] {
            server.doc(&format!("{name}.inc"), "t1", &include(name, "A 1"));
            assert!(iris.get_inc(name).unwrap().is_some());
        }
        server.requests();
        // A server that is down is asked twice in a request, not once for each name.
        server.class("Lib.A", "v2", &["Bar"]);
        server.down(true);
        iris.begin_request();
        assert!(iris.changed(&names).is_empty());
        assert_eq!(server.requests(), ["versions Lib.A", "doc One.inc @t1"]);
        assert!(iris.changed(&names).is_empty());
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert!(iris.get_inc("Two").unwrap().is_some());
        assert!(server.requests().is_empty());
        // The next request asks again.
        server.down(false);
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[..1]);
        assert_eq!(methods(&iris, "Lib.A"), ["Bar"]);
        // One request that fails is asked no more in its request, and stops nothing else; a
        // class that keeps changing while it is read is no request that failed.
        server.failing(&["doc One.inc"]);
        server.doc("One.inc", "t2", &include("One", "B 2"));
        server.doc("Two.inc", "t2", &include("Two", "B 2"));
        server.class("Lib.A", "v3", &["Baz"]);
        server.compile_during(3);
        server.requests();
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[2..]);
        assert!(iris.changed(&names).is_empty());
        let asked = server.requests();
        assert_eq!(asked.len(), 1 + 3 * 6 + 2);
        assert_eq!(asked[19..], ["doc One.inc @t1", "doc Two.inc @t1"]);
    }

    #[test]
    fn a_lookup_that_fails_is_held_as_the_failure_and_asked_about_again() {
        let (server, iris) = lookups();
        let names = [
            (DocKind::Cls, "Lib.A".to_string()),
            (DocKind::Cls, "Lib.None".to_string()),
            (DocKind::Inc, "Macros".to_string()),
            (DocKind::Rtn, "Util".to_string()),
            (DocKind::Cls, crate::sql_key("table", "Lib", "Thing")),
        ];
        let held = [(DocKind::Cls, "Lib.Held".to_string())];
        server.class("Lib.A", "v1", &["Foo"]);
        server.class("Lib.Held", "v1", &["Foo"]);
        server.doc("Macros.inc", "t1", &include("Macros", "A 1"));
        server.doc("Util.mac", "t1", "ROUTINE Util\nFoo(a)\n Quit\n");
        server.table("LIB.THING", "Lib.A");
        assert_eq!(methods(&iris, "Lib.Held"), ["Foo"]);
        server.requests();
        let fail = || {
            assert_eq!(iris.get_cls("Lib.A").unwrap_err(), "down");
            assert_eq!(iris.get_cls("Lib.None").unwrap_err(), "down");
            assert_eq!(iris.get_inc("Macros").unwrap_err(), "down");
            assert_eq!(iris.get_rtn("Util").unwrap_err(), "down");
            assert_eq!(iris.find_cls_by_sql("Lib", "Thing").unwrap_err(), "down");
        };
        // Each is asked once in its request; two requests that failed end its validation.
        server.down(true);
        iris.begin_request();
        fail();
        assert_eq!(server.requests().len(), 5);
        fail();
        assert!(iris.changed(&names).is_empty());
        assert!(iris.changed(&held).is_empty());
        assert!(server.requests().is_empty());
        // While the server fails, a later request finds no change, in two requests at most.
        iris.begin_request();
        fail();
        assert!(iris.changed(&names).is_empty());
        let asked = ["versions Lib.A,Lib.None", "doc Macros.inc"];
        assert_eq!(server.requests(), asked);
        // Once it answers, each answer is a change, that there is no such class too.
        server.down(false);
        iris.begin_request();
        assert_eq!(iris.changed(&names), names);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert!(iris.get_inc("Macros").unwrap().is_some());
        assert!(iris.get_rtn("Util").unwrap().is_some());
        let found = Ok(Some("Lib.A".to_string()));
        assert_eq!(iris.find_cls_by_sql("Lib", "Thing"), found);
    }

    // The call after one in which a routine's lookup failed past the document that had changed.
    #[test]
    fn a_routines_change_is_found_though_the_lookup_that_met_it_failed() {
        let main = [("Main.mac", "ROUTINE Main\n\tDo Foo^Util()\n\tQuit\n")];
        // Its `.int` is gone, and the request for its `.mac` fails.
        let (server, workspace) = served(&main);
        server.doc("Util.int", "t1", "ROUTINE Util [Type=INT]\nFoo()\n\tQuit\n");
        assert_clean(&workspace, "Main.mac");
        server.remove("Util.int");
        server.doc("Util.mac", "t1", "ROUTINE Util\nBar()\n\tQuit\n");
        server.failing(&["doc Util.mac"]);
        assert_clean(&workspace, "Main.mac");
        server.failing(&[]);
        assert_eq!(messages(&workspace, "Main.mac"), NO_LABEL);
        // Its `.mac` is gone, and the query for its OBJ fails.
        let (server, workspace) = served(&main);
        server.doc("Util.mac", "t1", "ROUTINE Util\nFoo()\n\tQuit\n");
        assert_clean(&workspace, "Main.mac");
        server.remove("Util.mac");
        server.failing(&["obj Util"]);
        assert_clean(&workspace, "Main.mac");
        server.failing(&[]);
        let no_routine = ["Cannot find routine 'Util' in the workspace or on the IRIS instance"];
        assert_eq!(messages(&workspace, "Main.mac"), no_routine);
    }

    #[test]
    fn a_check_made_while_the_server_failed_is_made_again_once_it_answers() {
        let text = "ROUTINE Use\n\tDo ##class(Lib.A).Foo()\n\tDo ##class(Lib.B).Foo()\n\tQuit\n";
        let (server, workspace) = served(&[("Use.mac", text)]);
        server.class("Lib.A", "v1", &["Foo"]);
        server.class("Lib.B", "v1", &["Foo"]);
        server.down(true);
        let on_trust = messages(&workspace, "Use.mac");
        assert!(
            on_trust[0].ends_with("so it is taken on trust"),
            "{on_trust:?}"
        );
        assert_eq!(server.requests().len(), 2);
        // While it fails, a call asks one request more, not one for each name, and the check
        // stands.
        assert_eq!(messages(&workspace, "Use.mac"), on_trust);
        assert_eq!(server.requests().len(), 1);
        assert!(has_check(&workspace, "Use.mac"));
        server.down(false);
        assert_clean(&workspace, "Use.mac");
    }
}

mod native_builds {
    use super::*;

    #[test]
    fn natively_an_answer_is_held_for_its_hour_and_nothing_is_validated() {
        let server = Arc::new(FakeServer::default());
        let iris = AtelierContext::from(server.clone());
        let names = [
            (DocKind::Cls, "Lib.A".to_string()),
            (DocKind::Rtn, "Util".to_string()),
        ];
        let label = || {
            let labels = iris.get_rtn("Util").unwrap().unwrap().labels.unwrap();
            labels[0].name.clone()
        };
        server.class("Lib.A", "v1", &["Foo"]);
        server.doc("Util.mac", "", "ROUTINE Util\nFoo(a)\n Quit\n");
        server.doc("Macros.inc", "t1", &include("Macros", "A 1"));
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert_eq!(label(), "Foo");
        assert!(iris.get_inc("Macros").unwrap().is_some());
        let asked = ["class", "members", "rows", "rows"].map(|request| format!("{request} Lib.A"));
        assert_eq!(server.requests()[..4], asked);
        server.class("Lib.A", "v2", &["Bar"]);
        server.doc("Util.mac", "", "ROUTINE Util\nBar(a)\n Quit\n");
        iris.begin_request();
        assert!(iris.changed(&names).is_empty());
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert_eq!(label(), "Foo");
        assert!(server.requests().is_empty());
        // Past its hour a document is read again, as one never read and by a lookup alone,
        // and with it the labels of a routine, though the document came without a version.
        let Some(past) = Instant::now().checked_sub(CACHE_TTL) else {
            return;
        };
        for held in iris.routine_cache.lock().unwrap().values_mut() {
            held.asked = Asked::At(past);
        }
        assert!(iris.changed(&names).is_empty());
        assert!(server.requests().is_empty());
        assert_eq!(label(), "Bar");
        assert!(iris.get_inc("Macros").unwrap().is_some());
        let read = ["doc Util.int", "doc Util.mac", "doc Macros.inc"];
        assert_eq!(server.requests(), read);
    }
}
