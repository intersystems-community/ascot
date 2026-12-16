//! The crate's shared data model, generated from `wit/ascot.wit` by `wit-bindgen`.
//!
//! Every `Position`, `Range`, `Diagnostic`, `InlayHint`, `ClassInfo`, `MemberInfo`, ... used by
//! `lib.rs`, `check/`, `lsp.rs` and `mcp.rs` is defined once in the WIT file and re-exported here,
//! so the native front ends and the wasm component (`bindings/js`, which the InterSystems
//! Language Server embeds) speak the same types. `GuestWorkspace` is the trait `Workspace`
//! implements to satisfy the WIT `workspace` resource; `IrisContext` is the host-provided
//! import that `atelier.rs` stands in for on native builds. The rest of this file converts
//! `details.rs`/`check/types.rs` values into those WIT records.

pub(crate) struct Component;

mod wit_bind {

    wit_bindgen::generate!({
        path: "src/wit/ascot.wit",
        additional_derives: [serde::Serialize, serde::Deserialize, schemars::JsonSchema, PartialEq, Eq, Hash],
        additional_derives_ignore: ["env"],
        // The style record's JSON spelling is the JS binding's, camelCase keys and kebab-case values,
        // so one style file serves every binding; serde would spell the Rust names otherwise. The
        // LSP-shaped records keep LSP's spelling (`newText`).
        additional_type_attributes: {
            "iris:ascot/common/style": [#[serde(rename_all = "camelCase")]],
            "iris:ascot/common/command-style": [#[serde(rename_all = "camelCase")]],
            "iris:ascot/common/function-style": [#[serde(rename_all = "camelCase")]],
            "iris:ascot/common/variable-style": [#[serde(rename_all = "camelCase")]],
            "iris:ascot/common/brace-breaks": [#[serde(rename_all = "camelCase")]],
            "iris:ascot/common/require-description": [#[serde(rename_all = "camelCase")]],
            "iris:ascot/common/inlay-hint-options": [#[serde(rename_all = "camelCase", deny_unknown_fields)] #[derive(Default)]],
            "iris:ascot/common/keyword-form": [#[serde(rename_all = "kebab-case")]],
            "iris:ascot/common/keyword-case": [#[serde(rename_all = "kebab-case")]],
            "iris:ascot/common/and-operator": [#[serde(rename_all = "kebab-case")]],
            "iris:ascot/common/text-edit": [#[serde(rename_all = "camelCase")]],
            "iris:ascot/common/workspace-edit": [#[serde(rename_all = "camelCase")]],
            "iris:ascot/common/code-action": [#[serde(rename_all = "camelCase")]],
            "iris:ascot/common/type-annotation": [#[serde(rename_all = "kebab-case")]],
            // Default goes record by record: additional_derives would reach the enums, which can't derive it.
            "iris:ascot/common/position": [#[derive(Default, PartialOrd, Ord)]],
            "iris:ascot/common/range": [#[derive(Default, PartialOrd, Ord)]],
            "iris:ascot/common/class-info": [#[derive(Default)]],
            "iris:ascot/common/routine-info": [#[derive(Default)]],
            "iris:ascot/common/sql-projection": [#[derive(Default)]],
        },
    });

    pub use exports::iris::ascot::exported::{Guest, GuestWorkspace, Workspace};
    pub use iris::ascot::common::*;
    pub use iris::ascot::imported::{Atelier, Doc, DocText, Env, IrisContext};

    #[cfg(target_arch = "wasm32")]
    use super::Component;
    #[cfg(target_arch = "wasm32")]
    export!(Component);
}

impl std::fmt::Display for bindings::AndOperator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            bindings::AndOperator::Comma => ",",
            bindings::AndOperator::DoubleAmpersand => "&&",
        })
    }
}

impl bindings::Location {
    pub fn new(uri: String, range: bindings::Range) -> Self {
        Self { uri, range }
    }
}

use std::ops::Deref;

use crate::check::keywords::{self, MethodKeywords, Procedure, QueryKeywords, View};

pub use wit_bind::*;

use crate::{
    bindings, check, cos,
    details::{self, MethodDetails},
};

impl From<&details::IndexDetails> for wit_bind::IndexInfo {
    fn from(index: &details::IndexDetails) -> Self {
        Self {
            on: index.on.as_ref().map(|keys| {
                keys.iter()
                    .map(|key| wit_bind::IndexKey {
                        property: key.property.it.clone(),
                        subscript: key.subscript,
                        collation: key.collation.clone(),
                    })
                    .collect()
            }),
            abstract_: index.abstract_,
            condition: index.condition.clone(),
            coshard_with: index.coshard_with.clone(),
            data: index.data.clone(),
            deferred: index.deferred,
            extent: index.extent,
            id_key: index.id_key,
            internal: index.internal,
            primary_key: index.primary_key,
            shard_key: index.shard_key,
            sql_name: index.sql_name.clone(),
            type_: index.type_,
            unique: index.unique,
        }
    }
}

impl std::fmt::Display for wit_bind::Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.uri, self.range)
    }
}

impl std::fmt::Display for wit_bind::Range {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.end.line == self.start.line {
            write!(f, "{}-{}", self.start, self.end.character + 1)
        } else {
            write!(f, "{}", self.start)
        }
    }
}

impl std::fmt::Display for wit_bind::Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.line + 1, self.character + 1)
    }
}

impl std::fmt::Display for wit_bind::DiagnosticRelatedInformation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.location, self.message)
    }
}

impl wit_bind::Diagnostic {
    pub fn describe(&self) -> String {
        let mut s = format!(":{} - {} [{}]\n", self.range, self.message, self.code);
        for related in &self.related_information {
            s += &format!("- {}\n", related);
        }
        s
    }
}

impl Range {
    pub fn point(position: Position) -> Self {
        Self {
            start: position,
            end: position,
        }
    }

    pub fn map(self, mut f: impl FnMut(Position) -> Position) -> Self {
        Self {
            start: f(self.start),
            end: f(self.end),
        }
    }
}

impl From<&check::types::FormalArg> for wit_bind::NormalArg {
    fn from(arg: &check::types::FormalArg) -> Self {
        Self {
            mode: arg.mode,
            name: arg.name.clone(),
            t: arg.ty.as_ref().map(|ty| ty.to_string()),
            default: arg.default.clone(),
        }
    }
}

impl From<&check::types::FormalArg> for wit_bind::VariadicArg {
    fn from(arg: &check::types::FormalArg) -> Self {
        Self {
            mode: arg.mode,
            name: arg.name.clone(),
            t: arg.ty.as_ref().map(|ty| ty.to_string()),
        }
    }
}

// How SQL reaches a member projected as `procedure` and `view`, when it does.
fn sql_projection(procedure: Option<&Procedure>, view: Option<&View>) -> Option<SqlProjection> {
    (procedure.is_some() || view.is_some()).then(|| SqlProjection {
        procedure: procedure.is_some(),
        name: procedure.and_then(|procedure| procedure.name.clone()),
        view: view.is_some(),
        view_name: view.and_then(|view| view.name.clone()),
    })
}

impl wit_bind::Signature {
    fn of_method(details: &MethodDetails, keywords: &MethodKeywords) -> Self {
        bindings::Signature {
            normal: details
                .normal_args
                .iter()
                .map(Deref::deref)
                .map(bindings::NormalArg::from)
                .collect(),
            variadic: details
                .variadic_arg
                .as_deref()
                .map(bindings::VariadicArg::from),
            t: details.out.it.as_ref().map(|t| t.to_string()),
            procedure_block: Some(
                details
                    .procedure_block
                    .as_ref()
                    .map_or(vec![], |x| x.iter().map(|x| x.to_string()).collect()),
            ),
            sql: sql_projection(keywords.procedure(), None),
        }
    }
}

impl wit_bind::MemberKind {
    // `member` of `cls` as IRIS tells one.
    pub(crate) fn of(cls: &details::ClassDetails, member: &details::MemberDetails) -> Self {
        use crate::details::MemberKindSpecificDetails;
        match &member.kind {
            MemberKindSpecificDetails::MethodOrClassMethod(m) => {
                let keywords = keywords::of_method(cls, m).value;
                let signature = wit_bind::Signature::of_method(m, &keywords);
                if m.is_class_method {
                    MemberKind::ClassMethod(signature)
                } else {
                    MemberKind::Method(signature)
                }
            }
            MemberKindSpecificDetails::ClientMethod => {
                MemberKind::ClientMethod(wit_bind::Signature {
                    normal: vec![],
                    variadic: None,
                    t: None,
                    procedure_block: None,
                    sql: None,
                })
            }
            MemberKindSpecificDetails::Property {
                ty,
                collection,
                multidimensional,
                sql_field_name,
                cardinality,
                ..
            } => {
                let multidimensional = *multidimensional;
                let sql_field_name = sql_field_name.as_ref().map(|name| name.it.clone());
                // A `many`/`children` relationship was read as the collection of the related
                // objects (see `details`); reported as the relationship it is.
                if cardinality.is_some() {
                    return MemberKind::Relationship(wit_bind::RelationshipInfo {
                        t: match (cardinality, ty) {
                            (
                                Some(Cardinality::Many | Cardinality::Children),
                                Some(check::types::Ty::OREF(check::types::ClsOrIns::Ins(cls))),
                            ) => cls.param("ELEMENTTYPE"),
                            _ => ty.as_ref().map(|t| t.to_string()),
                        },
                        cardinality: *cardinality,
                        sql_field_name,
                    });
                }
                MemberKind::Property(match collection {
                    Some((kind, element)) => wit_bind::PropertyInfo {
                        t: Some(element.to_string()),
                        collection: Some(*kind),
                        multidimensional,
                        sql_field_name,
                    },
                    None => wit_bind::PropertyInfo {
                        t: ty.as_ref().map(|t| t.to_string()),
                        collection: None,
                        multidimensional,
                        sql_field_name,
                    },
                })
            }
            // The meta-type as written (`INTEGER`), which is what IRIS reports too; `ty` is
            // ascot's reading of it.
            MemberKindSpecificDetails::Parameter {
                as_type, default, ..
            } => MemberKind::Parameter(wit_bind::ParameterInfo {
                t: as_type.clone(),
                v: default.clone(),
            }),
            MemberKindSpecificDetails::ForeignKey => MemberKind::ForeignKey,
            MemberKindSpecificDetails::Index(index) => MemberKind::Index(index.into()),
            MemberKindSpecificDetails::Projection => MemberKind::Projection,
            MemberKindSpecificDetails::Trigger => MemberKind::Trigger,
            MemberKindSpecificDetails::XData => MemberKind::XData,
            MemberKindSpecificDetails::Storage => MemberKind::Storage,
            MemberKindSpecificDetails::Query {
                normal_args,
                variadic_arg,
                ty,
                keywords,
            } => MemberKind::Query(wit_bind::Signature {
                normal: normal_args
                    .iter()
                    .map(Deref::deref)
                    .map(bindings::NormalArg::from)
                    .collect(),
                variadic: variadic_arg.as_deref().map(bindings::VariadicArg::from),
                t: ty.as_ref().map(|t| t.to_string()),
                procedure_block: None,
                sql: {
                    let QueryKeywords { procedure, view } = keywords::of_query(keywords).value;
                    sql_projection(procedure.as_ref(), view.as_ref())
                },
            }),
        }
    }
}

// The keyword the member is declared with.
pub(crate) fn member_keyword(kind: &wit_bind::MemberKind) -> &'static str {
    match kind {
        MemberKind::Method(_) => "Method",
        MemberKind::ClassMethod(_) => "ClassMethod",
        MemberKind::ClientMethod(_) => "ClientMethod",
        MemberKind::Property(_) => "Property",
        MemberKind::Relationship(_) => "Relationship",
        MemberKind::Parameter(_) => "Parameter",
        MemberKind::ForeignKey => "ForeignKey",
        MemberKind::Index(_) => "Index",
        MemberKind::Projection => "Projection",
        MemberKind::Trigger => "Trigger",
        MemberKind::XData => "XData",
        MemberKind::Storage => "Storage",
        MemberKind::Query(_) => "Query",
    }
}

pub(crate) fn member_kind_to_symbol_kind(kind: &wit_bind::MemberKind) -> wit_bind::SymbolKind {
    match kind {
        MemberKind::Method(_) | MemberKind::ClassMethod(_) | MemberKind::ClientMethod(_) => {
            SymbolKind::Method
        }
        MemberKind::Property(_) | MemberKind::Relationship(_) => SymbolKind::Property,
        MemberKind::Parameter(_) => SymbolKind::Constant,
        MemberKind::ForeignKey => SymbolKind::Key,
        MemberKind::Index(_) => SymbolKind::Array,
        MemberKind::Projection => SymbolKind::Interface,
        MemberKind::Trigger => SymbolKind::Event,
        MemberKind::XData => SymbolKind::Struct,
        MemberKind::Storage => SymbolKind::Object,
        MemberKind::Query(_) => SymbolKind::Function,
    }
}

impl wit_bind::MemberInfo {
    // `member` of `cls` as IRIS tells one.
    pub(crate) fn of(cls: &details::ClassDetails, member: &details::MemberDetails) -> Self {
        MemberInfo {
            doc: member.doc.clone(),
            name: member.name.it.clone(),
            aliases: vec![],
            deprecated: member.deprecated,
            final_: member.final_,
            kind: wit_bind::MemberKind::of(cls, member),
            uri: None,
            origin: None,
        }
    }
}

impl From<&details::ClassDetails> for wit_bind::ClassInfo {
    fn from(details: &details::ClassDetails) -> Self {
        let k = &details.keywords;
        Self {
            doc: details.doc.clone(),
            name: details.name.it.clone(),
            extends: details.extends.iter().map(|sup| sup.it.clone()).collect(),
            storage: None,
            members: details
                .members
                .in_order()
                .into_iter()
                .map(|member| wit_bind::MemberInfo::of(details, member))
                .collect(),
            include: details.include_names.iter().map(|i| i.it.clone()).collect(),
            import: Some(details.imports.clone()).filter(|imports| !imports.is_empty()),
            // `exported.workspace.query-cls` already returns this class's real uri as its own
            // tuple element -- redundant to repeat it here.
            uri: None,
            class_type: k.class_type.flatten(),
            deprecated: k.deprecated,
            abstract_: k.abstract_,
            final_: k.final_,
            inheritance: k.inheritance,
            language: k.language,
            procedure_block: k.procedure_block,
            property_class: k.property_class.clone(),
            sql_table_name: k.sql_table_name.as_ref().map(|name| name.it.clone()),
            sql_row_id_name: k.sql_row_id_name.clone(),
        }
    }
}

// The grammar's spellings to the host's enums, variant for variant.
macro_rules! same_variants {
    ($($t:ident { $($v:ident),* $(,)? })*) => {$(
        impl From<&cos::$t> for $t {
            fn from(value: &cos::$t) -> Self {
                match value { $(cos::$t::$v(_) => Self::$v,)* }
            }
        }
    )*};
}

same_variants! {
    ClassType { Datatype, Dynamic, Index, Literal, Persistent, Serial, Stream, View }
    Inheritance { Left, Right }
    Cardinality { One, Many, Parent, Children }
}

impl From<&cos::CollectionKind> for CollectionKind {
    fn from(kind: &cos::CollectionKind) -> Self {
        match kind {
            cos::CollectionKind::ListOf(..) => Self::List,
            cos::CollectionKind::ArrayOf(..) => Self::Array,
        }
    }
}

impl From<&cos::MethodLanguage> for Language {
    fn from(language: &cos::MethodLanguage) -> Self {
        match language {
            cos::MethodLanguage::ObjectScript(_) | cos::MethodLanguage::Cache(_) => {
                Self::Objectscript
            }
            cos::MethodLanguage::Python(_) => Self::Python,
            cos::MethodLanguage::TSQL(_) => Self::Tsql,
            cos::MethodLanguage::ISPL(_) => Self::Ispl,
            cos::MethodLanguage::JavaScript(_) => Self::Javascript,
            cos::MethodLanguage::MVBasic(_) => Self::Mvbasic,
        }
    }
}
