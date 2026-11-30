//! Checks against a live IRIS instance, given as `ASCOT_TEST_IRIS`
//! (`http://user:password@host:port`); each test passes without doing anything when it's unset.
//! CONTRIBUTING.md shows how to run one in Docker.
//!
//! After what the lookups answer come two groups. `guarantees` shows, where a real server can
//! in a few seconds, the properties src/atelier/server_tests.rs lists and tests against a fake
//! one. `relies_on` holds the facts about IRIS those properties rest on, each measured on
//! 2026.2, so that a release that behaves otherwise fails here and not in a user's editor.

#![cfg(feature = "network")]

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ascot::bindings::{Doc, GuestWorkspace, MemberKind};
use ascot::{Atelier, AtelierContext, DocKind, IrisContext, RawAtelier, Workspace};
use base64::Engine;
use serde_json::{Value, json};

fn iris() -> Option<Box<dyn IrisContext>> {
    let Ok(url) = std::env::var("ASCOT_TEST_IRIS") else {
        eprintln!("ASCOT_TEST_IRIS is unset; skipped");
        return None;
    };
    ascot::open_iris(&url, None).unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn system_class_has_its_members() {
    let Some(iris) = iris() else { return };
    let cls = iris
        .get_cls("%SYSTEM.Version")
        .unwrap()
        .expect("%SYSTEM.Version");
    assert!(
        cls.members.iter().any(|m| m.name == "GetVersion"),
        "{:?}",
        cls.members.iter().map(|m| &m.name).collect::<Vec<_>>()
    );
    assert!(iris.get_cls("No.Such.Class").unwrap().is_none());
}

#[test]
fn a_class_has_only_its_own_members_plus_its_storage_class() {
    let Some(iris) = iris() else { return };
    let cls = iris
        .get_cls("Security.Users")
        .unwrap()
        .expect("Security.Users");
    assert_eq!(cls.storage.as_deref(), Some("%SYSTEM.Security.Storage"));
    assert!(
        cls.members
            .iter()
            .all(|m| m.origin.as_deref() == Some("Security.Users")),
        "{:?}",
        cls.members
            .iter()
            .filter(|m| m.origin.as_deref() != Some("Security.Users"))
            .map(|m| (&m.name, &m.origin))
            .collect::<Vec<_>>()
    );
    assert!(cls.members.iter().any(|m| {
        matches!(&m.kind, MemberKind::Index(index) if index.on.as_deref().is_some_and(|keys| keys.len() == 1 && keys[0].property == "NameLowerCase"))
    }));
    assert!(
        cls.members
            .iter()
            .any(|m| m.name == "Detail" && matches!(m.kind, MemberKind::Query(_)))
    );
}

#[test]
fn system_include_has_its_source() {
    let Some(iris) = iris() else { return };
    let inc = iris.get_inc("%occStatus").unwrap().expect("%occStatus.inc");
    assert!(inc.text.contains("#define"), "{}", inc.text);
    assert!(iris.get_inc("NoSuchInclude").unwrap().is_none());
}

#[test]
fn a_document_is_unchanged_at_the_version_it_came_with() {
    let Ok(url) = std::env::var("ASCOT_TEST_IRIS") else {
        return;
    };
    let raw = ascot::RawAtelier::connect(&url, "%SYS").unwrap();
    let Ok(Doc::Content(inc)) = raw.get_doc("%occStatus.inc", None) else {
        panic!("%occStatus.inc");
    };
    let same = raw.get_doc("%occStatus.inc", Some(&inc.version));
    assert_eq!(same, Ok(Doc::Unchanged));
    assert_eq!(
        raw.get_doc("%occStatus.inc", Some("another")),
        Ok(Doc::Content(inc))
    );
    assert_eq!(raw.get_doc("NoSuchInclude.inc", None), Ok(Doc::Absent));
}

#[test]
fn missing_routine_is_none() {
    let Some(iris) = iris() else { return };
    assert!(iris.get_rtn("NoSuchRoutine").unwrap().is_none());
    let chain = ascot::Chain(vec![Box::new(ascot::Declarations::default()), iris]);
    assert!(chain.get_rtn("NoSuchRoutine").unwrap().is_none());
}

// What a test saves on the instance for itself, in the `USER` namespace and over the REST API
// the lookups use: each document under a name of the test's own, deleted when the test ends,
// also when it fails. One such test runs at a time.
struct Probe {
    url: String,
    // `scheme://host:port/api/atelier`, and the `Authorization` header.
    api: String,
    auth: String,
    agent: ureq::Agent,
    docs: Mutex<Vec<String>>,
    _one: MutexGuard<'static, ()>,
}

static ONE: Mutex<()> = Mutex::new(());

// What was asked through a connection, each request with its answer.
type Log = Arc<Mutex<Vec<(String, String)>>>;

struct Recording(RawAtelier, Log);

impl Atelier for Recording {
    fn query(&self, sql: &str, params: &[&str]) -> Result<String, String> {
        let rows = self.0.query(sql, params);
        let answer = rows.clone().unwrap_or_else(|err| err);
        self.1.lock().unwrap().push((sql.to_string(), answer));
        rows
    }

    fn get_doc(&self, name: &str, version: Option<&str>) -> Result<Doc, String> {
        let doc = self.0.get_doc(name, version);
        let answer = match &doc {
            Ok(Doc::Unchanged) => "unchanged",
            Ok(Doc::Absent) => "absent",
            Ok(Doc::Content(_)) => "content",
            Err(_) => "failed",
        };
        let asked = match version {
            Some(_) => format!("{name} at its version"),
            None => name.to_string(),
        };
        self.1.lock().unwrap().push((asked, answer.to_string()));
        doc
    }
}

impl Probe {
    fn new() -> Option<Self> {
        let url = std::env::var("ASCOT_TEST_IRIS").ok()?;
        let mut origin = url::Url::parse(&url).unwrap();
        let decoded = |part: &str| {
            let part = percent_encoding::percent_decode_str(part).decode_utf8_lossy();
            part.into_owned()
        };
        let user = decoded(origin.username());
        let password = decoded(origin.password().unwrap_or_default());
        let auth = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        origin.set_username("").unwrap();
        origin.set_password(None).unwrap();
        let config = ureq::Agent::config_builder().http_status_as_error(false);
        Some(Self {
            url,
            api: format!("{}/api/atelier", origin.as_str().trim_end_matches('/')),
            auth: format!("Basic {auth}"),
            agent: ureq::Agent::new_with_config(config.build()),
            docs: Mutex::default(),
            _one: ONE.lock().unwrap_or_else(PoisonError::into_inner),
        })
    }

    fn doc(&self, name: &str) -> String {
        format!("{}/v1/USER/doc/{name}", self.api)
    }

    // The status of an answer and its JSON, null without one.
    fn answer(answer: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> (u16, Value) {
        let mut answer = answer.unwrap_or_else(|err| panic!("{err}"));
        let json = answer.body_mut().read_json().unwrap_or_default();
        (answer.status().as_u16(), json)
    }

    // `GET /doc/{name}`, with `version` as `If-None-Match`.
    fn get(&self, name: &str, version: Option<&str>) -> (u16, Value) {
        let mut request = self.agent.get(self.doc(name));
        if let Some(version) = version {
            request = request.header("If-None-Match", version);
        }
        Self::answer(request.header("Authorization", &self.auth).call())
    }

    fn save(&self, name: &str, text: &str) {
        let url = format!("{}?ignoreConflict=1", self.doc(name));
        let request = self.agent.put(url).header("Authorization", &self.auth);
        let lines: Vec<&str> = text.lines().collect();
        let body = json!({"enc": false, "content": lines});
        let (status, answer) = Self::answer(request.send_json(body));
        assert!(status < 300, "saving {name}: {status} {answer}");
        self.docs.lock().unwrap().push(name.to_string());
    }

    // Compiles also what is up to date; a compile that fails is its answer.
    fn compiled(&self, name: &str) -> Result<(), String> {
        let url = format!("{}/v1/USER/action/compile?flags=ck", self.api);
        let request = self.agent.post(url).header("Authorization", &self.auth);
        let (status, answer) = Self::answer(request.send_json(json!([name])));
        let errors = &answer["status"]["errors"];
        let compiled = status == 200 && errors.as_array().is_some_and(Vec::is_empty);
        compiled.then_some(()).ok_or(format!("{status} {answer}"))
    }

    fn compile(&self, name: &str) {
        let compiled = self.compiled(name);
        compiled.unwrap_or_else(|err| panic!("compiling {name}: {err}"));
    }

    fn delete(&self, name: &str) {
        let request = self.agent.delete(self.doc(name));
        let _ = request.header("Authorization", &self.auth).call();
    }

    // The class `name` with its one class method, saved and compiled.
    fn class(&self, name: &str, method: &str) {
        let text = format!("Class {name}\n{{\n\nClassMethod {method}()\n{{\n}}\n\n}}\n");
        self.save(&format!("{name}.cls"), &text);
        self.compile(&format!("{name}.cls"));
    }

    fn connect(&self) -> RawAtelier {
        RawAtelier::connect(&self.url, "USER").unwrap()
    }

    fn recording(&self) -> (Recording, Log) {
        let log = Log::default();
        (Recording(self.connect(), log.clone()), log)
    }

    // A workspace whose lookups are validated at each call, as the wasm build's are.
    fn workspace(&self) -> (Workspace, Log) {
        let (recording, log) = self.recording();
        let iris = AtelierContext::validating(recording);
        (Workspace::native(Some(Box::new(iris)), None), log)
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let docs = std::mem::take(self.docs.get_mut().unwrap_or_else(PoisonError::into_inner));
        for name in docs {
            self.delete(&name);
        }
        // The session goes with the test, as `RawAtelier`'s does.
        let logout = self.agent.get(format!("{}/?IRISLogout=end", self.api));
        let _ = logout.header("Authorization", &self.auth).call();
    }
}

fn rows(raw: &RawAtelier, sql: &str, params: &[&str]) -> Vec<Value> {
    serde_json::from_str(&raw.query(sql, params).unwrap()).unwrap()
}

fn messages(workspace: &Workspace, uri: &str) -> Vec<String> {
    let diagnostics = workspace.diagnostics(uri.to_string());
    diagnostics.into_iter().map(|d| d.message).collect()
}

// Each through `AtelierContext::validating`, which validates natively as the wasm build does.
mod guarantees {
    use super::*;

    const NONE: [&str; 0] = [];

    // 1, current answers: a first check meets the copy another document's check left, and
    // asks about it before it answers.
    #[test]
    fn a_first_check_answers_from_the_class_as_the_server_has_it_now() {
        let Some(probe) = Probe::new() else { return };
        let uses = |name: &str, method: &str| {
            format!("ROUTINE {name}\n\tDo ##class(AscotLive.Current).{method}()\n\tQuit\n")
        };
        probe.class("AscotLive.Current", "Foo");
        let (workspace, _) = probe.workspace();
        workspace.open("One.mac".to_string(), uses("One", "Foo"));
        assert_eq!(messages(&workspace, "One.mac"), NONE);
        probe.class("AscotLive.Current", "Bar");
        workspace.open("Two.mac".to_string(), uses("Two", "Bar"));
        assert_eq!(messages(&workspace, "Two.mac"), NONE);
    }

    // 2, whole classes: the queries a class is read with, between two readings of its state.
    #[test]
    fn a_class_is_read_between_two_readings_of_its_state_that_agree() {
        let Some(probe) = Probe::new() else { return };
        let text = "Class AscotLive.Whole Extends %RegisteredObject\n{\n\nParameter K = 1;\n\nProperty P As %String;\n\nClassMethod Foo()\n{\n}\n\n}\n";
        probe.save("AscotLive.Whole.cls", text);
        probe.compile("AscotLive.Whole.cls");
        let (recording, log) = probe.recording();
        let iris = AtelierContext::validating(recording);
        let cls = iris.get_cls("AscotLive.Whole").unwrap().unwrap();
        for member in ["K", "P", "Foo"] {
            assert!(cls.members.iter().any(|m| m.name == member), "{member}");
        }
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 6, "{log:?}");
        assert_eq!(log[0], log[5]);
        let state: Vec<Value> = serde_json::from_str(&log[0].1).unwrap();
        let [changed, defined] = ["TimeChanged", "Defined"].map(|key| state[0][key].as_str());
        assert!(changed.is_some() && defined.is_some(), "{state:?}");
        assert_ne!(changed, defined);
        assert_eq!(state[0]["ClassCompileError"], "", "{state:?}");
        assert!(state[0]["Members"].as_u64() >= Some(3), "{state:?}");
    }

    // 2, whole classes: a compile that failed on a method's code has written the class.
    #[test]
    fn a_class_whose_compile_failed_is_taken_as_the_compile_left_it() {
        let Some(probe) = Probe::new() else { return };
        let text = "Class AscotLive.Broken\n{\n\nClassMethod Foo()\n{\n Set\n}\n\n}\n";
        probe.save("AscotLive.Broken.cls", text);
        assert!(probe.compiled("AscotLive.Broken.cls").is_err());
        let iris = AtelierContext::validating(probe.connect());
        let cls = iris.get_cls("AscotLive.Broken").unwrap().unwrap();
        assert_eq!(cls.members[0].name, "Foo");
    }

    // 3, followed changes: nobody edits the routine that uses them.
    #[test]
    fn a_class_an_include_file_and_a_routine_changed_on_the_server_are_followed() {
        let Some(probe) = Probe::new() else { return };
        let include = |define: &str| {
            let text = format!("ROUTINE AscotLiveFollowed [Type=INC]\n#define {define} 1\n");
            probe.save("AscotLiveFollowed.inc", &text);
        };
        let routine = |label: &str| {
            let text = format!("ROUTINE AscotLiveFollowed\n{label}()\n\tQuit\n");
            probe.save("AscotLiveFollowed.mac", &text);
        };
        let compile = || probe.compile("AscotLiveFollowed.mac");
        probe.class("AscotLive.Followed", "Foo");
        include("FOLLOWED");
        routine("Foo");
        compile();
        let (workspace, _) = probe.workspace();
        let text = "ROUTINE Use\n#include AscotLiveFollowed\n\tDo ##class(AscotLive.Followed).Foo()\n\tDo Foo^AscotLiveFollowed()\n\tWrite $$$FOLLOWED\n\tQuit\n";
        workspace.open("Use.mac".to_string(), text.to_string());
        assert_eq!(messages(&workspace, "Use.mac"), NONE);
        probe.class("AscotLive.Followed", "Bar");
        let no_method =
            "Cannot find member 'Foo' in Class 'AscotLive.Followed'; did you mean: Bar?";
        assert_eq!(messages(&workspace, "Use.mac"), [no_method]);
        // A routine that was compiled is read from what the compile made of it.
        routine("Bar");
        assert_eq!(messages(&workspace, "Use.mac"), [no_method]);
        compile();
        let no_label = "Cannot find label 'Foo' in routine 'AscotLiveFollowed'";
        assert_eq!(messages(&workspace, "Use.mac"), [no_method, no_label]);
        include("OTHER");
        let messages = messages(&workspace, "Use.mac");
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert!(messages.iter().any(|m| m.contains("'FOLLOWED'")));
    }

    // 4, not gone while compiling: a class saved and not compiled has a definition and no
    // compiled row, as one has while it compiles.
    #[test]
    fn a_class_held_without_a_compiled_row_is_gone_only_once_its_definition_is() {
        let Some(probe) = Probe::new() else { return };
        probe.class("AscotLive.Kept", "Foo");
        let (workspace, log) = probe.workspace();
        let text = "ROUTINE Use\n\tDo ##class(AscotLive.Kept).Foo()\n\tQuit\n";
        workspace.open("Use.mac".to_string(), text.to_string());
        assert_eq!(messages(&workspace, "Use.mac"), NONE);
        probe.delete("AscotLive.Kept.cls");
        probe.save("AscotLive.Kept.cls", "Class AscotLive.Kept\n{\n\n}\n");
        log.lock().unwrap().clear();
        assert_eq!(messages(&workspace, "Use.mac"), NONE);
        let answers: Vec<String> = (log.lock().unwrap().iter())
            .map(|(_, answer)| answer.clone())
            .collect();
        assert_eq!(answers, ["[]", r#"[{"Name":"AscotLive.Kept"}]"#]);
        probe.delete("AscotLive.Kept.cls");
        let no_class =
            "Cannot find class 'AscotLive.Kept' in the workspace or on the IRIS instance";
        assert_eq!(messages(&workspace, "Use.mac"), [no_class]);
    }

    // 5, bounded asking: one query for the classes, one conditional request for the include.
    #[test]
    fn a_call_with_nothing_changed_asks_one_query_and_each_document_by_its_version() {
        let Some(probe) = Probe::new() else { return };
        probe.class("AscotLive.AskedOne", "Foo");
        probe.class("AscotLive.AskedTwo", "Foo");
        probe.save("AscotLiveAsked.inc", "ROUTINE AscotLiveAsked [Type=INC]\n");
        let (workspace, log) = probe.workspace();
        let text = "ROUTINE Use\n#include AscotLiveAsked\n\tDo ##class(AscotLive.AskedOne).Foo()\n\tDo ##class(AscotLive.AskedTwo).Foo()\n\tQuit\n";
        workspace.open("Use.mac".to_string(), text.to_string());
        assert_eq!(messages(&workspace, "Use.mac"), NONE);
        log.lock().unwrap().clear();
        assert_eq!(messages(&workspace, "Use.mac"), NONE);
        let log = log.lock().unwrap();
        let [(versions, _), include] = &log[..] else {
            panic!("{log:?}")
        };
        assert!(versions.starts_with("SELECT Name, TimeChanged"));
        let unchanged = ("AscotLiveAsked.inc at its version", "unchanged");
        assert_eq!((include.0.as_str(), include.1.as_str()), unchanged);
    }

    // 7, native builds: nothing is asked about what is held, a change or not.
    #[test]
    fn a_native_context_holds_its_answer_and_asks_no_more() {
        let Some(probe) = Probe::new() else { return };
        probe.class("AscotLive.Native", "Foo");
        let (recording, log) = probe.recording();
        let iris = AtelierContext::from(recording);
        let methods = || {
            let cls = iris.get_cls("AscotLive.Native").unwrap().unwrap();
            cls.members.into_iter().map(|m| m.name).collect::<Vec<_>>()
        };
        assert_eq!(methods(), ["Foo"]);
        assert_eq!(log.lock().unwrap().len(), 4);
        probe.class("AscotLive.Native", "Bar");
        iris.begin_request();
        let name = (DocKind::Cls, "AscotLive.Native".to_string());
        assert_eq!(iris.changed(&[name]), []);
        assert_eq!(methods(), ["Foo"]);
        assert_eq!(log.lock().unwrap().len(), 4);
    }
}

// What ascot relies on from IRIS.
mod relies_on {
    use super::*;

    const VERSIONS: &str = "SELECT Name, TimeChanged FROM %Dictionary.CompiledClass WHERE Name IN";
    const DEFINED: &str = "SELECT Name FROM %Dictionary.ClassDefinition WHERE Name = ?";

    fn versions(raw: &RawAtelier, names: &[&str]) -> Vec<Value> {
        let sql = format!("{VERSIONS} ({})", vec!["?"; names.len()].join(","));
        rows(raw, &sql, names)
    }

    // The query a class's state is read with, as a lookup sends it.
    fn state_query(probe: &Probe) -> String {
        let (recording, log) = probe.recording();
        let _ = AtelierContext::validating(recording).get_cls("%Library.String");
        let (sql, _) = log.lock().unwrap().swap_remove(0);
        sql
    }

    fn methods(name: &str, body: &str) -> String {
        let methods: String = (0..300)
            .map(|i| format!("ClassMethod M{i}()\n{{\n{body}}}\n\n"))
            .collect();
        format!("Class {name}\n{{\n\n{methods}}}\n")
    }

    // A class's version: every compile changes it, also one that changes nothing, and a save
    // without a compile does not.
    #[test]
    fn time_changed_is_another_after_every_compile_and_the_same_after_a_save() {
        let Some(probe) = Probe::new() else { return };
        let raw = probe.connect();
        let time_changed = || versions(&raw, &["AscotLive.Version"])[0]["TimeChanged"].clone();
        probe.class("AscotLive.Version", "Foo");
        let first = time_changed();
        assert!(first.is_string(), "{first}");
        probe.compile("AscotLive.Version.cls");
        let second = time_changed();
        assert_ne!(second, first);
        probe.save("AscotLive.Version.cls", "Class AscotLive.Version\n{\n\n}\n");
        assert_eq!(time_changed(), second);
        probe.compile("AscotLive.Version.cls");
        assert_ne!(time_changed(), second);
    }

    // A compile removes the compiled row of its class for a moment, too short to meet here
    // each time: what is shown is that the definition stays all through, and is all there is
    // of a class not compiled.
    #[test]
    fn a_class_keeps_its_definition_while_it_compiles_and_without_a_compiled_row() {
        let Some(probe) = Probe::new() else { return };
        let raw = probe.connect();
        probe.delete("AscotLive.Defined.cls");
        probe.save("AscotLive.Defined.cls", &methods("AscotLive.Defined", ""));
        let defined = || rows(&raw, DEFINED, &["AscotLive.Defined"]).len();
        assert_eq!(defined(), 1);
        assert_eq!(versions(&raw, &["AscotLive.Defined"]).len(), 0);
        std::thread::scope(|scope| {
            let compiles = scope.spawn(|| {
                for _ in 0..10 {
                    probe.compile("AscotLive.Defined.cls");
                }
            });
            while !compiles.is_finished() {
                assert_eq!(defined(), 1);
            }
        });
        assert_eq!(versions(&raw, &["AscotLive.Defined"]).len(), 1);
    }

    // A class's state: while a compile writes the class's own members its `TimeChanged` is its
    // definition's, without an error, which is met here within some compiles; once the compile
    // has ended it is another, and the save of another text changes the definition's alone.
    #[test]
    fn a_class_has_its_definitions_time_changed_while_a_compile_writes_it() {
        let Some(probe) = Probe::new() else { return };
        let (raw, sql) = (probe.connect(), state_query(&probe));
        let state = || rows(&raw, &sql, &["AscotLive.Written"]).pop();
        let text = methods("AscotLive.Written", "");
        probe.save("AscotLive.Written.cls", &text);
        let mut written = false;
        for _ in 0..100 {
            std::thread::scope(|scope| {
                let compile = scope.spawn(|| probe.compile("AscotLive.Written.cls"));
                while !compile.is_finished() {
                    written |= state().is_some_and(|state| {
                        state["TimeChanged"] == state["Defined"] && state["ClassCompileError"] == ""
                    });
                }
            });
            if written {
                break;
            }
        }
        assert!(written);
        let compiled = state().unwrap();
        assert_ne!(compiled["TimeChanged"], compiled["Defined"]);
        assert_eq!(compiled["ClassCompileError"], "");
        let other = methods("AscotLive.Written", " Quit\n");
        probe.save("AscotLive.Written.cls", &other);
        let saved = state().unwrap();
        assert_eq!(saved["TimeChanged"], compiled["TimeChanged"]);
        assert_ne!(saved["Defined"], compiled["Defined"]);
    }

    // So no class of the system's is taken at rest for one a compile is writing.
    #[test]
    fn no_system_class_has_its_definitions_time_changed_without_a_compile_error() {
        let Some(probe) = Probe::new() else { return };
        let sql = "SELECT TOP 5 Name FROM %Dictionary.CompiledClass c WHERE Name %STARTSWITH '%' \
                   AND ClassCompileError IS NULL AND TimeChanged = (SELECT TimeChanged FROM \
                   %Dictionary.ClassDefinition WHERE Name = c.Name)";
        assert_eq!(rows(&probe.connect(), sql, &[]), [Value::Null; 0]);
    }

    // A compile that fails on a method's code leaves the class's rows as it wrote them, its
    // definition's `TimeChanged` and its error.
    #[test]
    fn a_compile_that_failed_leaves_the_definitions_time_changed_and_its_error() {
        let Some(probe) = Probe::new() else { return };
        let (raw, sql) = (probe.connect(), state_query(&probe));
        let state = || rows(&raw, &sql, &["AscotLive.Failed"]).pop().unwrap();
        probe.save("AscotLive.Failed.cls", &methods("AscotLive.Failed", ""));
        probe.compile("AscotLive.Failed.cls");
        let compiled = state();
        let broken = methods("AscotLive.Failed", " Set\n");
        probe.save("AscotLive.Failed.cls", &broken);
        assert!(probe.compiled("AscotLive.Failed.cls").is_err());
        let failed = state();
        assert_eq!(failed["TimeChanged"], failed["Defined"]);
        assert_ne!(failed["ClassCompileError"], "");
        assert_eq!(failed["Members"], compiled["Members"]);
    }

    // A document's version: its `ts`, to which `If-None-Match` gets 304, and another after a
    // save; a document that is not there gets 404 with Atelier's own answer, naming it.
    #[test]
    fn a_document_answers_its_ts_304_to_that_ts_and_404_when_there_is_none() {
        let Some(probe) = Probe::new() else { return };
        let name = "AscotLiveDoc.inc";
        probe.save(name, "ROUTINE AscotLiveDoc [Type=INC]\n#define A 1\n");
        let (status, doc) = probe.get(name, None);
        let ts = doc["result"]["ts"].as_str().unwrap_or_default();
        assert!(status == 200 && !ts.is_empty(), "{status} {doc}");
        assert_eq!(doc["result"]["content"][1], "#define A 1");
        assert_eq!(probe.get(name, Some(ts)), (304, Value::Null));
        assert_eq!(probe.get(name, Some("another")), (200, doc.clone()));
        probe.save(name, "ROUTINE AscotLiveDoc [Type=INC]\n#define A 2\n");
        let (status, saved) = probe.get(name, Some(ts));
        assert_eq!(status, 200);
        assert_ne!(saved["result"]["ts"], doc["result"]["ts"]);
        probe.delete(name);
        let (status, gone) = probe.get(name, Some(ts));
        assert_eq!(status, 404);
        assert_eq!(gone["result"]["name"], name);
    }

    #[test]
    fn the_dictionary_compares_names_exactly() {
        let Some(probe) = Probe::new() else { return };
        let raw = probe.connect();
        assert_eq!(versions(&raw, &["%Library.String"]).len(), 1);
        assert_eq!(versions(&raw, &["%library.string"]).len(), 0);
        assert_eq!(rows(&raw, DEFINED, &["%Library.String"]).len(), 1);
        assert_eq!(rows(&raw, DEFINED, &["%library.string"]).len(), 0);
    }

    // As many names as one query asks about.
    #[test]
    fn a_list_of_300_names_is_accepted() {
        let Some(probe) = Probe::new() else { return };
        let none: Vec<String> = (1..300).map(|i| format!("AscotLive.None{i}")).collect();
        let mut names: Vec<&str> = none.iter().map(String::as_str).collect();
        names.push("%Library.String");
        let answered = versions(&probe.connect(), &names);
        assert_eq!(answered.len(), 1, "{answered:?}");
        assert_eq!(answered[0]["Name"], "%Library.String");
    }

    // The list is filled to a power of two with a name it has.
    #[test]
    fn a_name_repeated_in_the_list_answers_one_row() {
        let Some(probe) = Probe::new() else { return };
        let string = "%Library.String";
        let names = [string, "%Library.Integer", string, string];
        let answered = versions(&probe.connect(), &names);
        assert_eq!(answered.len(), 2, "{answered:?}");
    }
}
