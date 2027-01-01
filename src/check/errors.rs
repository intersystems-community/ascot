//! Every diagnostic the checker can raise, as the `TypeErrorKind` enum, with its message text,
//! severity and related-information locations (`TypeError` converts into `bindings::Diagnostic`).
//!
//! `QuasiTypeError` is an error found before its source range is known; rules in `mod.rs` attach
//! the range with `IntoTypeError::with_range`. Adding or rewording a user-visible message means
//! editing this file.

use crate::{
    bindings::{DiagnosticRelatedInformation, DiagnosticSeverity, Location, Range, RefMode},
    check::{keywords, types::*},
};

#[derive(Debug)]
pub enum QuasiTypeError {
    WithoutRange(TypeErrorKind, Vec<DiagnosticRelatedInformation>),
    WithRange(TypeError),
}

impl QuasiTypeError {
    pub fn into_error(self, f: impl FnOnce() -> Range) -> TypeError {
        match self {
            QuasiTypeError::WithoutRange(kind, related_information) => {
                TypeError::new(kind, f(), related_information)
            }
            QuasiTypeError::WithRange(err) => err,
        }
    }

    pub(crate) fn return_nothing_for_x(wanted: Ty, declared_at: Location) -> Self {
        Self::WithoutRange(
            TypeErrorKind::ReturnNothingForX { wanted },
            related(declared_at, "A return type is declared."),
        )
    }

    pub(crate) fn return_x_for_nothing(actual: Ty, declared_at: Location) -> Self {
        Self::WithoutRange(
            TypeErrorKind::ReturnXForNothing { actual },
            related(declared_at, "No return type is declared."),
        )
    }

    pub(crate) fn quit_x_in_control(actual: Ty, location_of_control: Location) -> Self {
        Self::WithoutRange(
            TypeErrorKind::QuitXInControl { actual },
            related(location_of_control, "The control operation."),
        )
    }

    pub fn undefined() -> Self {
        TypeErrorKind::Undefined { expr: Detail(None) }.into()
    }

    pub fn maybe_undefined(ty: Ty) -> Self {
        TypeErrorKind::MaybeUndefined {
            ty,
            expr: Detail(None),
        }
        .into()
    }

    // Fills in `Undefined`/`MaybeUndefined`'s expression text — the only two kinds that benefit
    // from echoing the source back, since every other kind already names what's wrong. Called
    // once, by the outermost ranged expression wrapping the failure (see `CheckExpr` in
    // `check::mod`), so the text always matches whatever the diagnostic's range highlights.
    pub(crate) fn with_expr_text(mut self, text: impl FnOnce() -> String) -> Self {
        if let Self::WithoutRange(
            TypeErrorKind::Undefined { expr } | TypeErrorKind::MaybeUndefined { expr, .. },
            _,
        ) = &mut self
            && expr.0.is_none()
        {
            expr.0 = Some(text());
        }
        self
    }

    pub fn too_few_arguments(next_arg: String, declared_at: Option<Location>) -> Self {
        Self::WithoutRange(
            TypeErrorKind::TooFewArguments { next_arg },
            declared_at
                .map(|location| {
                    related(
                        location,
                        "Parameter declared here — add a default value to make it optional.",
                    )
                })
                .unwrap_or_default(),
        )
    }

    pub fn cannot_find_member(
        cls: String,
        mem: String,
        suggestions: Vec<String>,
        has_get: bool,
    ) -> Self {
        TypeErrorKind::CannotFindMember {
            dynamic: DynamicGet(has_get.then(|| mem.clone())),
            cls,
            mem,
            suggestions: Suggestions(suggestions),
        }
        .into()
    }
}

impl From<TypeErrorKind> for QuasiTypeError {
    fn from(kind: TypeErrorKind) -> Self {
        Self::WithoutRange(kind, vec![])
    }
}

impl From<TypeError> for QuasiTypeError {
    fn from(err: TypeError) -> Self {
        Self::WithRange(err)
    }
}

fn related(location: Location, message: &str) -> Vec<DiagnosticRelatedInformation> {
    vec![DiagnosticRelatedInformation {
        location,
        message: message.into(),
    }]
}

pub trait IntoTypeError<T> {
    fn with_range(self, f: impl FnOnce() -> Range) -> Result<T, TypeError>;
}

impl<T> IntoTypeError<T> for Result<T, QuasiTypeError> {
    fn with_range(self, f: impl FnOnce() -> Range) -> Result<T, TypeError> {
        self.map_err(|e| e.into_error(f))
    }
}

// Declares `TypeErrorKind` with each variant's diagnostic code next to it, so the code, its
// entry in the reference and the code shown in its docs all come from one place.
// Each variant's `#[message]` is its message, with its fields in `{braces}`; its doc comment, if
// any, explains it. `#[severity]` names a `DiagnosticSeverity` variant.
macro_rules! type_error_kinds {
    ($(
        $(#[doc = $doc:literal])*
        #[code = $code:literal]
        #[severity = $severity:ident]
        #[message = $message:literal]
        $variant:ident
        $({ $( $(#[doc = $fdoc:literal])* $field:ident: $fty:ty ),* $(,)? })?,
    )*) => {
        /// Every kind of diagnostic ascot reports.
        ///
        /// Each has a code, e.g. `A1234`, that clients can filter or key quick fixes on. A code is
        /// fixed once assigned and never reused, whatever later happens to the variant's name or
        /// message; it is random, so it says nothing about the kind.
        ///
        /// Each kind's first line is its message, with its fields in `{braces}`.
        #[derive(Debug)]
        pub enum TypeErrorKind {
            $(
                #[doc = $message]
                #[doc = ""]
                $(#[doc = $doc])*
                #[doc = ""]
                #[doc = concat!("Code: `", $code, "`, severity: ", stringify!($severity))]
                #[doc(alias = $code)]
                $variant $({ $( $(#[doc = $fdoc])* $field: $fty ),* })?,
            )*
        }

        impl std::fmt::Display for TypeErrorKind {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    $(Self::$variant $({ $($field),* })? => {
                        write!(f, $message $($(, $field = $field)*)?)
                    })*
                }
            }
        }

        impl TypeErrorKind {
            pub const CODES: &[&str] = &[$($code,)*];

            /// Every kind's code and doc comment, whose ```` ```objectscript ```` blocks are the
            /// examples `tests/examples.rs` and `scripts/verify-examples.py` check.
            pub const DOCS: &[(&str, &str)] = &[$(($code, concat!($($doc, "\n",)*)),)*];

            /// Every kind's code, severity and message template, for `reference::pages`.
            pub const REFERENCE: &[(&str, DiagnosticSeverity, &str)] =
                &[$(($code, DiagnosticSeverity::$severity, $message),)*];

            /// This kind's diagnostic code.
            pub fn code(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => $code,)*
                }
            }

            pub fn severity(&self) -> DiagnosticSeverity {
                match self {
                    $(Self::$variant { .. } => DiagnosticSeverity::$severity,)*
                }
            }

            /// This kind's page in the reference of the running version, `docs/<version>` on
            /// GitHub Pages, which `reference::pages` renders.
            pub fn code_description(&self) -> String {
                format!(
                    "https://intersystems-community.github.io/ascot/{}/{}",
                    env!("CARGO_PKG_VERSION"),
                    self.code()
                )
            }
        }
    };
}

type_error_kinds! {
    /// `##class(X)` names a class that is neither in the workspace nor on the IRIS instance. IRIS
    /// compiles the call and raises `<CLASS DOES NOT EXIST>` when it runs. A member used on a value
    /// declared `As X` is reported too. Without an IRIS instance (`--iris none`), a property,
    /// formal argument, return type or `Extends` naming `X` is also reported. IRIS refuses to
    /// compile that class if `X` does not exist (`ERROR #5373`). Fix the name, open the class's
    /// file, or check against an IRIS instance (`--iris`).
    ///
    /// ```objectscript raises=<CLASS DOES NOT EXIST> do ##class(Demo.MissingClass).Call()
    /// Class Demo.MissingClass
    /// {
    ///
    /// ClassMethod Call() As %String
    /// {
    ///     Quit ##class(Nope.Missing).Hello() //! A8061
    /// }
    ///
    /// }
    /// ```
    #[code = "A8061"]
    #[severity = Error]
    #[message = "Cannot find class '{cls}' in the workspace or on the IRIS instance"]
    CannotFindClass { cls: String },
    /// A class name written without a package is looked for in the package of the class that
    /// writes it and in the packages that class imports. Here more than one of them has a class
    /// of that name. IRIS refuses to compile the class: `Class name conflict` (`MPP5070` or
    /// `ERROR #5070`) for a `##class()`, a formal argument or a return type, and `ERROR #5373` for
    /// a superclass, the type of a property, relationship, projection or index, the class a foreign
    /// key references, and a class named by `CompileAfter`, `DependsOn` or `PropertyClass`.
    ///
    /// ```objectscript
    /// Class Demo.Shop.Account Extends %RegisteredObject
    /// {
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Class Demo.Bank.Account Extends %RegisteredObject
    /// {
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Import (Demo.Shop, Demo.Bank)
    ///
    /// Class Demo.AmbiguousClassName
    /// {
    ///
    /// Property Owner As Account; //! A8062
    ///
    /// ClassMethod Open() As %RegisteredObject
    /// {
    ///     Quit ##class(Account).%New() //! A8062
    /// }
    ///
    /// }
    /// ```
    #[code = "A8062"]
    #[severity = Error]
    #[message = "Class name '{name}' is ambiguous: {classes}"]
    AmbiguousClassName { name: String, classes: String },
    /// A class name written without a package in a `#dim` is looked for in the package of the
    /// class that writes it and in the packages that class imports. Here more than one of them
    /// has a class of that name. IRIS compiles the class, since it ignores the class a `#dim`
    /// names, but the declaration does not say which class is meant. Write the name with its
    /// package.
    ///
    /// ```objectscript
    /// Class Demo.Shop.Invoice Extends %RegisteredObject
    /// {
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Class Demo.Bank.Invoice Extends %RegisteredObject
    /// {
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Import (Demo.Shop, Demo.Bank)
    ///
    /// Class Demo.AmbiguousDimClassName
    /// {
    ///
    /// ClassMethod Open() As %RegisteredObject
    /// {
    ///     #dim invoice As Invoice = ##class(Demo.Shop.Invoice).%New() //! A8063
    ///     Quit invoice
    /// }
    ///
    /// }
    /// ```
    #[code = "A8063"]
    #[severity = Warning]
    #[message = "Class name '{name}' is ambiguous: {classes}"]
    AmbiguousDimClassName { name: String, classes: String },
    /// A property, formal argument, return type or `Extends` names a class that is neither in the
    /// workspace nor on the IRIS instance. IRIS refuses to compile the class (`ERROR #5373`). Fix
    /// the name, or open the class's file in the workspace. Without an IRIS instance
    /// (`--iris none`), the same reference is A8061.
    ///
    /// ```objectscript rejected
    /// Class Demo.UnconfirmedClass
    /// {
    ///
    /// Property Owner As Demo.Nobody; //! A1054
    ///
    /// }
    /// ```
    #[code = "A1054"]
    #[severity = Information]
    #[message = "Cannot find class '{cls}' in the workspace or on the IRIS instance"]
    UnconfirmedClass { cls: String },
    /// Neither the class nor any superclass declares a member of that name, and IRIS generates
    /// none. The nearest declared names follow as suggestions. IRIS refuses to compile `..Name` for
    /// a member the class lacks (`MPP5376`, or `MPP5392` for a method call). `obj.Name` or
    /// `##class(X).Name()` compiles and raises `<PROPERTY DOES NOT EXIST>` or
    /// `<METHOD DOES NOT EXIST>` when it runs. A value that is always `""` is no object, so any
    /// member of it raises `<INVALID OREF>`. Spell the member as the class declares it, or declare
    /// it.
    ///
    /// ```objectscript
    /// Class Demo.MissingMember
    /// {
    ///
    /// Property Name As %String;
    ///
    /// Method Greet() As %String
    /// {
    ///     Quit "Hello, " _ ..Nmae //! A3139
    /// }
    ///
    /// }
    /// ```
    #[code = "A3139"]
    #[severity = Error]
    #[message = "Cannot find member '{mem}' in {cls}{suggestions}{dynamic}"]
    CannotFindMember {
        cls: String,
        mem: String,
        suggestions: Suggestions,
        dynamic: DynamicGet,
    },
    /// The code reads a class parameter from an object or a named class, as in `obj.#LIMIT` or
    /// `##class(Demo.Config).#LIMIT`, and neither that class nor any superclass declares it. The
    /// nearest declared names follow as suggestions. IRIS compiles the read and it gives `""` when
    /// the code runs, unlike `..#LIMIT`, which IRIS refuses to compile. Spell the class parameter
    /// as the class declares it, or declare it.
    ///
    /// ```objectscript compiles
    /// Class Demo.MissingParameter
    /// {
    ///
    /// Parameter LIMIT = 10;
    ///
    /// ClassMethod Read() As %String
    /// {
    ///     Quit ##class(Demo.MissingParameter).#LIMT //! A5306
    /// }
    ///
    /// }
    /// ```
    #[code = "A5306"]
    #[severity = Warning]
    #[message = "Cannot find parameter '{mem}' in {cls}, so the read gives \"\"{suggestions}"]
    CannotFindParameter {
        cls: String,
        mem: String,
        suggestions: Suggestions,
    },
    /// The value's declared class is abstract, and neither it nor any superclass declares the
    /// member. The nearest declared names follow as suggestions. When the code runs, the value is
    /// an instance of some subclass, which may have the member. IRIS compiles the reference and
    /// raises `<PROPERTY DOES NOT EXIST>` or `<METHOD DOES NOT EXIST>` when that subclass lacks it.
    /// Declare the member on the abstract class, or declare the value as the subclass that has it.
    ///
    /// ```objectscript compiles
    /// Class Demo.CannotFindMemberOnAbstract Extends %RegisteredObject [ Abstract ]
    /// {
    ///
    /// Method Area() As %Numeric [ Abstract ]
    /// {
    /// }
    ///
    /// ClassMethod Describe(shape As Demo.CannotFindMemberOnAbstract) As %String
    /// {
    ///     Quit "Perimeter: " _ shape.Perimeter() //! A4718
    /// }
    ///
    /// }
    /// ```
    #[code = "A4718"]
    #[severity = Warning]
    #[message = "Cannot find member '{mem}' in {cls}, an abstract class whose subclass here may have it{suggestions}"]
    CannotFindMemberOnAbstract {
        cls: String,
        mem: String,
        suggestions: Suggestions,
    },
    /// The class or one of its superclasses is one ascot cannot read, and no class ascot can read
    /// declares the member. That class is neither in the workspace nor on the IRIS instance, or its
    /// workspace file does not parse. It may declare the member, which ascot therefore takes as
    /// present and untyped. Open that class's file in the workspace, or check against an IRIS
    /// instance (`--iris`). Without an IRIS instance (`--iris none`), every system superclass is
    /// such a class, and the `Extends` naming it is A8061.
    ///
    /// ```objectscript env=none
    /// Class Demo.UnconfirmedMember Extends %Persistent //! A8061
    /// {
    ///
    /// Method Store() As %Status //! A8061
    /// {
    ///     Quit ..%Save() //! A9360
    /// }
    ///
    /// }
    /// ```
    #[code = "A9360"]
    #[severity = Information]
    #[message = "Cannot confirm '{mem}' exists on {on}{cls}: its hierarchy includes {unseen}"]
    UnconfirmedMember {
        cls: String,
        mem: String,
        on: SuperclassOf,
        unseen: UnseenClass,
    },
    /// `Extends` names a class declared `[ Final ]`, which no class may extend. IRIS refuses to
    /// compile the class (`ERROR #5254`). Extend another class, or drop `Final` from the
    /// superclass.
    ///
    /// ```objectscript
    /// Class Demo.Sealed Extends %RegisteredObject [ Final ]
    /// {
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Class Demo.Opened Extends Demo.Sealed //! A5254
    /// {
    ///
    /// }
    /// ```
    #[code = "A5254"]
    #[severity = Error]
    #[message = "Cannot inherit from final class '{cls}'"]
    FinalClassInherited { cls: String },
    /// `Extends` names, after the first superclass, a class that has a class type, such as a
    /// persistent, serial, datatype or stream class. A class takes its class type from its own
    /// `ClassType` keyword, or else from its first superclass, whatever `Inheritance` says; a
    /// later superclass gives its members only. IRIS compiles the class, but `Demo.Invoice` below
    /// has no table, and `%Save` raises `<METHOD DOES NOT EXIST>`. After a persistent first
    /// superclass, a later persistent one loses its indices, unique constraints and extent. Put
    /// the class with the wanted class type first, and after it only classes without one, such as
    /// `%XML.Adaptor`.
    ///
    /// ```objectscript raises=<METHOD DOES NOT EXIST> do ##class(Demo.Invoice).%New().%Save()
    /// Class Demo.Invoice Extends (%XML.Adaptor, %Persistent) //! A2684
    /// {
    ///
    /// Property Total As %Numeric;
    ///
    /// }
    /// ```
    #[code = "A2684"]
    #[severity = Error]
    #[message = "Only the first superclass passes on its class type; the {class_type} class '{cls}' gives its members only"]
    LaterSuperclassClassType { cls: String, class_type: String },
    /// A relationship names a class whose class type is not persistent. A relationship connects two
    /// persistent objects, so IRIS refuses to compile the class: with `ERROR #5491` for a serial,
    /// datatype, stream or literal class, and with `ERROR #5002` for a dynamic, index or view class.
    /// Name a persistent class, or declare a property instead: `Property Home As Demo.Address`
    /// embeds the serial object.
    ///
    /// ```objectscript
    /// Class Demo.Address Extends %SerialObject
    /// {
    ///
    /// Property City As %String;
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Class Demo.Person Extends %Persistent
    /// {
    ///
    /// Relationship Home As Demo.Address [ Cardinality = one, Inverse = Residents ]; //! A5491
    ///
    /// }
    /// ```
    #[code = "A5491"]
    #[severity = Error]
    #[message = "A relationship's class must be persistent, and '{cls}' has class type {class_type}, which IRIS refuses (ERROR #{error})"]
    RelationshipClassNotPersistent { cls: String, class_type: String, error: u16 },
    /// The class after `As` in an index is not an index class. `Index Name On (Property) As Class`
    /// builds the index with a class whose class type is `index`, such as a subclass of
    /// `%Library.FunctionalIndex`. IRIS refuses to compile the class (`ERROR #5250`). Name an
    /// index class; a collation belongs to the property: `On Property As Exact`.
    ///
    /// ```objectscript
    /// Class Demo.Tally Extends %RegisteredObject
    /// {
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Class Demo.IndexClassNotIndex Extends %Persistent
    /// {
    ///
    /// Property Code As %String;
    ///
    /// Index ByCode On (Code) As Demo.Tally; //! A5250
    ///
    /// }
    /// ```
    #[code = "A5250"]
    #[severity = Error]
    #[message = "An index's class must be an index class, and '{cls}' is not one, which IRIS refuses (ERROR #5250)"]
    IndexClassNotIndex { cls: String },
    /// A relationship names a class that has no class type, such as one that extends
    /// `%RegisteredObject` or has no superclass. IRIS compiles it, but the documentation,
    /// [Defining and Using Relationships](https://docs.intersystems.com/irislatest/csp/docbook/DocBook.UI.Page.cls?KEY=GOBJ_relationships),
    /// says: "Relationships can only be defined for persistent classes." Of the class a
    /// relationship names it says: "This must be a persistent class." Make the class persistent.
    ///
    /// ```objectscript
    /// Class Demo.Invoice Extends %Persistent
    /// {
    ///
    /// Relationship Lines As Demo.InvoiceLine [ Cardinality = many, Inverse = Invoice ]; //! A5713
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Class Demo.InvoiceLine Extends %RegisteredObject
    /// {
    ///
    /// Relationship Invoice As Demo.Invoice [ Cardinality = one, Inverse = Lines ];
    ///
    /// }
    /// ```
    #[code = "A5713"]
    #[severity = Warning]
    #[message = "The IRIS documentation says \"Relationships can only be defined for persistent classes\", and '{cls}' is not persistent"]
    RelationshipClassNoClassType { cls: String },
    /// The class redeclares a method, property or class parameter that a superclass declares
    /// `[ Final ]`. IRIS refuses to compile the class (`ERROR #5272`). Remove the redeclaration, or
    /// drop `Final` from the superclass's member.
    ///
    /// ```objectscript
    /// Class Demo.Account Extends %RegisteredObject
    /// {
    ///
    /// Method Balance() As %Integer [ Final ]
    /// {
    ///     Quit 0
    /// }
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Class Demo.Savings Extends Demo.Account
    /// {
    ///
    /// Method Balance() As %Integer //! A5272
    /// {
    ///     Quit 1
    /// }
    ///
    /// }
    /// ```
    #[code = "A5272"]
    #[severity = Error]
    #[message = "Cannot change final {kind} '{name}' of {cls}"]
    FinalMemberChanged {
        kind: String,
        name: String,
        cls: String,
    },
    /// The code refers to a class, method, property or class parameter that is declared
    /// `[ Deprecated ]`: its author asks that new code not use it, and may remove it. IRIS compiles
    /// and runs the reference like any other. Use what the documentation of the class or member
    /// names instead. In embedded SQL a table refers to its class and a stored procedure to its
    /// method. A reference that stands in a deprecated class or member is not reported. A member
    /// stays deprecated in a subclass that inherits it. An override without the keyword is not
    /// deprecated, though its `##super` calls the deprecated method, and neither are the members
    /// or the subclasses of a deprecated class.
    ///
    /// ```objectscript
    /// Class Demo.Mailer Extends %RegisteredObject
    /// {
    ///
    /// ClassMethod Send(address As %String) As %Boolean [ Deprecated ]
    /// {
    ///     Quit ..Deliver(address)
    /// }
    ///
    /// ClassMethod Deliver(address As %String) As %Boolean
    /// {
    ///     Quit address [ "@"
    /// }
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Class Demo.Welcome Extends %RegisteredObject
    /// {
    ///
    /// ClassMethod Greet(address As %String) As %Boolean
    /// {
    ///     Quit ##class(Demo.Mailer).Send(address) //! A7318
    /// }
    ///
    /// }
    /// ```
    #[code = "A7318"]
    #[severity = Warning]
    #[message = "{what} is deprecated"]
    Deprecated { what: String },
    /// The method overrides one a superclass declares, but its formal arguments differ. It drops
    /// one, adds one without a default, or takes one differently (by value, `ByRef`, `Output`).
    /// IRIS compiles and runs the override. A caller that knows only the superclass passes the
    /// arguments the superclass declares. An argument the override does not declare is dropped, and
    /// one the caller does not pass is undefined. Keep the superclass's formal arguments. A formal
    /// argument added with a default, or as `Output`, is fine.
    ///
    /// ```objectscript compiles
    /// Class Demo.OverrideSignature Extends %Persistent
    /// {
    ///
    /// Method %OnBeforeSave() As %Status //! A1841
    /// {
    ///     Return $$$OK
    /// }
    ///
    /// }
    /// ```
    #[code = "A1841"]
    #[severity = Warning]
    #[message = "Method '{name}' overrides {cls}'s {difference}"]
    OverrideSignature {
        name: String,
        cls: String,
        difference: OverrideDifference,
    },
    /// The method overrides one a superclass declares, but a formal argument or the return type has
    /// another class. IRIS accepts the declared class or a subclass of it, and refuses any other
    /// class or a dropped return type (`ERROR #5478`). An object class's subclass is reported too:
    /// a caller that knows only the superclass may pass the declared class, and the override then
    /// fails when it runs. An `Output` formal argument may name a subclass, since the method only
    /// produces its value. For some system methods, ascot checks against a more exact declaration
    /// than IRIS has. An override of such a method may name a subclass for any formal argument, and
    /// IRIS may compile a return type that ascot reports. Use the classes the superclass declares.
    ///
    /// ```objectscript rejected
    /// Class Demo.OverrideRefused Extends %Persistent
    /// {
    ///
    /// Method %OnBeforeSave(insert As %Boolean) As %String //! A3604
    /// {
    ///     Return insert
    /// }
    ///
    /// }
    /// ```
    #[code = "A3604"]
    #[severity = Error]
    #[message = "Method '{name}' overrides {cls}'s but {difference}"]
    OverrideRefused {
        name: String,
        cls: String,
        difference: OverrideDifference,
    },
    /// A subclass redeclares a class parameter of a superclass with a different `As` type, or with
    /// a type where the superclass writes none. The superclass's methods read the parameter as the
    /// superclass declares it, and get the subclass's value. IRIS compiles the class. In the
    /// subclass, write the superclass's type or none: without one the parameter keeps it.
    ///
    /// ```objectscript compiles
    /// Class Demo.Shape
    /// {
    ///
    /// Parameter SIDES As INTEGER = 0;
    ///
    /// }
    /// ```
    ///
    /// ```objectscript compiles
    /// Class Demo.Square Extends Demo.Shape
    /// {
    ///
    /// Parameter SIDES As STRING = "four"; //! A2764
    ///
    /// }
    /// ```
    #[code = "A2764"]
    #[severity = Warning]
    #[message = "Parameter '{name}' is declared As {has} here, but {declares} in superclass {cls}"]
    OverrideParameterType {
        name: String,
        has: String,
        declares: String,
        cls: String,
    },
    /// The value of a class parameter does not fit its `As` type, written on the parameter or
    /// inherited from a superclass. The message gives the type as declared, the ObjectScript type
    /// that stands for, and what the value is. IRIS compiles the class and keeps the value as
    /// written, so `+5`, `5.0` and `"5"` are no integers, and code that reads the parameter gets
    /// a value of another type than the declaration promises. Change the value or the type.
    ///
    /// ```objectscript compiles
    /// Class Demo.ParameterValueType Extends %RegisteredObject
    /// {
    ///
    /// Parameter LIMIT As INTEGER = "ten"; //! A5127
    ///
    /// }
    /// ```
    #[code = "A5127"]
    #[severity = Warning]
    #[message = "Parameter '{name}' is declared As {meta_type} ({target}), but its value {value} is {source}"]
    ParameterValueType {
        name: String,
        meta_type: String,
        target: Ty,
        value: String,
        source: &'static str,
    },
    /// `DEFAULTGLOBAL` gives a persistent class the prefix of the globals that hold its data, so
    /// its value is a global name with the caret: with `"^Demo.Data"` the data is in
    /// `^Demo.DataD`. This value is no global name, and IRIS refuses to compile the class with
    /// `#5565: Error registering reference`. Write the name with its caret.
    ///
    /// ```objectscript
    /// Class Demo.DefaultGlobalName Extends %Persistent
    /// {
    ///
    /// Parameter DEFAULTGLOBAL = "Demo.Data"; //! A7316
    ///
    /// }
    /// ```
    #[code = "A7316"]
    #[severity = Error]
    #[message = "DEFAULTGLOBAL takes a global name with its caret, like \"^Demo.Data\", not {value}"]
    DefaultGlobalName { value: String },
    /// A parameter declared `As COSEXPRESSION` holds an ObjectScript expression in quotes, which
    /// IRIS runs each time the parameter is read. This one has no value, an empty one, or one in
    /// braces. IRIS refuses to compile the class with `#1054: Invalid expression`. Give the
    /// expression as a quoted string.
    ///
    /// ```objectscript
    /// Class Demo.ExpressionParameterWithoutValue Extends %RegisteredObject
    /// {
    ///
    /// Parameter STARTED As COSEXPRESSION; //! A6408
    ///
    /// }
    /// ```
    #[code = "A6408"]
    #[severity = Error]
    #[message = "An `As COSEXPRESSION` parameter needs an expression in quotes as its value"]
    ExpressionParameterWithoutValue,
    /// `##super()` calls the superclass's version of the method it appears in, but no superclass
    /// declares a method of that name. A `%DispatchMethod` or a property of that name in a
    /// superclass does not take its place. IRIS reports `MPP5386` when it compiles the class, and
    /// the call raises `<SYNTAX>` when it runs. Remove the call, or spell the method as the
    /// superclass does.
    ///
    /// ```objectscript
    /// Class Demo.SuperWithoutMethod Extends %RegisteredObject
    /// {
    ///
    /// Method Describe() As %String
    /// {
    ///     Quit "Demo: " _ ##super() //! A7461
    /// }
    ///
    /// }
    /// ```
    #[code = "A7461"]
    #[severity = Error]
    #[message = "No superclass of {cls} has a method '{method}' for ##super to call"]
    SuperWithoutMethod { method: String, cls: String },
    /// `$$Greet` or `$$Greet()` calls the label `Greet` as a function, but `Greet` has no formal
    /// argument list. IRIS compiles the routine and raises `<PARAMETER>` when the call runs. Add a
    /// formal argument list to `Greet`, even an empty `()`, or call it with `Do Greet` without
    /// parentheses.
    ///
    /// ```objectscript raises=<PARAMETER> do Main^Demo.Labels
    /// ROUTINE Demo.Labels
    /// Greet
    ///     Write "hi", !
    ///     Quit
    /// Main
    ///     Write $$Greet() //! A7604
    ///     Quit
    /// ```
    #[code = "A7604"]
    #[severity = Error]
    #[message = "Label '{label}' has no formal argument list, so $$ cannot call it (IRIS: <PARAMETER>)"]
    LabelNotAFunction { label: String },
    /// `Do Reprot`, `$$Reprot()`, `Goto Reprot` or `Set $ZTRAP = "Reprot"` names a label that the
    /// routine or method body does not declare. `Reprot^Other` names a label that the routine
    /// `Other` does not declare. IRIS refuses to compile a reference to a label missing from the
    /// routine or method itself (`<NOLINE>`). A call to a label that another routine lacks compiles
    /// and raises `<NOLINE>` when it runs. Spell the label as it is declared.
    ///
    /// ```objectscript
    /// ROUTINE Demo.MissingLabel
    /// Main
    ///     Do Reprot //! A6851
    ///     Quit
    /// Report
    ///     Write "report", !
    ///     Quit
    /// ```
    #[code = "A6851"]
    #[severity = Error]
    #[message = "Cannot find label '{label}' in {routine}"]
    CannotFindLabel { label: String, routine: InRoutine },
    /// `Do Report+2` calls the label `Report` at an offset. The call enters the routine at the
    /// second line after the label, counted in the compiled routine rather than the source. IRIS
    /// compiles and runs the call, unless `Report` starts a procedure block (A7217). ascot confirms
    /// that the label exists but does not follow the offset, so the call's arguments and result are
    /// not checked. A call without the offset is checked in full.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.LabelOffset
    /// Main
    ///     Do Report+2 //! A5213
    ///     Quit
    /// Report
    ///     Write "heading", !
    ///     Write "details", !
    ///     Quit
    /// ```
    #[code = "A5213"]
    #[severity = Information]
    #[message = "The label exists, but ascot does not follow the offset, so the call is not checked"]
    LabelOffset,
    /// `Do Report+1` calls the label `Report` at an offset, but `Report() { }` is a procedure
    /// block. The lines of a procedure block can be entered only through its label. IRIS compiles
    /// the call and raises `<NOLINE>` when it runs. ascot flags every offset from a block's label,
    /// even one that lands past the closing brace, which IRIS would run. Call the label without the
    /// offset.
    ///
    /// ```objectscript raises=<NOLINE> Do Main^Demo.OffsetIntoBlock
    /// ROUTINE Demo.OffsetIntoBlock
    /// Main
    ///     Do Report+1 //! A7217
    ///     Quit
    /// Report() public {
    ///     Write "heading", !
    ///     Write "details", !
    ///     Quit
    /// }
    /// ```
    #[code = "A7217"]
    #[severity = Error]
    #[message = "An offset cannot enter the procedure block at label '{label}' (IRIS: <NOLINE>)"]
    OffsetIntoProcedureBlock { label: String },
    /// A `Goto` inside a procedure block, or a `$ZTRAP` set inside it, names a label outside the
    /// block. IRIS refuses to compile the routine (`<NOLINE>`). Move the label into the block, or
    /// replace the `Goto` with a `Do` of the label followed by `Quit`.
    ///
    /// ```objectscript
    /// ROUTINE Demo.GotoOutOfBlock
    /// Main(count) {
    ///     If count < 1 Goto Empty //! A1073
    ///     Write count, " items", !
    ///     Quit
    /// }
    /// Empty
    ///     Write "nothing to report", !
    ///     Quit
    /// ```
    #[code = "A1073"]
    #[severity = Error]
    #[message = "Label '{label}' is outside this procedure block, which GOTO cannot leave"]
    GotoOutOfBlock { label: String },
    /// The label `Next` stands inside the braces of an `If` or similar block in a routine or method
    /// body. IRIS compiles and runs such code, and any `Goto` or `Do` in the body reaches the
    /// label. ascot does not follow a label inside braces, so the checks after it may be
    /// incomplete. Move the label to the top level of the body, or replace the `Goto` with a
    /// `While` loop.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.LabelInBlock
    /// Main(count)
    ///     If count > 0 {
    /// Next //! A7408
    ///         Write count, !
    ///         Set count = count - 1
    ///         If count > 0 Goto Next
    ///         Quit
    ///     }
    ///     Quit
    /// ```
    #[code = "A7408"]
    #[severity = Warning]
    #[message = "Label '{label}' is inside braces, where ascot does not follow labels, so the checks after it may be incomplete"]
    LabelInBlock { label: String },
    /// The label `Next` stands inside the braces of the `For` loop. IRIS compiles and runs such
    /// code. ascot does not check a loop that holds a label: nothing inside the loop is reported,
    /// and after it every variable may hold any value. Move the label out of the loop, or
    /// replace the `Goto` with a `Continue`, to have the loop checked.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.LabelInLoop
    /// Main(count)
    ///     For i = 1:1:count { //! A9472
    /// Next
    ///         Set i = i + 1
    ///         If i # 3 = 0 Goto Next
    ///         Write i, !
    ///     }
    ///     Quit
    /// ```
    #[code = "A9472"]
    #[severity = Information]
    #[message = "This loop holds a label inside its braces; ascot does not check such a loop"]
    LabelInLoop,
    /// `Label^Routine` or `^Routine` names a routine that is not in the workspace. With
    /// `--iris none` there is no IRIS instance to look it up in, so ascot cannot check the call's
    /// label or arguments. IRIS compiles the call, and raises `<NOROUTINE>` when it runs if the
    /// routine does not exist. Open the routine in the workspace, or check against an IRIS instance
    /// with `--iris`.
    ///
    /// ```objectscript env=none compiles
    /// ROUTINE Demo.UnknownRoutine
    /// Main
    ///     Do Nightly^Demo.Reports //! A3303
    ///     Quit
    /// ```
    #[code = "A3303"]
    #[severity = Warning]
    #[message = "Cannot find routine '{routine}' in the workspace; there is no IRIS environment to check against"]
    CannotFindRoutine { routine: String },
    /// `Label^Routine` or `^Routine` names a routine that is neither in the workspace nor on the
    /// IRIS instance. IRIS compiles the call and raises `<NOROUTINE>` when it runs. Fix the routine
    /// name, or open the routine in the workspace.
    ///
    /// ```objectscript raises=<NOROUTINE> do Main^Demo.MissingRoutine
    /// ROUTINE Demo.MissingRoutine
    /// Main
    ///     Do Cleanup^Demo.Housekeeping //! A4439
    ///     Quit
    /// ```
    #[code = "A4439"]
    #[severity = Error]
    #[message = "Cannot find routine '{routine}' in the workspace or on the IRIS instance"]
    RoutineNotOnIris { routine: String },
    /// `Label^Routine` or `^Routine` names a routine that is not in the workspace. The IRIS
    /// instance holds only the routine's object code, or source that ascot cannot parse, so its
    /// labels are unknown. ascot cannot check the call's label or arguments. IRIS compiles and runs
    /// the call like any other. Open the routine's source in the workspace to have the call
    /// checked.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.CompiledRoutine
    /// Main
    ///     Do ^%SYS.LICENSE //! A3794
    ///     Quit
    /// ```
    #[code = "A3794"]
    #[severity = Information]
    #[message = "The labels of routine '{routine}' aren't known, so calls into it can't be checked precisely"]
    RoutineWithoutSource { routine: String },
    /// `#include Name` in a routine or method body, or `Include Name` before a class, names an
    /// include file. That include file is neither in the workspace nor on the IRIS instance. IRIS
    /// refuses to compile the routine or class (`MPP5635`). Fix the name, or open the include file
    /// in the workspace.
    ///
    /// ```objectscript
    /// ROUTINE Demo.MissingInclude
    /// #include Demo.ReportMacros //! A7831
    /// Main
    ///     Quit
    /// ```
    #[code = "A7831"]
    #[severity = Error]
    #[message = "Cannot find include file '{name}' in the workspace or on the IRIS instance"]
    CannotFindInclude { name: String },
    /// The condition of this `#if` or `#elseif` does not expand to `1` or `0`. IRIS evaluates the
    /// condition at compile time and compiles the branch it picks. ascot does not evaluate it, so
    /// it checks this branch alone, which may not be the one IRIS compiles. To have ascot decide
    /// the branch, write a condition that expands to `1` or `0`, such as `#if $$$DEBUG` with
    /// `#define DEBUG 1`.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.UndecidedIf
    /// #define MODE "DEBUG"
    /// Main()
    ///     #if $$$MODE="DEBUG" //! A5540
    ///     Write "tracing on", !
    ///     #else
    ///     Write "tracing off", !
    ///     #endif
    ///     Quit
    /// ```
    #[code = "A5540"]
    #[severity = Information]
    #[message = "Cannot decide `{directive} {condition}`{expansion} at compile time, so its branch is assumed taken"]
    UndecidedIf {
        directive: &'static str,
        condition: String,
        expansion: Expansion,
    },
    /// The code names a class, routine or include file that is not in the workspace, and the
    /// request to the IRIS instance for it failed. The instance is down or refuses the credentials,
    /// for example, so whether it holds the name is unknown. The name is taken to exist and nothing
    /// about it is checked. Restore the connection, or check without one (`--iris none`), so that
    /// the name is checked.
    #[code = "A4471"]
    #[severity = Information]
    #[message = "Cannot look up {lookup} on the IRIS instance ({reason}), so it is taken on trust"]
    IrisLookupFailed { lookup: IrisLookup, reason: String },
    /// The body of the macro uses the macro itself, directly or through other macros, so expanding
    /// it never ends. IRIS refuses to compile the line
    /// (`MPP5649: Too many macros referenced on this line`). Have the body name the macro it meant.
    ///
    /// ```objectscript
    /// ROUTINE Demo.MacroExpansionTooDeep
    /// #define VERSION "1.0"
    /// #define BANNER "Demo "_$$$BANNER
    /// Main()
    ///     Write $$$BANNER, ! //! A5090
    ///     Quit
    /// ```
    #[code = "A5090"]
    #[severity = Error]
    #[message = "The macro '{name}' expands recursively without end"]
    MacroExpansionTooDeep { name: String },
    /// The call passes more arguments than the macro's `#define` lists. IRIS refuses to compile the
    /// line (`MPP5613: Too many arguments to macro`). Drop the extra arguments, or list every
    /// argument the macro needs in its `#define`. A macro defined with `#def1arg` takes the whole
    /// text in its parentheses, commas included, as its one argument.
    ///
    /// ```objectscript
    /// ROUTINE Demo.MacroTooManyArguments
    /// #define MAX(%a,%b) $SELECT(%a>%b:%a,1:%b)
    /// Main()
    ///     Write $$$MAX(1,2,3), ! //! A2716
    ///     Quit
    /// ```
    #[code = "A2716"]
    #[severity = Error]
    #[message = "Too many arguments to the macro '{name}', which takes {expected}"]
    MacroTooManyArguments { name: String, expected: usize },
    /// The call passes fewer arguments than the macro's `#define` lists. IRIS refuses to compile
    /// the line (`MPP5614: Not enough arguments to macro`). Pass every argument the macro's
    /// `#define` lists.
    ///
    /// ```objectscript
    /// ROUTINE Demo.MacroTooFewArguments
    /// #define BETWEEN(%value,%lo,%hi) ((%value>=%lo)&&(%value<=%hi))
    /// Main()
    ///     Write $$$BETWEEN(7,1), ! //! A6127
    ///     Quit
    /// ```
    #[code = "A6127"]
    #[severity = Error]
    #[message = "Not enough arguments to the macro '{name}', which takes {expected}"]
    MacroTooFewArguments { name: String, expected: usize },
    /// The call passes a private variable to `$NAME`, `$QUERY` or `$ZORDER`, or one without
    /// subscripts to `$ORDER` or `$ZPREVIOUS`. In a procedure block, such as a method, formal
    /// arguments and local variables are private. A variable is public if it starts with `%` or the
    /// public list names it. IRIS refuses to compile the call
    /// (`ERROR #1038: Private variable not allowed`). Add the variable to the method's
    /// `PublicList`, or use a global.
    ///
    /// ```objectscript
    /// Class Demo.PrivateVariableNotAllowed
    /// {
    ///
    /// ClassMethod Path() As %String
    /// {
    ///     Set data("a", 1) = "x"
    ///     Quit $NAME(data("a", 1)) //! A3485
    /// }
    ///
    /// }
    /// ```
    #[code = "A3485"]
    #[severity = Error]
    #[message = "{function} can't take the private variable '{name}'"]
    PrivateVariableNotAllowed { function: String, name: String },
    /// The call passes an argument by reference, as `.variable`, to `$ZF(-3)`, `$ZF(-5)` or
    /// `$ZF(-6)`, which take their arguments by value only. IRIS treats the `.variable` as a syntax
    /// error and refuses to compile the call (`ERROR #1054: Invalid expression`). Pass the value
    /// itself and use the function's return value.
    ///
    /// ```objectscript
    /// Class Demo.ByRefArgumentNotAllowed
    /// {
    ///
    /// ClassMethod Call() As %Integer
    /// {
    ///     Quit $ZF(-3, "mylib", "Func", .out) //! A5268
    /// }
    ///
    /// }
    /// ```
    #[code = "A5268"]
    #[severity = Error]
    #[message = "{function} takes no by-reference argument"]
    ByRefArgumentNotAllowed { function: String },
    /// The call leaves an argument empty between two commas, and this function does not allow an
    /// empty argument there. Some functions do allow one, so `$FNUMBER(amount,,2)` compiles while
    /// `$JUSTIFY(amount,,2)` does not. IRIS refuses to compile the call
    /// (`ERROR #1054: Invalid expression`). Write the argument out.
    ///
    /// ```objectscript
    /// Class Demo.OmittedArgument
    /// {
    ///
    /// ClassMethod Cents(amount As %Numeric) As %String
    /// {
    ///     Quit $JUSTIFY(amount, , 2) //! A7342
    /// }
    ///
    /// }
    /// ```
    #[code = "A7342"]
    #[severity = Error]
    #[message = "Argument {position} of {function} can't be left empty"]
    OmittedArgument { function: String, position: usize },
    /// The fourth argument of `$ZCONVERT`, the handle, is not an unsubscripted local variable.
    /// `$ZCONVERT` writes the handle, which carries the unconverted rest of a long string to the
    /// next call. IRIS takes only an unsubscripted local variable there and refuses to compile
    /// anything else. A subscripted variable gets `ERROR #1010: Missing right parenthesis`, and a
    /// global, a property or a literal gets `ERROR #1011: Invalid name`. Give it an unsubscripted
    /// local variable.
    ///
    /// ```objectscript
    /// Class Demo.HandleNotALocal
    /// {
    ///
    /// ClassMethod ToUtf8(text As %String) As %String
    /// {
    ///     Quit $ZCONVERT(text, "O", "UTF8", state(1)) //! A4652
    /// }
    ///
    /// }
    /// ```
    #[code = "A4652"]
    #[severity = Error]
    #[message = "$ZCONVERT's fourth argument must be an unsubscripted local variable"]
    HandleNotALocal,
    /// The statement `Set $VECTOR(vector, position) = value` leaves out the type. Assigning vector
    /// data takes three arguments, in the form `Set $VECTOR(vector, position, type) = value`, even
    /// when the vector already exists. IRIS refuses to compile the statement
    /// (`ERROR #1009: Expected comma`). Give the type as the third argument, `"integer"` for
    /// example.
    ///
    /// ```objectscript
    /// Class Demo.SetVectorWithoutType
    /// {
    ///
    /// ClassMethod Sum() As %Integer
    /// {
    ///     Set $VECTOR(scores, 1, "integer") = 3
    ///     Set $VECTOR(scores, 2) = 4 //! A8820
    ///     Quit $VECTOR(scores, 1) + $VECTOR(scores, 2)
    /// }
    ///
    /// }
    /// ```
    #[code = "A8820"]
    #[severity = Error]
    #[message = "SET $VECTOR needs its third argument, the type"]
    SetVectorWithoutType,
    /// A class method refers to a property (`..Name` or `i%Name`) or an instance method
    /// (`..Method()`). A class method runs without an instance, so there is no object to read the
    /// property from or to call the method on. IRIS refuses to compile the class (`MPP5393` for
    /// `..Name`, `MPP5664` for `i%Name`, `MPP5377` for a method). A call `##class(Cls).Method()` to
    /// an instance method compiles and raises `<METHOD DOES NOT EXIST>` when it runs. Make the
    /// class method an instance method, or reach the member through an object (`obj.Name`,
    /// `obj.Method()`).
    ///
    /// ```objectscript
    /// Class Demo.AccessInstanceOnlyMemberFromClassContext Extends %RegisteredObject
    /// {
    ///
    /// Property Name As %String;
    ///
    /// ClassMethod Show()
    /// {
    ///     Write ..Name, ! //! A8914
    /// }
    ///
    /// }
    /// ```
    #[code = "A8914"]
    #[severity = Error]
    #[message = "Cannot reference instance member '{name}' from a class method"]
    AccessInstanceOnlyMemberFromClassContext { name: String },
    /// A method or label declares two formal arguments with the same name. IRIS refuses to compile
    /// the class or routine (`ERROR #1050: Duplicate variable names in parameter list`). Give each
    /// formal argument its own name.
    ///
    /// ```objectscript
    /// Class Demo.RedeclareVariable
    /// {
    ///
    /// ClassMethod Area(width As %Integer, width As %Integer) As %Integer //! A4983
    /// {
    ///     Quit width * width
    /// }
    ///
    /// }
    /// ```
    #[code = "A4983"]
    #[severity = Error]
    #[message = "Variable '{name}' is already declared"]
    RedeclareVariable { name: String },
    /// A `New` names a variable the same method or routine has already `New`'d. IRIS compiles and
    /// runs the code. The second `New` discards the variable's current value, as `Kill` does, and
    /// leaves the variable undefined until it is set again. Delete the second `New`, or write
    /// `Kill` if the value should go.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.RedundantNew
    /// Main
    ///     New count
    ///     Set count = 1
    ///     Write count, !
    ///     New count //! A1817
    ///     Set count = 2
    ///     Write count, !
    ///     Quit
    /// ```
    #[code = "A1817"]
    #[severity = Warning]
    #[message = "Variable '{name}' is already NEW'd; this NEW discards its current value"]
    RedundantNew { name: String },
    /// A `New` in a procedure block names a private variable. A formal argument, or a local the
    /// public list does not name, is private, and a procedure block allows `New` only for a public
    /// variable. IRIS refuses to compile the class or routine
    /// (`ERROR #1038: Private variable not allowed`). A private variable is already new when the
    /// block is entered, so delete the `New`, or `Kill` the variable to discard its value.
    ///
    /// ```objectscript
    /// Class Demo.NewInProcedureBlock
    /// {
    ///
    /// ClassMethod Total(hours As %Integer, overtime As %Integer) As %Integer
    /// {
    ///     New sum //! A6866
    ///     Set sum = hours + overtime
    ///     Quit sum
    /// }
    ///
    /// }
    /// ```
    #[code = "A6866"]
    #[severity = Error]
    #[message = "Cannot NEW the private variable '{name}' in a procedure block"]
    NewInProcedureBlock { name: String },
    /// An entry in the class's `[ ... ]` keyword list is not a class keyword as written. It is
    /// misspelled, or it is a member's keyword in the wrong list. IRIS compiles the class but drops
    /// the entry, every keyword after it and the `Extends` clause. The class loses its superclass,
    /// so `%New()` raises `<METHOD DOES NOT EXIST>`. Fix the spelling, or move the keyword to the
    /// member it belongs to.
    ///
    /// ```objectscript compiles
    /// Class Demo.UnrecognizedClassKeyword Extends %RegisteredObject [ Abstact ] //! A6203
    /// {
    ///
    /// Property Name As %String;
    ///
    /// }
    /// ```
    #[code = "A6203"]
    #[severity = Warning]
    #[message = "'{entry}' is not a class keyword as written, though IRIS compiles it"]
    UnrecognizedClassKeyword { entry: String },
    /// An entry in the keyword list of a method or class query changes nothing: IRIS compiles the
    /// class as if the entry were not there. Delete the entry, or add the keyword it depends on.
    ///
    /// Here no stored procedure is projected for `SqlName` to rename, so
    /// `CALL Demo.SayHello('Ann')` fails with SQLCODE -428.
    ///
    /// ```objectscript
    /// Class Demo.Greeting
    /// {
    ///
    /// ClassMethod Hello(name As %String) As %String [ SqlName = SayHello ] //! A3962
    /// {
    ///     Quit "Hello, "_name
    /// }
    ///
    /// }
    /// ```
    ///
    /// Reported: a method's `SqlName` or `ExternalProcName` without `SqlProc`, `SqlViewName` without
    /// `SqlView`, `PublicList` on a method that is no procedure block, `ProcedureBlock` on a method
    /// in another language, `SqlProc`, `CodeMode` or any of these on an abstract method, and a
    /// keyword given a second time with the same value. The
    /// [Class Definition Syntax and Keyword Reference](https://docs.intersystems.com/irislatest/csp/docbook/DocBook.UI.Page.cls?KEY=ROBJ)
    /// says when each applies, as of `SqlName`: "Applies only if this method is projected as an
    /// SQL stored procedure."
    #[code = "A3962"]
    #[severity = Warning]
    #[message = "'{entry}' has no effect: {reason}"]
    KeywordWithoutEffect { entry: String, reason: &'static str },
    /// An entry in the keyword list of a method or class query contradicts another entry, or what
    /// the member is. IRIS compiles most such lists without a message and follows one of the two,
    /// so the class may not do what its reader takes the list to say. Keep the entry you mean.
    ///
    /// IRIS keeps the first of a repeated keyword, so here the method is private:
    ///
    /// ```objectscript raises=<PRIVATE METHOD> do ##class(Demo.Farewell).Bye("Ann")
    /// Class Demo.Farewell
    /// {
    ///
    /// ClassMethod Bye(name As %String) As %String [ Private, Not Private ] //! A3963
    /// {
    ///     Quit "Goodbye, "_name
    /// }
    ///
    /// }
    /// ```
    ///
    /// Also reported:
    ///
    /// - `Not SqlProc` on a method written in `tsql` or `ispl`: it is a stored procedure with or
    ///   without `SqlProc`.
    /// - `SqlProc` on an instance method, which IRIS refuses to compile (ERROR #5310). The
    ///   [reference](https://docs.intersystems.com/irislatest/csp/docbook/DocBook.UI.Page.cls?KEY=ROBJ_method_sqlproc)
    ///   says: "Only class methods (not instance methods) can be called as SQL stored procedures."
    #[code = "A3963"]
    #[severity = Error]
    #[message = "'{entry}' contradicts {with}"]
    KeywordConflict { entry: String, with: String },
    /// A name beginning with `_`, in the form `_txtStatus`, `_txtStatus.Text` or
    /// `_frmMain!txtStatus.Text`, is a Caché Direct callback to a control of a Visual Basic client.
    /// IRIS compiles the line but has no such client, so the line raises `<_CALLBACK SYNTAX>` when
    /// it runs. Use a local variable or a property instead.
    ///
    /// ```objectscript raises=<_CALLBACK SYNTAX> do ##class(Demo.CacheDirectCallback).Call()
    /// Class Demo.CacheDirectCallback
    /// {
    ///
    /// ClassMethod Call()
    /// {
    ///     Set _txtStatus = "done" //! A5431
    /// }
    ///
    /// }
    /// ```
    #[code = "A5431"]
    #[severity = Error]
    #[message = "A Caché Direct callback raises <_CALLBACK SYNTAX>: IRIS has no client to call"]
    CacheDirectCallback,
    /// The code uses a form the IRIS documentation does not give, though IRIS compiles it. The
    /// message names the form. Write the documented form.
    ///
    /// ```objectscript compiles
    /// Class Demo.UndocumentedSyntax Extends (, %Persistent) //! A6194
    /// {
    ///
    /// Relationship Items As list Of Demo.UndocumentedSyntaxItem [ Cardinality = many, Inverse = Parent ]; //! A6194
    ///
    /// }
    /// ```
    ///
    /// ```objectscript compiles
    /// Class Demo.UndocumentedSyntaxItem Extends %Persistent
    /// {
    ///
    /// Relationship Parent As Demo.UndocumentedSyntax [ Cardinality = one, Inverse = Items ];
    ///
    /// }
    /// ```
    #[code = "A6194"]
    #[severity = Warning]
    #[message = "{what} is not documented, though IRIS compiles it"]
    UndocumentedSyntax { what: String },
    /// A property's type is a class of the `%Collection` package, such as `%Collection.ListOfDT`.
    /// The IRIS documentation,
    /// [Defining Collection Properties](https://docs.intersystems.com/irislatest/csp/docbook/DocBook.UI.Page.cls?KEY=GOBJ_propcoll),
    /// says: "Do not use the %Collection classes directly as the type of a property." IRIS uses
    /// these classes for the collection it makes of a property declared `As list Of Type` or
    /// `As array Of Type`. IRIS compiles the class, but the property is no collection: it is
    /// empty in a new object, so `Colors.Insert` raises `<INVALID OREF>`, and `%Save` stores
    /// nothing of a collection assigned to it. Declare the property `As list Of Type` or
    /// `As array Of Type`.
    ///
    /// ```objectscript raises=<INVALID OREF> do ##class(Demo.Palette).%New().Colors.Insert("red")
    /// Class Demo.Palette Extends %Persistent
    /// {
    ///
    /// Property Colors As %Collection.ListOfDT; //! A1431
    ///
    /// Property Shades As list Of %String;
    ///
    /// }
    /// ```
    #[code = "A1431"]
    #[severity = Error]
    #[message = "The IRIS documentation forbids a %Collection class as a property's type: IRIS creates and saves no collection for '{cls}'; declare the property 'As list Of' or 'As array Of' a type"]
    CollectionClassAsPropertyType { cls: String },
    /// A property's type carries a parameter the type class does not declare. The `( ... )` after
    /// the type gives actual parameters, such as `MAXLEN` of `%String`. The name is misspelled, or
    /// it is a property keyword, which belongs in the `[ ... ]` list. IRIS refuses to compile the
    /// class (`ERROR #5480: Property parameter not declared`). Fix the spelling, or move the
    /// keyword to the `[ ... ]` list.
    ///
    /// ```objectscript
    /// Class Demo.UnrecognizedTypeParam Extends %RegisteredObject
    /// {
    ///
    /// Property Name As %String(MAXLN = 50); //! A2357
    ///
    /// }
    /// ```
    #[code = "A2357"]
    #[severity = Error]
    #[message = "'{name}' is not a parameter of {class}{hint}"]
    UnrecognizedTypeParam {
        name: String,
        class: String,
        hint: TypeParamHint,
    },
    /// A formal argument or return type of a method or class query carries a parameter the type
    /// class does not declare. The `( ... )` after the type may carry the type class's parameters,
    /// as in `name As %String(MAXLEN = 50)`. IRIS compiles the class and keeps the parameters but
    /// neither checks nor applies them, so a misspelling it refuses on a property (A2357) passes
    /// here. Fix the spelling, or drop the parameter.
    ///
    /// ```objectscript compiles
    /// Class Demo.UnrecognizedSignatureTypeParam Extends %RegisteredObject
    /// {
    ///
    /// Method Greet(name As %String(MAXLN = 50)) As %String //! A3372
    /// {
    ///     Return "Hello, " _ name
    /// }
    ///
    /// }
    /// ```
    #[code = "A3372"]
    #[severity = Warning]
    #[message = "'{name}' is not a parameter of {class}, the type of {of}{hint}"]
    UnrecognizedSignatureTypeParam {
        name: String,
        class: String,
        of: String,
        hint: Suggestions,
    },
    /// An entry in a member's `[ ... ]` keyword list is not a keyword of that kind of member as
    /// written. It is misspelled, it belongs to another kind of member, or it has a value the
    /// keyword does not take. The class's `ClassType` is reported here too when its value is not a
    /// lowercase class type. IRIS refuses to compile the class (`ERROR #5559`, or `ERROR #7852` for
    /// `ClassType`). Fix the spelling or the value, or move the keyword to the member it belongs
    /// to.
    ///
    /// ```objectscript
    /// Class Demo.UnrecognizedKeyword Extends %RegisteredObject
    /// {
    ///
    /// Property Name As %String [ Requried ]; //! A9322
    ///
    /// }
    /// ```
    #[code = "A9322"]
    #[severity = Error]
    #[message = "'{entry}' is not {kind} keyword IRIS accepts"]
    UnrecognizedKeyword { kind: &'static str, entry: String },
    /// In this expression, an operator that usually binds loosely is directly followed by one that
    /// usually binds tightly. Such pairs include `+` then `*`, `=` then `+` and `&&` then `=`. IRIS
    /// compiles the expression and computes it strictly left to right, so `a + b * c` is
    /// `(a + b) * c`. Add parentheses to say which reading is meant.
    ///
    /// ```objectscript compiles
    /// Class Demo.MixedPrecedence
    /// {
    ///
    /// ClassMethod Total(price As %Numeric, quantity As %Integer, shipping As %Numeric) As %Numeric
    /// {
    ///     Quit shipping + price * quantity //! A7155
    /// }
    ///
    /// }
    /// ```
    #[code = "A7155"]
    #[severity = Warning]
    #[message = "ObjectScript evaluates operators strictly left to right, without precedence; this may not compute what you expect"]
    MixedPrecedence,
    /// The `Set` assigns a value that nothing reads, because the variable is set again or killed
    /// before any read, or is never used again. A formal argument the method never reads is
    /// reported the same way, or as A4269 when the method overrides a superclass's method. IRIS
    /// compiles and runs the code. Remove the assignment or the formal argument, or read the
    /// variable where it was meant to be read.
    ///
    /// ```objectscript compiles
    /// Class Demo.UnreadAssignment
    /// {
    ///
    /// ClassMethod Greet(name As %String) As %String
    /// {
    ///     Set greeting = "Hello, " _ name //! A5718
    ///     Quit "Hi, " _ name
    /// }
    ///
    /// }
    /// ```
    #[code = "A5718"]
    #[severity = Warning]
    #[message = "Variable '{name}' is assigned but never read"]
    UnreadAssignment { name: String },
    /// An embedded SQL statement's `FROM`, `INSERT INTO`, `UPDATE` or `DELETE FROM` names a table
    /// no class projects. A persistent class projects a table under its own name, or its
    /// `SqlTableName` instead. The schema is the package with `_` for `.`, and `SQLUser` for
    /// `User`. A class is persistent when its `ClassType` is `persistent`. Without that keyword, it
    /// is persistent when its first superclass is, so a class that
    /// `Extends (%XML.Adaptor, %Persistent)` is not. A class with `NoExtent` or `ClassType = ""`
    /// projects no table. A table written without a schema is looked for in the class's own schema
    /// and in the packages the class imports. It is also looked for in the schemas that a `#import`
    /// or `#sqlcompile path` above the statement names. In a routine, the schema is `SQLUser` until
    /// the first `#import`. IRIS compiles the class or routine, and the statement gets SQLCODE -30
    /// when it runs. The nearest tables of the workspace follow as suggestions. Spell the table as
    /// its class projects it, or add the class to the workspace.
    ///
    /// ```objectscript env=none compiles
    /// Class Demo.SqlTableNotFound
    /// {
    ///
    /// ClassMethod Count() As %Integer //! A8061
    /// {
    ///     &sql(SELECT COUNT(*) INTO :count FROM Demo.Missing) //! A3261
    ///     Quit count
    /// }
    ///
    /// }
    /// ```
    #[code = "A3261"]
    #[severity = Error]
    #[message = "Table '{table}' not found; the statement gets SQLCODE -30 when it runs{suggestions}"]
    SqlTableNotFound {
        table: String,
        suggestions: Suggestions,
    },
    /// An embedded SQL statement names a column that none of its tables has. A table's columns are
    /// the properties of its class, inherited ones included, each under its own name, or its
    /// `SqlFieldName` instead. A serial property's fields are columns named `Property_Field`. The
    /// row ID column is `ID`, or the class's `SqlRowIdName` instead. A subquery or a `WITH`
    /// name in `FROM` has the columns its first `SELECT` lists, each under its alias or own name.
    /// IRIS compiles the class or routine, and the statement gets SQLCODE -29 when it runs. The
    /// nearest columns of the tables follow as suggestions. Spell the column as the class or the
    /// subquery names it.
    ///
    /// ```objectscript
    /// Class Demo.SqlPerson Extends %Persistent
    /// {
    ///
    /// Property Name As %String;
    ///
    /// Property Age As %Integer [ SqlFieldName = Years ];
    ///
    /// }
    /// ```
    ///
    /// ```objectscript compiles
    /// Class Demo.SqlFieldNotFound
    /// {
    ///
    /// ClassMethod Oldest() As %String
    /// {
    ///     &sql(SELECT Name INTO :name FROM Demo.SqlPerson WHERE Age > 90) //! A7340
    ///     Quit name
    /// }
    ///
    /// ClassMethod First() As %String
    /// {
    ///     &sql(SELECT p.Name INTO :name FROM (SELECT Name AS Called FROM Demo.SqlPerson) p) //! A7340
    ///     Quit name
    /// }
    ///
    /// }
    /// ```
    #[code = "A7340"]
    #[severity = Error]
    #[message = "Field '{field}' not found in the applicable tables ({tables}); the statement gets SQLCODE -29 when it runs{suggestions}"]
    SqlFieldNotFound {
        field: String,
        tables: String,
        suggestions: Suggestions,
    },
    /// A persistent class gives its table or a column a name that is an SQL reserved word, such as
    /// `Check`, `Date`, `Group` or `User`. The table takes the class's short name, or its
    /// `SqlTableName` instead, and a column takes the property's name, or its `SqlFieldName`
    /// instead. IRIS compiles the class, but a statement that writes the name as it is fails to
    /// prepare, with SQLCODE -1 or -12: `SELECT Date FROM Demo."Check"` fails where
    /// `SELECT "Date" FROM Demo."Check"` works. A property without a column gets no warning: a
    /// multidimensional one, a `Transient` or `Calculated` one that is not `SqlComputed`, and the
    /// `many` or `children` side of a relationship. Give the table or column another name with
    /// `SqlTableName` or `SqlFieldName`, or quote the name in every statement.
    ///
    /// ```objectscript
    /// Class Demo.Check Extends %Persistent //! A4608
    /// {
    ///
    /// Property Date As %Date; //! A4608
    ///
    /// Property Payee As %String [ SqlFieldName = To ]; //! A4608
    ///
    /// Property Amount As %Numeric;
    ///
    /// Property Signed As %Date [ SqlFieldName = SignedOn ];
    ///
    /// }
    /// ```
    #[code = "A4608"]
    #[severity = Warning]
    #[message = "{what} '{name}' is an SQL reserved word: SQL must quote it{advice}"]
    SqlReservedName {
        what: String,
        name: String,
        advice: String,
    },
    /// The label in `label.column` or `label.*` is neither a table of the statement nor an alias of
    /// one. A table given an alias goes by the alias alone. IRIS compiles the class or routine, and
    /// the statement gets SQLCODE -23 when it runs. In a cursor's `SELECT`, the class fails to
    /// compile instead. Qualify the column with the alias, or with the table's name when it has
    /// none.
    ///
    /// ```objectscript compiles
    /// Class Demo.SqlPerson Extends %Persistent
    /// {
    ///
    /// Property Name As %String;
    ///
    /// }
    /// ```
    ///
    /// ```objectscript compiles
    /// Class Demo.SqlLabelNotFound
    /// {
    ///
    /// ClassMethod Named() As %String
    /// {
    ///     &sql(SELECT p.Name INTO :name FROM Demo.SqlPerson person) //! A5086
    ///     Quit name
    /// }
    ///
    /// }
    /// ```
    #[code = "A5086"]
    #[severity = Error]
    #[message = "Label '{label}' is not listed among the applicable tables; the statement gets SQLCODE -23 when it runs"]
    SqlLabelNotFound { label: String },
    /// `CALL schema.name(...)`, the function `schema.name(...)` or `FROM schema.name(...)` names a
    /// stored procedure no class provides. A class method or class query marked `SqlProc` provides
    /// one, and inherited ones count. Its name is `Class_Member`, or its `SqlName` instead, in the
    /// schema of its package, where a leading `%` is spelled `sys_`. An instance method, an
    /// abstract method and a member of a datatype class provide none. Nor does the inherited
    /// `Extent` query of a class that projects no table, such as one with `NoExtent`. IRIS finds a
    /// table-valued function written without a schema only when it has a single schema to search.
    /// IRIS refuses to compile a `CALL` (SQLCODE -428). For a function or table-valued function,
    /// IRIS compiles the class or routine, and the statement gets SQLCODE -359 or -30 when it runs.
    /// In a cursor's `SELECT`, the class fails to compile instead. The nearest stored procedures of
    /// the workspace follow as suggestions. Fix the name, or mark the member `SqlProc`.
    ///
    /// ```objectscript env=none
    /// Class Demo.SqlProcedureNotFound
    /// {
    ///
    /// ClassMethod Promote(name As %String) As %Integer [ SqlProc ] //! A8061
    /// {
    ///     Quit $Length(name)
    /// }
    ///
    /// ClassMethod Run() As %Integer //! A8061
    /// {
    ///     &sql(CALL Demo.SqlProcedureNotFound_Promot('Ann')) //! A2957
    ///     Quit SQLCODE
    /// }
    ///
    /// }
    /// ```
    #[code = "A2957"]
    #[severity = Error]
    #[message = "No {used} '{name}': no method or class query of the schema's package is SqlProc under that name{suggestions}"]
    SqlProcedureNotFound {
        name: String,
        used: SqlProcedureUse,
        suggestions: Suggestions,
    },
    /// An embedded SQL statement uses a class query's stored procedure as a function, or a method's
    /// as a table-valued function in `FROM`. IRIS compiles the class or routine, and the statement
    /// fails when it runs. It gets SQLCODE -357 for a class query used as a function, and SQLCODE
    /// -30 for a method in `FROM`. In a cursor's `SELECT`, the class fails to compile instead. Call
    /// a method as a function or with `CALL`, and a class query with `CALL` or in `FROM`.
    ///
    /// ```objectscript compiles
    /// Class Demo.SqlPerson Extends %Persistent
    /// {
    ///
    /// Property Name As %String;
    ///
    /// }
    /// ```
    ///
    /// ```objectscript compiles
    /// Class Demo.SqlProcedureMisused
    /// {
    ///
    /// Query ByName(name As %String) As %SQLQuery [ SqlProc ]
    /// {
    ///     SELECT Name FROM Demo.SqlPerson WHERE Name = :name
    /// }
    ///
    /// ClassMethod First() As %String
    /// {
    ///     &sql(SELECT Demo.SqlProcedureMisused_ByName('Ann') INTO :first) //! A6418
    ///     Quit first
    /// }
    ///
    /// }
    /// ```
    #[code = "A6418"]
    #[severity = Error]
    #[message = "'{name}' is a {actual}, which cannot serve as a {used}; the statement fails when it runs"]
    SqlProcedureMisused { name: String, actual: SqlMemberKind, used: SqlProcedureUse },
    /// A stored procedure is called with more arguments than its method or class query declares. A
    /// member declared with `args...` is not reported. IRIS refuses to compile a `CALL` (SQLCODE
    /// -370). For a function or a class query in `FROM`, IRIS compiles the class or routine, and
    /// the member raises `<PARAMETER>` when the statement runs. The statement gets SQLCODE -149 for
    /// a function and SQLCODE -400 for a class query. Pass only the arguments the member declares.
    ///
    /// ```objectscript env=none compiles
    /// Class Demo.SqlTooManyArguments
    /// {
    ///
    /// ClassMethod Twice(n As %Integer) As %Integer [ SqlProc ] //! A8061
    /// {
    ///     Quit n * 2
    /// }
    ///
    /// ClassMethod Run() As %Integer //! A8061
    /// {
    ///     &sql(SELECT Demo.SqlTooManyArguments_Twice(1, 2) INTO :result) //! A1935
    ///     Quit result
    /// }
    ///
    /// }
    /// ```
    #[code = "A1935"]
    #[severity = Error]
    #[message = "Too many arguments: '{name}' takes {takes}; the statement fails when it runs"]
    SqlTooManyArguments { name: String, takes: ArgCount },
    /// A `TRUNCATE TABLE` or `LOAD` statement gives an option twice, such as `%NOLOCK %NOLOCK`.
    /// `INSERT`, `UPDATE`, `DELETE` and `SELECT` accept a repeated option, but these two statements
    /// do not. IRIS refuses to compile the class or routine (SQLCODE -1). Write each option once.
    ///
    /// ```objectscript
    /// Class Demo.SqlRepeatedOption
    /// {
    ///
    /// ClassMethod Clear()
    /// {
    ///     &sql(TRUNCATE TABLE %NOLOCK %NOLOCK Demo.Person) //! A3825
    /// }
    ///
    /// }
    /// ```
    #[code = "A3825"]
    #[severity = Error]
    #[message = "Option '{option}' is given twice; TRUNCATE TABLE and LOAD accept each option once"]
    SqlRepeatedOption { option: String },
    /// A built-in SQL function is called with a number of arguments it does not take, such as
    /// `ROUND` with one argument or `CONCAT` with three. IRIS compiles the class or routine, and
    /// the statement gets SQLCODE -1 when it runs. Pass as many arguments as the function takes.
    ///
    /// ```objectscript compiles
    /// Class Demo.SqlArgumentCount
    /// {
    ///
    /// ClassMethod Rounded() As %Numeric
    /// {
    ///     &sql(SELECT ROUND(3.14159) INTO :rounded) //! A6071
    ///     Quit rounded
    /// }
    ///
    /// }
    /// ```
    #[code = "A6071"]
    #[severity = Error]
    #[message = "Wrong number of arguments: '{name}' takes {takes}; the statement fails when it runs"]
    SqlArgumentCount { name: String, takes: Arity },
    /// An embedded SQL statement calls a `$` function that IRIS SQL does not provide. IRIS SQL
    /// provides a fixed set of ObjectScript functions, among them `$EXTRACT`, `$FIND`, `$LENGTH`,
    /// `$PIECE`, `$TRANSLATE` and the `$LIST` functions. IRIS compiles the class or routine, and
    /// the statement gets SQLCODE -12 when it runs. Use SQL's own function instead, such as `ASCII`
    /// in place of `$ASCII`.
    ///
    /// ```objectscript compiles
    /// Class Demo.SqlDollarFunctionNotFound
    /// {
    ///
    /// ClassMethod Code() As %Integer
    /// {
    ///     &sql(SELECT $ASCII('A') INTO :code) //! A7471
    ///     Quit code
    /// }
    ///
    /// }
    /// ```
    #[code = "A7471"]
    #[severity = Error]
    #[message = "No function '{name}': SQL provides no ObjectScript function of that name; the statement fails when it runs"]
    SqlDollarFunctionNotFound { name: String },
    /// The optional second argument of `%STRING`, `%SQLSTRING`, `%SQLUPPER` or `%TRUNCATE`, the
    /// length to truncate to, is a column, a function call or another expression. Only a literal or
    /// a host variable is allowed there. IRIS compiles the class or routine, and the statement gets
    /// SQLCODE -1 when it runs. Pass the length as a literal or a host variable.
    ///
    /// ```objectscript compiles
    /// Class Demo.SqlLengthNotLiteral
    /// {
    ///
    /// ClassMethod Upper() As %String
    /// {
    ///     &sql(SELECT %SQLUPPER('Ann', 1 + 1) INTO :upper) //! A3473
    ///     Quit upper
    /// }
    ///
    /// }
    /// ```
    #[code = "A3473"]
    #[severity = Error]
    #[message = "The length of '{name}' must be a literal or a host variable; the statement fails when it runs"]
    SqlLengthNotLiteral { name: String },
    /// A function with a syntax of its own, such as `CAST(value AS type)`, `TRIM(chars FROM value)`
    /// or `POSITION(a IN b)`, is called with a plain argument list. IRIS compiles the class, and
    /// the statement gets SQLCODE -1 when it runs (`AS expected` for the example). Write the call
    /// in the function's own syntax, as in `CAST('7' AS INTEGER)`.
    ///
    /// ```objectscript compiles
    /// Class Demo.SqlFunctionSyntax
    /// {
    ///
    /// ClassMethod Number() As %Integer
    /// {
    ///     &sql(SELECT CAST('7', 1) INTO :number) //! A7693
    ///     Quit number
    /// }
    ///
    /// }
    /// ```
    #[code = "A7693"]
    #[severity = Error]
    #[message = "'{name}' has a syntax of its own, which this call does not follow; the statement fails when it runs"]
    SqlFunctionSyntax { name: String },
    /// An argument of `CALL` names a column. A `CALL` reads no table, so the column has no table to
    /// come from. An argument is a literal, a host variable or an expression of those. IRIS refuses
    /// to compile the class (SQLCODE -1, `CALL PROCEDURE ARGUMENT expected`). Pass the value in a
    /// host variable, such as `:age`.
    ///
    /// ```objectscript
    /// Class Demo.SqlCallColumn
    /// {
    ///
    /// ClassMethod Twice(n As %Integer) As %Integer [ SqlProc ]
    /// {
    ///     Quit n * 2
    /// }
    ///
    /// ClassMethod Run()
    /// {
    ///     &sql(CALL Demo.SqlCallColumn_Twice(Age)) //! A2521
    /// }
    ///
    /// }
    /// ```
    #[code = "A2521"]
    #[severity = Error]
    #[message = "A CALL argument cannot name a column: '{column}' has no table to come from"]
    SqlCallColumn { column: String },
    /// An option after `WITH` in `CREATE INDEX` comes before one already given, or repeats it. IRIS
    /// reads the options in one order, `PAD_INDEX`, `FILLFACTOR`, `IGNORE_DUP_KEY`,
    /// `DROP_EXISTING`, `STATISTICS_NORECOMPUTE`, each at most once. At any other, the statement
    /// ends early, and IRIS refuses to compile the class (SQLCODE -25,
    /// `Input (IDENTIFIER) encountered after end of query`). Put the options in that order, each
    /// once.
    ///
    /// ```objectscript
    /// Class Demo.SqlIndexOptionOrder
    /// {
    ///
    /// ClassMethod Index()
    /// {
    ///     &sql(CREATE INDEX NameIdx ON Demo.Person (Name) WITH FILLFACTOR = 80, PAD_INDEX) //! A6734
    /// }
    ///
    /// }
    /// ```
    #[code = "A6734"]
    #[severity = Error]
    #[message = "Index option '{option}' is out of order: they go PAD_INDEX, FILLFACTOR, IGNORE_DUP_KEY, DROP_EXISTING, STATISTICS_NORECOMPUTE, each once"]
    SqlIndexOptionOrder { option: String },
    /// The share after `%SAMPLE_PERCENT`, in `TUNE TABLE` or `COLLECT STATISTICS`, is outside its
    /// range. IRIS reads a number as the share of rows to sample, greater than 0 and at most 1, so
    /// `0.5` samples half the rows. In quotes it also takes a percentage, `'50%'`. Otherwise IRIS
    /// refuses to compile the class (SQLCODE -1, `Percentage range (0 to 1] expected`). Write the
    /// share as a fraction, `0.5`, or as a quoted percentage, `'50%'`.
    ///
    /// ```objectscript
    /// Class Demo.SqlPercentRange
    /// {
    ///
    /// ClassMethod Tune()
    /// {
    ///     &sql(TUNE TABLE Demo.Person %SAMPLE_PERCENT 50) //! A4912
    /// }
    ///
    /// }
    /// ```
    #[code = "A4912"]
    #[severity = Error]
    #[message = "%SAMPLE_PERCENT takes a number greater than 0 and at most 1, or a percentage such as '50%', not {value}"]
    SqlPercentRange { value: String },
    /// Embedded SQL names a table, column or stored procedure that no class in the workspace
    /// provides. The IRIS classes come from an `ascot declare` file without SQL names. A class of
    /// the schema's package may project the name through a `SqlTableName`, `SqlFieldName`,
    /// `SqlProc` or `SqlName` that the file omits. A column is also unconfirmed when its table's
    /// class inherits a property from a class in that file, or has a superclass ascot cannot read.
    /// Nothing is known to be wrong. Rerun `ascot declare`, or check against an IRIS instance.
    #[code = "A8172"]
    #[severity = Information]
    #[message = "ascot cannot confirm {what}: the IRIS environment in use carries no SQL names"]
    SqlUnconfirmed { what: String },
    /// An embedded SQL statement reads an input host variable, written `:name`, that nothing
    /// assigns beforehand. IRIS compiles the code and runs the statement with NULL for the
    /// variable. A `WHERE Name = :name` then matches no row (`SQLCODE 100`), and a `VALUES (:name)`
    /// stores NULL. Assign the variable first, or write `NULL` where NULL is meant. A cursor reads
    /// its input host variables at its `OPEN`, not at its `DECLARE`, so the `OPEN` is reported.
    ///
    /// ```objectscript compiles
    /// Class Demo.UndefinedHostVariable
    /// {
    ///
    /// ClassMethod Description() As %String
    /// {
    ///     &sql(SELECT Description INTO :description FROM %Dictionary.ClassDefinition WHERE Name = :className) //! A6627
    ///     Quit description
    /// }
    ///
    /// }
    /// ```
    #[code = "A6627"]
    #[severity = Warning]
    #[message = "Host variable ':{name}' is undefined here; embedded SQL reads it as NULL"]
    UndefinedHostVariable { name: String },
    /// The method overrides a superclass's method and never reads this formal argument. The
    /// superclass's method declares the formal argument, so callers pass it whether the override
    /// reads it or not. Removing it is A1841. IRIS compiles and runs the code. Nothing needs
    /// changing; the information only notes that the value goes unused.
    ///
    /// ```objectscript compiles
    /// Class Demo.UnreadRequired Extends %Persistent
    /// {
    ///
    /// Method %OnBeforeSave(insert As %Boolean) As %Status //! A4269
    /// {
    ///     Set ^Demo("saved") = $Horolog
    ///     Return $$$OK
    /// }
    ///
    /// }
    /// ```
    #[code = "A4269"]
    #[severity = Information]
    #[message = "Inherited formal argument '{name}' is never read"]
    UnreadRequired { name: String },
    /// The method never assigns this `Output` formal argument. IRIS compiles the method all the
    /// same, and a caller that passes a variable with `.` to receive a value gets none. The
    /// variable keeps what it held, and if it was undefined before the call, reading it raises
    /// `<UNDEFINED>`. Assign the formal argument, or remove it from the method.
    ///
    /// ```objectscript raises=<UNDEFINED> do ##class(Demo.OutputNeverAssigned).Double(5, .result) write result
    /// Class Demo.OutputNeverAssigned
    /// {
    ///
    /// ClassMethod Double(value As %Integer, Output result As %Integer) As %Integer //! A4476
    /// {
    ///     Quit value * 2
    /// }
    ///
    /// }
    /// ```
    #[code = "A4476"]
    #[severity = Warning]
    #[message = "Output formal argument '{name}' is never assigned"]
    OutputNeverAssigned { name: String },
    /// The method never reads the incoming value of this `ByRef` formal argument. Any read comes
    /// after an assignment or goes through `$Get` or `$Data`. The method only produces the value,
    /// which is what `Output` declares. IRIS runs `ByRef` and `Output` formal arguments the same
    /// way. Change `ByRef` to `Output`, unless a caller is meant to pass a value in.
    ///
    /// ```objectscript compiles
    /// Class Demo.ByRefNeverRead
    /// {
    ///
    /// ClassMethod Defaults(ByRef timeout As %Integer) //! A7762
    /// {
    ///     Set timeout = 30
    /// }
    ///
    /// }
    /// ```
    #[code = "A7762"]
    #[severity = Hint]
    #[message = "'{name}' is never read before it is assigned; `Output` fits better than `ByRef`"]
    ByRefNeverRead { name: String },
    /// The method reads the incoming value of this `Output` formal argument. A read comes before
    /// any assignment and does not go through `$Get` or `$Data`. The method depends on the incoming
    /// value, which is what `ByRef` declares. IRIS runs `ByRef` and `Output` formal arguments the
    /// same way, and the read raises `<UNDEFINED>` when a caller passes no value. Change `Output`
    /// to `ByRef` if the method needs the incoming value, or else assign the formal argument before
    /// reading it.
    ///
    /// ```objectscript compiles
    /// Class Demo.OutputReadFirst
    /// {
    ///
    /// ClassMethod Tally(count As %Integer, Output total As %Integer) //! A7781
    /// {
    ///     Set total = total + count //! A7095
    /// }
    ///
    /// }
    /// ```
    #[code = "A7781"]
    #[severity = Hint]
    #[message = "'{name}' is read before it is assigned; `ByRef` fits better than `Output`"]
    OutputReadFirst { name: String },
    /// Two branches meet here, and each leaves the variable declared by `#Dim` as a different type.
    /// From here on it has no single declared type. IRIS compiles and runs the code, since a `#Dim`
    /// type has no effect at run time. Declare the variable once, before the branches, with a type
    /// that fits both values.
    ///
    /// ```objectscript compiles
    /// Class Demo.InconsistentDeclaration
    /// {
    ///
    /// ClassMethod Describe(asNumber As %Boolean) As %String
    /// {
    ///     If asNumber { //! A8892
    ///         #Dim value As %Integer
    ///         Set value = 42
    ///     } Else {
    ///         #Dim value As %String
    ///         Set value = "forty-two"
    ///     }
    ///     Quit value
    /// }
    ///
    /// }
    /// ```
    #[code = "A8892"]
    #[severity = Error]
    #[message = "Variable '{name}' is {ty1} in one branch but {ty2} in another"]
    InconsistentDeclaration {
        name: String,
        ty1: Declared,
        ty2: Declared,
    },
    /// The value of this `Quit` or `Return` has a class that is neither the method's return type
    /// nor a subclass of it. IRIS compiles the method all the same. The caller trusts the declared
    /// return type and fails when it uses the value as that class, here with
    /// `<METHOD DOES NOT EXIST>`. Return an instance of the declared class, or change the return
    /// type to the class returned.
    ///
    /// ```objectscript raises=<METHOD DOES NOT EXIST> do ##class(Demo.TypeIncompatible).Call()
    /// Class Demo.TypeIncompatible
    /// {
    ///
    /// ClassMethod Names() As %ListOfDataTypes
    /// {
    ///     Quit ##class(%ArrayOfDataTypes).%New() //! A5967
    /// }
    ///
    /// ClassMethod Call() As %Status
    /// {
    ///     Set names = ..Names()
    ///     Quit names.Insert("Ann")
    /// }
    ///
    /// }
    /// ```
    #[code = "A5967"]
    #[severity = Error]
    #[message = "{source} is incompatible with {target}"]
    TypeIncompatible { source: Ty, target: Ty },
    /// A `#Dim`'d variable, property or formal argument declared as an object class is given a
    /// value of neither that class nor a subclass of it. The null oref, `""`, fits any class. A
    /// variable passed with a `.` is checked twice. Its value goes to the formal argument, unless
    /// that is `Output`. When the call returns, the variable holds a value of the formal argument's
    /// class, which must fit the variable's own declared class. IRIS compiles the assignment all
    /// the same. The code that trusts the declaration fails when it uses the value as that class,
    /// here with `<METHOD DOES NOT EXIST>`. Pass or assign an instance of the declared class, or
    /// change the declared class to the value's.
    ///
    /// ```objectscript raises=<METHOD DOES NOT EXIST> do ##class(Demo.AssignIncompatible).Call()
    /// Class Demo.AssignIncompatible
    /// {
    ///
    /// ClassMethod Fill(list As %ListOfDataTypes) As %Status
    /// {
    ///     Quit list.Insert("one")
    /// }
    ///
    /// ClassMethod Call() As %Status
    /// {
    ///     Set array = ##class(%ArrayOfDataTypes).%New()
    ///     Quit ..Fill(array) //! A9180
    /// }
    ///
    /// }
    /// ```
    #[code = "A9180"]
    #[severity = Error]
    #[message = "Cannot assign {source} to '{name}' declared as {target}"]
    AssignIncompatible {
        name: String,
        source: Ty,
        target: Ty,
    },
    /// A constant is assigned, passed or returned where the declared type has a `PATTERN` it does
    /// not match, like `"12"` for `%String(PATTERN = "3N")`. The constant may also be a property's
    /// `InitialExpression` or a formal argument's default value. IRIS checks a property's pattern
    /// only when the object is validated or saved, and a mismatch then fails with `ERROR #7209`. It
    /// never checks a formal argument or a return value. Match the pattern, or change it where the
    /// type is declared.
    ///
    /// ```objectscript
    /// Class Demo.PatternMismatch Extends %RegisteredObject
    /// {
    ///
    /// Property Code As %String(PATTERN = "3N") [ InitialExpression = "1" ]; //! A7731
    ///
    /// ClassMethod Take(code As %String(PATTERN = "3N")) As %String
    /// {
    ///     Return code
    /// }
    ///
    /// ClassMethod Call() As %String
    /// {
    ///     Set me = ..%New()
    ///     Set me.Code = "12" //! A7731
    ///     Return ..Take("abc") //! A7731
    /// }
    ///
    /// }
    /// ```
    #[code = "A7731"]
    #[severity = Warning]
    #[message = "{value} doesn't match the pattern of {what}"]
    PatternMismatch { value: String, what: String },
    /// A `#Dim`'d variable, property or formal argument declared as a subclass of an abstract class
    /// is given a value typed as the abstract class. An abstract class has no instances of its own,
    /// so the value is an instance of some subclass, which may be the declared one. IRIS compiles
    /// and runs the code, which fails only when the value is another subclass's instance, here on
    /// reading `Radius` with `<PROPERTY DOES NOT EXIST>`. After the assignment, the variable is
    /// taken for its declared class. Check the value with `%IsA` first. A variable passed with a
    /// `.` is checked both ways, as A9180 describes.
    ///
    /// ```objectscript
    /// Class Demo.DowncastFromAbstract Extends %RegisteredObject [ Abstract ]
    /// {
    ///
    /// Property Name As %String;
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Class Demo.DowncastFromAbstractCircle Extends Demo.DowncastFromAbstract
    /// {
    ///
    /// Property Radius As %Numeric;
    ///
    /// ClassMethod Diameter(circle As Demo.DowncastFromAbstractCircle) As %Numeric
    /// {
    ///     Quit circle.Radius * 2
    /// }
    ///
    /// ClassMethod Call(shape As Demo.DowncastFromAbstract) As %Numeric
    /// {
    ///     Quit ..Diameter(shape) //! A6274
    /// }
    ///
    /// }
    /// ```
    #[code = "A6274"]
    #[severity = Warning]
    #[message = "Assigning a {source} to '{name}' declared as {target}"]
    DowncastFromAbstract {
        name: String,
        source: Ty,
        target: Ty,
    },
    /// A method whose return type is a subclass of an abstract class has a `Quit` or `Return` value
    /// typed as the abstract class. An abstract class has no instances of its own, so the value is
    /// an instance of some subclass, which may be the declared one. IRIS compiles the method and
    /// does not check the returned object's class. The caller fails only when the value is another
    /// subclass's instance and it uses a member that instance lacks (`<PROPERTY DOES NOT EXIST>`).
    /// Check the value with `%IsA` first.
    ///
    /// ```objectscript
    /// Class Demo.TypeDowncast Extends %RegisteredObject [ Abstract ]
    /// {
    ///
    /// Property Name As %String;
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Class Demo.TypeDowncastCircle Extends Demo.TypeDowncast
    /// {
    ///
    /// Property Radius As %Numeric;
    ///
    /// ClassMethod AsCircle(shape As Demo.TypeDowncast) As Demo.TypeDowncastCircle
    /// {
    ///     Quit shape //! A8139
    /// }
    ///
    /// }
    /// ```
    #[code = "A8139"]
    #[severity = Warning]
    #[message = "{source} is abstract, so this value may not be the {target} it is taken for"]
    TypeDowncast { source: Ty, target: Ty },
    /// This statement never runs, because every branch before it has already quit, returned or
    /// thrown. IRIS compiles it all the same. Delete the statement, or move it before the exit that
    /// precedes it.
    ///
    /// ```objectscript compiles
    /// Class Demo.Unreachable
    /// {
    ///
    /// ClassMethod Answer(verbose As %Boolean) As %Integer
    /// {
    ///     Quit 42
    ///     If verbose Write "never printed", ! //! A1203
    /// }
    ///
    /// }
    /// ```
    #[code = "A1203"]
    #[severity = Warning]
    #[message = "Unreachable: every path before this statement has quit, returned or thrown"]
    Unreachable,
    /// Every value the condition can hold is true, or every one is false, so one branch of the
    /// `If`, `ElseIf` or postconditional never runs. IRIS compiles and runs the code as written.
    /// Remove the test, or let the value vary. Inside a loop, a condition that the first
    /// iterations do not reach is not reported.
    ///
    /// ```objectscript compiles
    /// Class Demo.ConditionAlways
    /// {
    ///
    /// ClassMethod Save() As %String
    /// {
    ///     Set verbose = 1
    ///     If verbose Write "saving", ! //! A8456
    ///     Quit "saved"
    /// }
    ///
    /// }
    /// ```
    #[code = "A8456"]
    #[severity = Warning]
    #[message = "This condition is always {value}"]
    ConditionAlways { value: bool },
    /// `..X(subs)` reads or sets a node of the property `X`, but only a `MultiDimensional` property
    /// has nodes. IRIS compiles the code and raises `<OBJECT DISPATCH>` when it runs. A `Set` into
    /// a node of a `list Of` or `array Of` property raises `<PARAMETER>` instead. Use
    /// `..X.GetAt(key)` for a collection's element, or declare the property `[ MultiDimensional ]`
    /// so that it holds nodes.
    ///
    /// ```objectscript raises=<OBJECT DISPATCH> do ##class(Demo.NotMultidimensional).%New().Call()
    /// Class Demo.NotMultidimensional Extends %RegisteredObject
    /// {
    ///
    /// Property Tags As list Of %String;
    ///
    /// Method Call() As %String
    /// {
    ///     Quit ..Tags(1) //! A8496
    /// }
    ///
    /// }
    /// ```
    #[code = "A8496"]
    #[severity = Error]
    #[message = "Property '{name}' is not MultiDimensional, so it takes no subscripts"]
    NotMultidimensional { name: String },
    /// `..X` is written where IRIS wants a variable, but only a `MultiDimensional` property is one.
    /// IRIS wants a variable as the argument of `$GET`, `$DATA`, `$ORDER`, `$QUERY`, `$NAME`,
    /// `$INCREMENT`, `$ZORDER`, `$SEQUENCE` or `$VECTOR`. `MERGE` wants one on either side, and
    /// `SET $LISTBUILD(...) =`, `SET $PIECE(...) =` and the like assign to one. IRIS compiles the
    /// code and raises `<OBJECT DISPATCH>` when it runs. Use the property's value instead, as `..X`
    /// in place of `$GET(..X)`, or declare the property `[ MultiDimensional ]`.
    ///
    /// ```objectscript raises=<OBJECT DISPATCH> do ##class(Demo.PropertyAsVariable).%New().Call()
    /// Class Demo.PropertyAsVariable Extends %RegisteredObject
    /// {
    ///
    /// Property Name As %String;
    ///
    /// Method Call() As %String
    /// {
    ///     Quit $Get(..Name) //! A2746
    /// }
    ///
    /// }
    /// ```
    #[code = "A2746"]
    #[severity = Error]
    #[message = "Property '{name}' is not MultiDimensional, so it stands for no variable here"]
    PropertyAsVariable { name: String },
    /// `..X()` names a node of the `MultiDimensional` property `X`, but empty parentheses pick no
    /// node. IRIS compiles a read of `..X()` and raises `<OBJECT DISPATCH>` (missing subscripts)
    /// when it runs. It refuses to compile `Set ..X() = v` with `ERROR #1027`. Write the subscripts
    /// of the node you mean, or `..X` without parentheses for the property's own value.
    ///
    /// ```objectscript raises=<OBJECT DISPATCH> do ##class(Demo.NodeWithoutSubscripts).%New().Call()
    /// Class Demo.NodeWithoutSubscripts Extends %RegisteredObject
    /// {
    ///
    /// Property Cache As %String [ MultiDimensional ];
    ///
    /// Method Call() As %String
    /// {
    ///     Quit ..Cache() //! A3942
    /// }
    ///
    /// }
    /// ```
    #[code = "A3942"]
    #[severity = Error]
    #[message = "MultiDimensional property '{name}' takes a subscript, not empty parentheses"]
    NodeWithoutSubscripts { name: String },
    /// A call passes more arguments than the function is documented to take. The extra is a third
    /// argument to `$ZF(-1, command)`, or a fourth to `$ZBITSET` or to `$VIEW` in mode `-7`. IRIS
    /// compiles the call, but `$ZBITSET` with some values of the fourth argument raises
    /// `<FUNCTION>` when it runs. Drop the extra argument, to which the documentation gives no
    /// meaning.
    ///
    /// ```objectscript
    /// Class Demo.UndocumentedArgument
    /// {
    ///
    /// ClassMethod Shell() As %Integer
    /// {
    ///     Quit $ZF(-1, "ls", 1) //! A5156
    /// }
    ///
    /// }
    /// ```
    #[code = "A5156"]
    #[severity = Warning]
    #[message = "${function} is documented to take at most {documented} argument(s), but was given {given}; IRIS tolerates the extra"]
    UndocumentedArgument { function: String, documented: usize, given: usize },
    /// The call uses a `$ZUTIL` (`$ZU`) function that is on the "Replacements for ObjectScript
    /// $ZUTIL Functions" list. A class method or special variable supersedes it, or it is
    /// deprecated with no replacement. IRIS compiles the call, which runs if the IRIS kernel still
    /// has the function and otherwise raises `<FUNCTION>`. Use the replacement the message names,
    /// or remove the call when the function has none.
    ///
    /// ```objectscript compiles
    /// Class Demo.LegacyZUtil
    /// {
    ///
    /// ClassMethod Namespace() As %String
    /// {
    ///     Quit $ZU(5) //! A4418
    /// }
    ///
    /// }
    /// ```
    #[code = "A4418"]
    #[severity = Warning]
    #[message = "{call} is a legacy $ZUTIL call{replacement}"]
    LegacyZUtil { call: String, replacement: Replacement },
    /// The call uses a `$ZUTIL` (`$ZU`) function that is not on the "Replacements for ObjectScript
    /// $ZUTIL Functions" list, and IRIS documents no `$ZUTIL` function. IRIS compiles the call,
    /// which runs if the IRIS kernel still has the function and otherwise raises `<FUNCTION>`.
    /// ascot checks the arguments but does not type the result. Prefer the class method or special
    /// variable that does the job.
    ///
    /// ```objectscript compiles
    /// Class Demo.UndocumentedZUtil
    /// {
    ///
    /// ClassMethod Setting() As %String
    /// {
    ///     Quit $ZU(115, 5) //! A5847
    /// }
    ///
    /// }
    /// ```
    #[code = "A5847"]
    #[severity = Hint]
    #[message = "{call} is not documented for IRIS; $ZUTIL was superseded by class methods and special variables"]
    UndocumentedZUtil { call: String },
    /// The command is spelled `Z` and letters but is not one of IRIS's own, so it is a user-defined
    /// command. The IRIS instance's `^%ZLANGC00` routine implements user-defined commands. IRIS
    /// compiles the command and looks it up in that routine when it runs, raising `<SYNTAX>` if the
    /// routine does not define it. ascot checks the arguments but not the command. Unless every
    /// IRIS instance the code runs on defines it, call a method instead.
    ///
    /// ```objectscript raises=<SYNTAX> do ##class(Demo.UserCommand).Log("started")
    /// Class Demo.UserCommand
    /// {
    ///
    /// ClassMethod Log(message As %String)
    /// {
    ///     ZLog message //! A5362
    /// }
    ///
    /// }
    /// ```
    #[code = "A5362"]
    #[severity = Information]
    #[message = "'{name}' is a user-defined command (^%ZLANGC00), so the call is not checked"]
    UserCommand { name: String },
    /// The call uses a function that IRIS does not document. `$ZOBJEXPORT`, `$ZOBJVAL`, `$ZOBJNEW`,
    /// `$ZOBJNEXT`, `$ZOBJOID`, `$ZOBJMOD` and `$ZOBJMODS` are internals of the object system that
    /// IRIS's generated code uses. `$MV` is a MultiValue function. ascot checks documented
    /// ObjectScript only, so it checks the arguments but not the call, and does not type the
    /// result. Prefer the documented function or class method that does the job.
    ///
    /// ```objectscript compiles
    /// Class Demo.UndocumentedFunction
    /// {
    ///
    /// ClassMethod Export(text As %String) As %String
    /// {
    ///     Quit $ZOBJEXPORT(text, 5) //! A6037
    /// }
    ///
    /// }
    /// ```
    #[code = "A6037"]
    #[severity = Information]
    #[message = "${name} is not documented for IRIS, so the call is not checked"]
    UndocumentedFunction { name: String },
    /// The code calls a class parameter with arguments, as in `..#NAME(args)`. A class parameter is
    /// a constant set at compile time, so it takes no arguments. IRIS refuses to compile the class
    /// (`ERROR #1025`). Read the class parameter bare, as `..#NAME`, and put a value that varies in
    /// a property or a method.
    ///
    /// ```objectscript
    /// Class Demo.ParameterIsConstant
    /// {
    ///
    /// Parameter LIMIT = 10;
    ///
    /// ClassMethod Call(limit As %Integer) As %Integer
    /// {
    ///     Return ..#LIMIT(limit) //! A6319
    /// }
    ///
    /// }
    /// ```
    #[code = "A6319"]
    #[severity = Error]
    #[message = "Parameter '{name}' is a constant: it takes no arguments"]
    ParameterIsConstant { name: String },
    /// The code reads a class parameter with `.#` on a string, as in `name.#LIMIT`. IRIS takes the
    /// string as the name of the class to read from, and raises `<CLASS DOES NOT EXIST>` when no
    /// class has that name. `$Parameter` says the same in the open: write
    /// `$Parameter(name, "LIMIT")`, or `##class(Demo.Config).#LIMIT` when the class is fixed.
    ///
    /// ```objectscript
    /// Class Demo.ParameterOfString
    /// {
    ///
    /// Parameter LIMIT = 10;
    ///
    /// ClassMethod Read(name As %String) As %String
    /// {
    ///     Return name.#LIMIT //! A4172
    /// }
    ///
    /// }
    /// ```
    #[code = "A4172"]
    #[severity = Information]
    #[message = "'.#' on a string reads a parameter of the class the string names: write $Parameter(class, \"NAME\")"]
    ParameterOfString,
    /// The call passes no argument for a formal argument that has no default value and is not
    /// `Output`. IRIS compiles the call, but the formal argument is undefined in the callee.
    /// Reading it there raises `<UNDEFINED>` unless the callee tests `$Data` or reads it with
    /// `$Get` first. Pass the argument, or give the formal argument a default value.
    ///
    /// ```objectscript raises=<UNDEFINED> do ##class(Demo.TooFewArguments).Call()
    /// Class Demo.TooFewArguments
    /// {
    ///
    /// ClassMethod Greet(name As %String) As %String
    /// {
    ///     Quit "Hello, " _ name
    /// }
    ///
    /// ClassMethod Call() As %String
    /// {
    ///     Quit ..Greet() //! A6705
    /// }
    ///
    /// }
    /// ```
    #[code = "A6705"]
    #[severity = Warning]
    #[message = "Too few arguments: '{next_arg}' may be required"]
    TooFewArguments { next_arg: String },
    /// The call passes more arguments than the callee declares, and the callee has no `args...`
    /// formal argument to take the rest. IRIS compiles the call and raises `<PARAMETER>` when it
    /// runs. Drop the extra arguments, or declare formal arguments for them.
    ///
    /// ```objectscript raises=<PARAMETER> do ##class(Demo.TooManyArguments).Call()
    /// Class Demo.TooManyArguments
    /// {
    ///
    /// ClassMethod Add(left As %Integer, right As %Integer) As %Integer
    /// {
    ///     Quit left + right
    /// }
    ///
    /// ClassMethod Call() As %Integer
    /// {
    ///     Quit ..Add(1, 2, 3) //! A5523
    /// }
    ///
    /// }
    /// ```
    #[code = "A5523"]
    #[severity = Error]
    #[message = "Too many arguments: the callee takes {takes}"]
    TooManyArguments { takes: ArgCount },
    /// A `case:value` pair or a second `:default` follows the `:default` of this `$CASE`. The
    /// `:default`, the pair with no value before its colon, must be the last argument. IRIS refuses
    /// to compile the `$CASE` (`ERROR #1010: Missing right parenthesis`). Move the `:default` to
    /// the end, and keep only one.
    ///
    /// ```objectscript
    /// Class Demo.CaseDefaultNotLast
    /// {
    ///
    /// ClassMethod Name(code As %Integer) As %String
    /// {
    ///     Quit $CASE(code, 1:"one", :"many", 2:"two") //! A7139
    /// }
    ///
    /// }
    /// ```
    #[code = "A7139"]
    #[severity = Error]
    #[message = "Only $CASE's last argument may omit the value before its colon"]
    CaseDefaultNotLast,
    /// The `$CASE` has only its target, with no `case:value` pair to match it against and no
    /// `:default`. IRIS refuses to compile the `$CASE` (`ERROR #1009: Expected comma`). Add the
    /// `case:value` pairs, with a `:default` for the values they leave out.
    ///
    /// ```objectscript
    /// Class Demo.CaseWithoutArms
    /// {
    ///
    /// ClassMethod Name(size As %Integer) As %String
    /// {
    ///     Quit $CASE(size) //! A2733
    /// }
    ///
    /// }
    /// ```
    #[code = "A2733"]
    #[severity = Error]
    #[message = "$CASE needs a case:value arm or a :default after its target"]
    CaseWithoutArms,
    /// The `$CASE` has no `:default`, and its target can hold a value that no `case` lists. IRIS
    /// compiles it and raises `<ILLEGAL VALUE>` when it runs with such a value. Add a `:default` as
    /// the last pair, unless the `$CASE` is meant to fail outside the listed values.
    ///
    /// ```objectscript raises=<ILLEGAL VALUE> write ##class(Demo.CaseWithoutDefault).Name(4)
    /// Class Demo.CaseWithoutDefault
    /// {
    ///
    /// ClassMethod Name(size As %Integer) As %String
    /// {
    ///     Quit $CASE(size, 1:"small", 2:"medium", 3:"large") //! A3236
    /// }
    ///
    /// }
    /// ```
    #[code = "A3236"]
    #[severity = Warning]
    #[message = "$CASE without a default raises <ILLEGAL VALUE> when no case matches"]
    CaseWithoutDefault,
    /// This `$SELECT` has no condition that is a constant true, so it has no value when every
    /// condition is false. IRIS compiles the `$SELECT` and raises `<SELECT>` when it runs and no
    /// condition holds. End the `$SELECT` with a `1:value` pair, unless that failure is intended.
    ///
    /// ```objectscript raises=<SELECT> write ##class(Demo.SelectWithoutDefault).Sign(0)
    /// Class Demo.SelectWithoutDefault
    /// {
    ///
    /// ClassMethod Sign(n As %Integer) As %String
    /// {
    ///     Quit $SELECT(n > 0:"positive", n < 0:"negative") //! A9241
    /// }
    ///
    /// }
    /// ```
    #[code = "A9241"]
    #[severity = Warning]
    #[message = "$SELECT without a default raises <SELECT> when no condition holds"]
    SelectWithoutDefault,
    /// ObjectScript has no function of this `$` name, which is usually a misspelling, and the
    /// message suggests the nearest names. IRIS refuses to compile the call
    /// (`ERROR #1016: Invalid function name`). A name starting with `$Z` is the exception, a
    /// user-defined function for `^%ZLANGF00` to define. IRIS compiles that call and raises
    /// `<SYNTAX>` when it runs if `^%ZLANGF00` does not define the function. Spell the function as
    /// ObjectScript names it.
    ///
    /// ```objectscript
    /// Class Demo.UnknownFunction
    /// {
    ///
    /// ClassMethod Size(text As %String) As %Integer
    /// {
    ///     Quit $LENGHT(text) //! A3850
    /// }
    ///
    /// }
    /// ```
    #[code = "A3850"]
    #[severity = Error]
    #[message = "${name} is not a recognized function{suggestions}"]
    UnknownFunction {
        name: String,
        suggestions: Suggestions,
    },
    /// ObjectScript has no special variable of this name, which is usually a misspelling, and the
    /// message suggests the nearest names. IRIS refuses to compile the code
    /// (`ERROR #1032: Invalid special variable`). A name starting with `$Z` is the exception, a
    /// user-defined special variable for `^%ZLANGV00` to define. IRIS compiles that code and raises
    /// `<SYNTAX>` when it runs if `^%ZLANGV00` does not define the variable. Spell the special
    /// variable as ObjectScript names it.
    ///
    /// ```objectscript
    /// Class Demo.UnknownSpecialVariable
    /// {
    ///
    /// ClassMethod Owner() As %String
    /// {
    ///     Quit $USER //! A9399
    /// }
    ///
    /// }
    /// ```
    #[code = "A9399"]
    #[severity = Error]
    #[message = "${name} is not a recognized special variable{suggestions}"]
    UnknownSpecialVariable {
        name: String,
        suggestions: Suggestions,
    },
    /// This argument to a macro whose body uses `##expression` or `##safeexpression`, as `$$$ERROR`
    /// does, is not an expression. Most often the argument is a message that lost its quotes. IRIS
    /// refuses to compile the method (`ERROR #1010: Missing right parenthesis` in the example).
    /// Quote the text, or pass an expression.
    ///
    /// ```objectscript
    /// Class Demo.InvalidMacroArgument
    /// {
    ///
    /// ClassMethod Save() As %Status
    /// {
    ///     Quit $$$ERROR($$$GeneralError, Not implemented) //! A6587
    /// }
    ///
    /// }
    /// ```
    #[code = "A6587"]
    #[severity = Error]
    #[message = "Invalid macro argument: {reason}"]
    InvalidMacroArgument { reason: String },
    /// IRIS computes the code of this macro while it compiles (`##expression`,
    /// `##safeexpression` or `##function` in the definition), and ascot does not run that
    /// computation. Where the macro stands as a whole command, joins its result to the text around
    /// it, or quotes an argument, ascot cannot tell what the code reads, sets or returns. The
    /// call is untyped and its arguments are not checked. After such a command any variable may
    /// be set, and none is reported as unread. IRIS compiles and runs the call. A method, or a
    /// macro without the directive, is checked in full.
    ///
    /// ```objectscript compiles
    /// Class Demo.ComputedMacro
    /// {
    ///
    /// ClassMethod Count() As %Integer
    /// {
    /// #define Fill(%name) ##expression("set %name = 1")
    ///     $$$Fill(count) //! A3391
    ///     Quit count
    /// }
    ///
    /// }
    /// ```
    #[code = "A3391"]
    #[severity = Information]
    #[message = "ascot does not evaluate this macro, which IRIS computes at compile time; its code is not checked"]
    ComputedMacro,
    /// This constant action is not one `$ZSTRIP` accepts. An action starts with `*` or with any of
    /// `<`, `>` and `=`, then lists mask codes from `A C E L N P U W`. A `'` before a code negates
    /// it, and negated codes follow the plain ones. IRIS compiles the call and raises `<FUNCTION>`
    /// when it runs. Write the action from those codes; the example wants `"<>W"`.
    ///
    /// ```objectscript raises=<FUNCTION> do ##class(Demo.InvalidZStripAction).Trim(" x ")
    /// Class Demo.InvalidZStripAction
    /// {
    ///
    /// ClassMethod Trim(text As %String) As %String
    /// {
    ///     Quit $ZSTRIP(text, "<>S") //! A3286
    /// }
    ///
    /// }
    /// ```
    #[code = "A3286"]
    #[severity = Error]
    #[message = "'{action}' is not a valid $ZSTRIP action: {reason}"]
    InvalidZStripAction {
        action: String,
        reason: &'static str,
    },
    /// The action of `$ZSTRIP` or the format of `$FNUMBER` is a number here, such as `2`. IRIS
    /// compiles the call and converts the number to the string `"2"` when it runs. No number is a
    /// valid action or format, so IRIS raises `<FUNCTION>`. Write the action or format as a quoted
    /// string. `$FNUMBER` takes the number of decimal places as its third argument,
    /// `$FNUMBER(value, "", 2)`.
    ///
    /// ```objectscript raises=<FUNCTION> do ##class(Demo.NumberImplicitlyConvertedToString).Amount(1234.5)
    /// Class Demo.NumberImplicitlyConvertedToString
    /// {
    ///
    /// ClassMethod Amount(value As %Numeric) As %String
    /// {
    ///     Quit $FNUMBER(value, 2) //! A9421 A7895
    /// }
    ///
    /// }
    /// ```
    #[code = "A9421"]
    #[severity = Warning]
    #[message = "{value} is a number here, implicitly converted to the string \"{value}\""]
    NumberImplicitlyConvertedToString { value: String },
    /// This `Do` drops the `%Status` or `%Boolean` the call returns, which says whether the call
    /// worked. The caller goes on as if it had. IRIS compiles and runs the call. Where the outcome
    /// matters, keep the value, with `Set sc = ..Save("Ann")` and `$$$ISERR(sc)` or with
    /// `If ..Save("Ann")`. Where it does not, `Do` is the usual call. A stream's `Write` and a
    /// collection's `Insert` return a `%Status` too.
    ///
    /// ```objectscript compiles
    /// Class Demo.DiscardedReturnValue
    /// {
    ///
    /// ClassMethod Save(name As %String) As %Status
    /// {
    ///     Set ^Demo.Names(name) = $Horolog
    ///     Quit $$$OK
    /// }
    ///
    /// ClassMethod Call()
    /// {
    ///     Do ..Save("Ann") //! A4556
    /// }
    ///
    /// }
    /// ```
    #[code = "A4556"]
    #[severity = Information]
    #[message = "Do discards the {class} this call returns"]
    DiscardedReturnValue { class: String },
    /// This command, function or special variable is spelled in a form or case the style does not
    /// allow. `s` breaks `{"form":"long"}`, and `SET` breaks `{"case":"pascal"}`. The `command`,
    /// `function` and `variable` rules apply to every keyword of their kind. A `commandSet`,
    /// `functionPiece` or `variableHorolog` rule applies to that one keyword. Write the spelling
    /// the message gives.
    ///
    /// ```objectscript style={"command":{"form":"long","case":"pascal"},"function":{"form":"long","case":"pascal"},"variable":{"form":"long","case":"upper"}}
    /// Class Demo.KeywordStyle
    /// {
    ///
    /// ClassMethod FirstName(fullName As %String) As %String
    /// {
    ///     s first = $Piece(fullName, " ") //! S2839
    ///     Set first = first _ $h //! S2839
    ///     Quit $zcvt(first, "U") //! S2839
    /// }
    ///
    /// }
    /// ```
    #[code = "S2839"]
    #[severity = Warning]
    #[message = "{kind} `{found}` should be written `{expected}`"]
    KeywordStyle {
        kind: tygr_objectscript::cos::KeywordKind,
        found: String,
        expected: String,
    },
    /// Under `{"allowBracelessControlFlow":false}`, this `If`, `Else` or `For` governs the rest of
    /// its line instead of a `{ }` block. IRIS compiles this legacy form. Put the commands it
    /// governs in a block, as in `If x { Set y = 1 }`. Only a `For` has a fix: the legacy `If`
    /// sets `$TEST` and the legacy `Else` reads it, while the block forms do neither, so rewriting
    /// one needs a look at whether `$TEST` is used afterwards. An argumentless `If` becomes
    /// `If $TEST { }`, and an `Else` that follows no `If`, as after a timed `Lock`, becomes
    /// `If '$TEST { }`.
    ///
    /// ```objectscript style={"allowBracelessControlFlow":false}
    /// Class Demo.BracelessControlFlow
    /// {
    ///
    /// ClassMethod Countdown(from As %Integer)
    /// {
    ///     For i = from:-1:1 Write i, ! //! S2684
    ///     If from < 1 Write "Nothing to count", ! //! S2684
    ///     Else  Write "Liftoff", ! //! S2684
    /// }
    ///
    /// }
    /// ```
    #[code = "S2684"]
    #[severity = Warning]
    #[message = "Give this `{keyword}` a `{{ }}` block"]
    BracelessControlFlow { keyword: &'static str },
    /// Under `{"allowQuitForReturn":false}`, this `Quit` stands in no loop, `Try` or `Catch` block,
    /// and an `If` block does not count as one. Such a `Quit` leaves the method, procedure or
    /// label, which is what `Return` does. Write `Return` instead. Keep `Quit` for leaving a loop,
    /// `Try` or `Catch` block, where `Return` would leave the whole method.
    ///
    /// ```objectscript style={"allowQuitForReturn":false}
    /// Class Demo.QuitExits
    /// {
    ///
    /// ClassMethod CountTo(limit As %Integer) As %Integer
    /// {
    ///     Set count = 0
    ///     For {
    ///         Set count = count + 1
    ///         If count >= limit Quit
    ///     }
    ///     Quit count //! S4151
    /// }
    ///
    /// }
    /// ```
    #[code = "S4151"]
    #[severity = Warning]
    #[message = "Use `Return` to leave a method or procedure; `Quit` is for loops and `Try` blocks"]
    QuitExits,
    /// Under `{"allowRequiredAfterOptional":false}`, this formal argument has no default and
    /// follows one that has, as `b` does in `M(a As %String = "", b As %String)`. A call that
    /// passes only `a` leaves `b` undefined, so reading `b` raises `<UNDEFINED>`. Put the arguments
    /// without a default first. ascot offers no fix: moving an argument changes every call that
    /// passes it by position, and IRIS refuses an override whose arguments come in another order
    /// (ERROR #5478).
    ///
    /// ```objectscript style={"allowRequiredAfterOptional":false}
    /// Class Demo.RequiredAfterOptional
    /// {
    ///
    /// ClassMethod Greet(greeting As %String = "Hello", name As %String) As %String //! S6174
    /// {
    ///     Return greeting _ ", " _ name
    /// }
    ///
    /// }
    /// ```
    #[code = "S6174"]
    #[severity = Warning]
    #[message = "Argument '{name}' has no default but follows one that has"]
    RequiredAfterOptional { name: String },
    /// Under `{"command":{"allowPostconditionOnArgument":false}}`, a postconditional on an argument
    /// of `Do`, `Goto` or `Xecute` is reported, as in `Do ^R:x`. The same key under `commandDo`,
    /// `commandGoto` or `commandXecute` sets the rule for that one command. A condition on an
    /// argument skips that argument alone, while one on the keyword, as in `Do:x ^R`, skips the
    /// whole command. Move the condition onto the keyword, and split a command with several
    /// arguments into one command per argument. A fix is offered only where that cannot change
    /// what runs: IRIS evaluates what an argument passes before the argument's condition, so
    /// `Do Log(name):verbose` raises `<UNDEFINED>` for an undefined `name` even when `verbose` is
    /// false, and `Do:verbose Log(name)` does not.
    ///
    /// ```objectscript style={"command":{"allowPostconditionOnArgument":false}}
    /// Class Demo.ArgumentPostconditional
    /// {
    ///
    /// ClassMethod Run(verbose As %Boolean)
    /// {
    ///     Do ..Log("starting"):verbose //! S6307
    ///     Do:verbose ..Log("done")
    /// }
    ///
    /// ClassMethod Log(text As %String)
    /// {
    ///     Write text, !
    /// }
    ///
    /// }
    /// ```
    #[code = "S6307"]
    #[severity = Warning]
    #[message = "Put the postconditional on the command keyword, not on its argument"]
    ArgumentPostconditional,
    /// Under `{"conditionAnd":"double-ampersand"}`, the conditions of an `If`, `ElseIf`, `While` or
    /// `Do ... While` joined by a comma are reported, as in `If a, b`. Under `"comma"`, conditions
    /// joined by `&&` are reported, as in `If a && b`. An `&&` with `||` after it is left alone,
    /// since `If a && b || c` does not mean `If a, b || c`, and so is a comma beside a lone
    /// indirection, as in `If @test, ready`, since `@test` may hold several conditions.
    /// Both forms stop at the first false condition. ObjectScript evaluates operators left to
    /// right, so `If n >= low && n <= high` means `((n >= low) && n) <= high`. Join the conditions
    /// as the message says, with parentheses around each condition that has operators of its own.
    /// In an `If` without braces there is no fix: it sets `$TEST` at each comma, so `If a, $TEST`
    /// and `If a && $TEST` differ.
    ///
    /// ```objectscript style={"conditionAnd":"double-ampersand"}
    /// Class Demo.AndOperator
    /// {
    ///
    /// ClassMethod InRange(n As %Integer, low As %Integer, high As %Integer) As %Boolean
    /// {
    ///     If n >= low, n <= high Quit 1 //! S7442
    ///     Quit 0
    /// }
    ///
    /// }
    /// ```
    #[code = "S7442"]
    #[severity = Warning]
    #[message = "Join these conditions with `{wanted}`"]
    AndOperator { wanted: crate::bindings::AndOperator },
    /// Under `{"maxNewPerBlock":N}`, each `New` past the Nth in one method body, routine body,
    /// label body or `{ }` block is reported. A nested block counts its own `New` commands. Gather
    /// the names into one `New a, b`.
    ///
    /// ```objectscript style={"maxNewPerBlock":1}
    /// ROUTINE Demo.NewPerBlock
    /// Report
    ///     New count
    ///     New total //! S3918
    ///     Set count = 3, total = 10
    ///     Write count, " items, total ", total, !
    ///     Quit
    /// ```
    #[code = "S3918"]
    #[severity = Warning]
    #[message = "The style allows {max} `New` per block; this is one more"]
    NewPerBlock { max: u32 },
    /// Under `{"maxCommandsPerLine":N}`, each command past the Nth on one line is reported. An
    /// `If`, `Else` or `For` without braces counts as one command together with the commands it
    /// governs. Move the extra commands to lines of their own.
    ///
    /// ```objectscript style={"maxCommandsPerLine":1}
    /// Class Demo.CommandsPerLine
    /// {
    ///
    /// ClassMethod Greet(name As %String)
    /// {
    ///     Set greeting = "Hello, " _ name Write greeting, ! //! S5260
    /// }
    ///
    /// }
    /// ```
    #[code = "S5260"]
    #[severity = Warning]
    #[message = "The style allows {max} command(s) per line; this is one more"]
    CommandsPerLine { max: u32 },
    /// Under `{"requireDescription":{"minBodyCommands":N}}`, a method whose body has N commands or
    /// more and no description is reported. The same rule applies to a routine label with a formal
    /// argument list. A method's description is the `///` lines right above it, and a label's is
    /// the comment lines right above it. Private methods are exempt. Commands inside blocks count,
    /// and so do the commands after an `If` or `For` on its line. A macro call counts as one
    /// command, whatever it expands to. Write above the method or label what it does.
    ///
    /// ```objectscript style={"requireDescription":{"minBodyCommands":2}}
    /// Class Demo.Undescribed
    /// {
    ///
    /// /// The larger of `a` and `b`.
    /// ClassMethod Max(a As %Integer, b As %Integer) As %Integer
    /// {
    ///     If a > b Quit a
    ///     Quit b
    /// }
    ///
    /// ClassMethod Min(a As %Integer, b As %Integer) As %Integer //! S7126
    /// {
    ///     If a < b Quit a
    ///     Quit b
    /// }
    ///
    /// }
    /// ```
    #[code = "S7126"]
    #[severity = Warning]
    #[message = "Describe this {kind}: its body is {commands} command(s)"]
    Undescribed { kind: String, commands: usize },
    /// Under `{"openBrace":{"newlineBefore":false}}`, a block's `{` on a line below its command is
    /// reported. Under `true`, one on the command's line is reported, as in `If x {`. Move the
    /// brace onto the command's line or onto the line below it, as the message says.
    ///
    /// ```objectscript style={"openBrace":{"newlineBefore":false}}
    /// Class Demo.OpenBraceBreak
    /// {
    ///
    /// ClassMethod Sign(n As %Integer) As %Integer
    /// {
    ///     If n < 0
    ///     { //! S8215
    ///         Quit -1
    ///     }
    ///     Quit 1
    /// }
    ///
    /// }
    /// ```
    #[code = "S8215"]
    #[severity = Warning]
    #[message = "Put {wanted} before `{{`"]
    OpenBraceBreak { wanted: Break },
    /// Under `{"openBrace":{"newlineAfter":true}}`, a block's first command on the line of its `{`
    /// is reported, as in `If x { Set y = 1`. Under `false`, one on a line below the `{` is
    /// reported. Move the first command onto the line below the brace or onto the brace's line, as
    /// the message says.
    ///
    /// ```objectscript style={"openBrace":{"newlineAfter":true}}
    /// Class Demo.BodyBreak
    /// {
    ///
    /// ClassMethod Sign(n As %Integer) As %Integer
    /// {
    ///     If n < 0 { Quit -1 } //! S4933
    ///     Quit 1
    /// }
    ///
    /// }
    /// ```
    #[code = "S4933"]
    #[severity = Warning]
    #[message = "Put {wanted} after `{{`"]
    BodyBreak { wanted: Break },
    /// Under `{"closeBrace":{"newlineBefore":true}}`, a block's `}` on the line of its last command
    /// is reported, as in `Set y = 1 }`. Under `false`, one on a line below the last command is
    /// reported. Move the brace onto the line below the last command or onto the last command's
    /// line, as the message says.
    ///
    /// ```objectscript style={"closeBrace":{"newlineBefore":true}}
    /// Class Demo.CloseBraceBreak
    /// {
    ///
    /// ClassMethod Sign(n As %Integer) As %Integer
    /// {
    ///     If n < 0 {
    ///         Quit -1 } //! S3627
    ///     Quit 1
    /// }
    ///
    /// }
    /// ```
    #[code = "S3627"]
    #[severity = Warning]
    #[message = "Put {wanted} before `}}`"]
    CloseBraceBreak { wanted: Break },
    /// Under `{"closeBrace":{"newlineAfter":false}}`, an `Else`, `ElseIf` or `Catch` on a line
    /// below the `}` it follows is reported. Under `true`, one on the brace's line is reported, as
    /// in `} Else {`. Move the keyword onto the brace's line or onto the line below it, as the
    /// message says.
    ///
    /// ```objectscript style={"closeBrace":{"newlineAfter":false}}
    /// Class Demo.ChainBreak
    /// {
    ///
    /// ClassMethod Sign(n As %Integer) As %Integer
    /// {
    ///     If n < 0 {
    ///         Quit -1
    ///     }
    ///     Else { //! S9048
    ///         Quit 1
    ///     }
    /// }
    ///
    /// }
    /// ```
    #[code = "S9048"]
    #[severity = Warning]
    #[message = "Put {wanted} between `}}` and `{keyword}`"]
    ChainBreak {
        keyword: &'static str,
        wanted: Break,
    },
    /// Under `{"indent":{"unit":" "}}`, a command, `{` or `}` that begins its line and is not
    /// indented to its depth is reported. The `unit` is one level, given as spaces or a tab. A
    /// method body's or a label's commands sit one level in, and each `{ }` block adds a level. A
    /// brace that begins its line sits at its block's depth. A line on which a command continues
    /// sits one level deeper than the command. Inside parentheses or a JSON literal that an earlier
    /// line left open, it sits one level deeper than the line that opened them, and a line that
    /// starts with the closing bracket sits level with that line: after `Set o = {`, the line
    /// `"a": 1` is one level deeper than the `Set` and the `}` is level with it. Indent the line as
    /// the message says.
    ///
    /// ```objectscript style={"indent":{"unit":"    "}}
    /// Class Demo.Indentation
    /// {
    ///
    /// ClassMethod Sign(n As %Integer) As %Integer
    /// {
    ///     If n < 0 {
    ///       Quit -1 //! S6829
    ///     }
    ///     Quit 1
    /// }
    ///
    /// }
    /// ```
    #[code = "S6829"]
    #[severity = Warning]
    #[message = "Indent this line {wanted}, not {found}"]
    Indentation { wanted: String, found: String },
    /// This comma in a list is not spaced as the `spaceAfterComma` option requires. Under
    /// `{"spaceAfterComma":true}`, a comma has one space after it and none before. Under `false`,
    /// it has no space on either side. Only the blanks that touch the comma count: a comment beside
    /// it stays where it is. A comma next to a line break, one beside an omitted item, and one
    /// inside a macro call or written by a macro are not checked. Respace the comma as the message
    /// says.
    ///
    /// ```objectscript style={"spaceAfterComma":true}
    /// Class Demo.CommaSpacing
    /// {
    ///
    /// ClassMethod Pair(a As %String, b As %String) As %List
    /// {
    ///     Quit $ListBuild(a,b) //! S5583
    /// }
    ///
    /// }
    /// ```
    #[code = "S5583"]
    #[severity = Warning]
    #[message = "This comma wants {wanted}"]
    CommaSpacing { wanted: CommaSpace },
    /// This constant `$FNUMBER` format holds a character that is no format code, or two codes that
    /// IRIS forbids together. The format codes are `+ - , . D E G L N O P T`. The forbidden pairs
    /// are `,.`, `,N`, `.O`, `EG`, `LP`, `LT`, `PT`, `P+` and `P-`, in either order. IRIS compiles
    /// the call and raises `<FUNCTION>` when it runs, or `<SYNTAX>` when the pair includes `P`.
    /// Drop the stray character, or one code of the pair.
    ///
    /// ```objectscript raises=<FUNCTION> do ##class(Demo.InvalidFNumberFormat).Amount(1234.5)
    /// Class Demo.InvalidFNumberFormat
    /// {
    ///
    /// ClassMethod Amount(value As %Numeric) As %String
    /// {
    ///     Quit $FNUMBER(value, ",.", 2) //! A7895
    /// }
    ///
    /// }
    /// ```
    #[code = "A7895"]
    #[severity = Error]
    #[message = "'{format}' is not a valid $FNUMBER format: {reason}"]
    InvalidFNumberFormat { format: String, reason: String },
    /// This `Quit` or `Return` carries no value in a method that declares a return type. In a
    /// label, the same is reported when an earlier `Quit` carries a value and this one does not.
    /// IRIS compiles the code. A call that takes the value raises `<COMMAND>` when it runs, while a
    /// `Do` call runs fine. Return a value of the declared type, or drop the `As` clause if the
    /// method has nothing to return. In a label, give every `Quit` a value or none.
    ///
    /// ```objectscript raises=<COMMAND> write ##class(Demo.ReturnNothingForX).Half(3)
    /// Class Demo.ReturnNothingForX
    /// {
    ///
    /// ClassMethod Half(n As %Integer) As %Integer
    /// {
    ///     If n # 2 Quit //! A6781
    ///     Quit n / 2
    /// }
    ///
    /// }
    /// ```
    #[code = "A6781"]
    #[severity = Error]
    #[message = "Returns nothing where '{wanted}' is declared"]
    ReturnNothingForX { wanted: Ty },
    /// This `Quit` or `Return` carries a value in a method that declares no return type. In a
    /// label, the same is reported when an earlier `Quit` carries no value and this one does. IRIS
    /// compiles and runs the code, and a call that takes the value gets it. Declare the return type
    /// with `As`, or drop the value. In a label, give every `Quit` a value or none.
    ///
    /// ```objectscript compiles
    /// Class Demo.ReturnXForNothing
    /// {
    ///
    /// ClassMethod Log(message As %String)
    /// {
    ///     Write message, !
    ///     Quit 1 //! A8997
    /// }
    ///
    /// }
    /// ```
    #[code = "A8997"]
    #[severity = Warning]
    #[message = "Returns a '{actual}' where no return type is declared"]
    ReturnXForNothing { actual: Ty },
    /// This `Quit` carries a value inside a `For`, `While`, `Do ... While`, `Try` or `Catch` block.
    /// Such a `Quit` leaves only the block, so no caller takes the value. In a `While`,
    /// `Do ... While`, `Try` or `Catch` block, IRIS refuses to compile it with `ERROR #1043`. In a
    /// `For` loop, IRIS compiles it and raises `<COMMAND>` when it runs. Leave the block with a
    /// bare `Quit` and return the value after it, or `Return` it from inside.
    ///
    /// ```objectscript raises=<COMMAND> do ##class(Demo.QuitXInControl).FirstNegative($ListBuild(1, -2, 3))
    /// Class Demo.QuitXInControl
    /// {
    ///
    /// ClassMethod FirstNegative(list As %List) As %Integer
    /// {
    ///     For i = 1:1:$ListLength(list) {
    ///         Set item = $List(list, i)
    ///         If item < 0 Quit item //! A4963
    ///     }
    ///     Quit 0
    /// }
    ///
    /// }
    /// ```
    #[code = "A4963"]
    #[severity = Error]
    #[message = "Quit inside a loop or Try block takes no value; this one carries {actual}"]
    QuitXInControl { actual: Ty },
    /// This call passes an argument without a `.` to an `Output` formal argument, or with a `.` to
    /// one that is neither `ByRef` nor `Output`. Only the `.` in the call passes by reference,
    /// whatever `ByRef`, `Output` or a label's `&` declares. IRIS compiles and runs either call.
    /// Add or drop the `.`, or declare the formal argument to match. A plain variable passed to a
    /// `ByRef` formal argument is A6204 instead.
    ///
    /// ```objectscript compiles
    /// Class Demo.MismatchArgumentAndArgumentMode
    /// {
    ///
    /// ClassMethod Next(Output value As %Integer)
    /// {
    ///     Set value = 1
    /// }
    ///
    /// ClassMethod Call() As %Integer
    /// {
    ///     Set value = 0
    ///     Do ..Next(value) //! A5579
    ///     Quit value
    /// }
    ///
    /// }
    /// ```
    #[code = "A5579"]
    #[severity = Warning]
    #[message = "Passing {actual} argument to '{name}', which is {wanted} formal argument"]
    MismatchArgumentAndArgumentMode {
        name: String,
        wanted: Mode,
        actual: Mode,
    },
    /// This call passes a plain variable without a `.` to a `ByRef` formal argument. IRIS compiles
    /// and runs the call, passing the variable by value, so an assignment the callee makes to it
    /// stays in the callee. This is often meant, since `ByRef` also marks a formal argument that
    /// may take an array, and an input passed by value loses nothing. Put a `.` before the argument
    /// when the caller needs the callee's result.
    ///
    /// ```objectscript compiles
    /// Class Demo.ByValueToByRef
    /// {
    ///
    /// ClassMethod Increment(ByRef counter As %Integer)
    /// {
    ///     Set counter = counter + 1
    /// }
    ///
    /// ClassMethod Call() As %Integer
    /// {
    ///     Set counter = 0
    ///     Do ..Increment(counter) //! A6204
    ///     Quit counter
    /// }
    ///
    /// }
    /// ```
    #[code = "A6204"]
    #[severity = Information]
    #[message = "'{name}' is a ByRef formal argument and gets a copy of the argument: an assignment the callee makes to it stays there, which may be intended"]
    ByValueToByRef { name: String },
    /// The variable has a value on some branches that reach this use and none on others. This
    /// happens when it is assigned under a condition or killed on one branch. It also happens after
    /// a command or function that assigns only what it finds. A `$Data`, `$Order` or `$ListNext`
    /// call that finds nothing leaves its value argument as it was. A `FETCH` that finds no row
    /// leaves the variables of its `INTO` list as they were. `Set $ListBuild(a, b) = list` assigns
    /// each variable only when the list has a value for it. IRIS compiles the code and raises
    /// `<UNDEFINED>` when a branch without the value runs. Assign the variable on every branch, or
    /// read it through `$Get`.
    ///
    /// The value of a call to a method that declares no return type is reported too. IRIS raises
    /// `<COMMAND>` when the method returns nothing. Declare the return type with `As`.
    ///
    /// ```objectscript raises=<UNDEFINED> do ##class(Demo.MaybeUndefined).Label(1)
    /// Class Demo.MaybeUndefined
    /// {
    ///
    /// ClassMethod Label(count As %Integer) As %String
    /// {
    ///     If count > 1 Set suffix = "s"
    ///     Quit "item" _ suffix //! A6826
    /// }
    ///
    /// }
    /// ```
    #[code = "A6826"]
    #[severity = Warning]
    #[message = "This '{ty}' value may be undefined{expr}"]
    MaybeUndefined { ty: Ty, expr: Detail },
    /// The variable has no value on any branch that reaches this use. This happens when nothing
    /// assigns it, or when every assignment is killed or skipped on the way. IRIS compiles the code
    /// and raises `<UNDEFINED>` when it runs. Assign the variable first, or read it through `$Get`.
    ///
    /// ```objectscript raises=<UNDEFINED> do ##class(Demo.Undefined).Total()
    /// Class Demo.Undefined
    /// {
    ///
    /// ClassMethod Total() As %Integer
    /// {
    ///     Set sum = 0
    ///     Quit sum + count //! A7095
    /// }
    ///
    /// }
    /// ```
    #[code = "A7095"]
    #[severity = Error]
    #[message = "This value is undefined{expr}"]
    Undefined { expr: Detail },
    /// `..Member`, `$this` or `##this` appears in a routine, which belongs to no class. IRIS
    /// compiles the routine, and at run time `$this` is the current object of the method that
    /// called it, if a method did. With no current object, `..Member` raises `<NO CURRENT OBJECT>`.
    /// Pass the object in as an argument instead, which lets ascot check the member.
    ///
    /// ```objectscript raises=<NO CURRENT OBJECT> do Main^Demo.NotInClass
    /// ROUTINE Demo.NotInClass
    /// Main
    ///     Write ..Name, ! //! A1368
    ///     Quit
    /// ```
    #[code = "A1368"]
    #[severity = Warning]
    #[message = "Not in a class context; this relies on `$this` being set when it runs"]
    NotInClass,
    /// The callee's public list names a variable that is private here. In a procedure block, a
    /// local the public list does not name is private. IRIS compiles the call, and the callee works
    /// on the public variable of that name. Unless code outside the block set it, that variable is
    /// undefined, and reading it raises `<UNDEFINED>`. Add the variable to this block's public
    /// list, or pass it as an argument.
    ///
    /// ```objectscript raises=<UNDEFINED> do Main^Demo.RequirePrivateVariable
    /// ROUTINE Demo.RequirePrivateVariable
    /// Main() Public {
    ///     Set total = 0
    ///     Do Add(5) //! A4025
    ///     Write total, !
    ///     Quit
    /// }
    /// Add(n) [total] {
    ///     Set total = total + n
    ///     Quit
    /// }
    /// ```
    #[code = "A4025"]
    #[severity = Error]
    #[message = "The callee's public list names '{name}', which is private here"]
    RequirePrivateVariable { name: String },
    /// ascot does not check this construct, though IRIS compiles it. ascot skips an argumentless
    /// `Do` and its dotted block, then checks what follows. It likewise skips an `Else` or `ElseIf`
    /// not directly after an `If`, such as one after a dotted `Do` block. A `Goto` with no argument
    /// or several, a `Break` with one, or a `Kill` of a macro ends the method's or label's
    /// checking. So does a `#Dim` as `List Of` or `Array Of`, or `##quoteExp(...)`. A `Do` of a
    /// label or an `If` block is checked.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.Unimplemented
    /// Main
    ///     Set count = 0
    ///     Do //! A4043
    ///     . Set count = count + 1
    ///     Write count, !
    ///     Quit
    /// ```
    #[code = "A4043"]
    #[severity = Information]
    #[message = "Type checking not implemented for '{what}'"]
    Unimplemented { what: String },
    /// A method uses a macro that another method's body `#define`s. IRIS compiles a class's methods
    /// into one routine in name order, and a `#define` holds for the rest of the routine. In a
    /// method that sorts before the defining one, the macro is undefined, and IRIS refuses to
    /// compile the line (`MPP5610: Referenced macro not defined`). Renaming either method can
    /// reverse that order. Define the macro in an include file the class `Include`s.
    ///
    /// ```objectscript compiles
    /// Class Demo.MacroFromMethodBody
    /// {
    ///
    /// ClassMethod Greet() As %String
    /// {
    ///     #define GREETING "Hello"
    ///     Quit $$$GREETING
    /// }
    ///
    /// ClassMethod Shout() As %String
    /// {
    ///     Quit $$$GREETING_"!" //! A3904
    /// }
    ///
    /// }
    /// ```
    #[code = "A3904"]
    #[severity = Warning]
    #[message = "The macro '{name}' is defined in the body of method '{method}', which only the methods compiled after it see"]
    MacroFromMethodBody { name: String, method: String },
    /// `$$$Name` names a macro with no `#define` in the file or in a file it `#include`s. A class
    /// also sees the macros of the include files it or a superclass `Include`s, and of the system
    /// include files every class gets; a routine sees those once it `#include`s `%occInclude`.
    /// IRIS refuses to compile the line (`MPP5610: Referenced macro not defined`). Fix the name,
    /// or bring in the file that defines it with `#include` in a routine or `Include` in a class.
    ///
    /// ```objectscript
    /// Class Demo.UndefinedMacro
    /// {
    ///
    /// ClassMethod Check(sc As %Status) As %Boolean
    /// {
    ///     Quit $$$ISOKAY(sc) //! A2797
    /// }
    ///
    /// }
    /// ```
    #[code = "A2797"]
    #[severity = Error]
    #[message = "The macro '{name}' is undefined{suggestions}"]
    UndefinedMacro {
        name: String,
        suggestions: Suggestions,
    },
    /// A `Continue` stands outside any loop. `Continue` starts the next iteration of the enclosing
    /// `For`, `While` or `Do ... While` loop, and an `If` or `Try` block is not a loop. IRIS
    /// refuses to compile the code (`ERROR #1051: CONTINUE is not within a loop`). To leave the
    /// method instead, use `Quit` or `Return`.
    ///
    /// ```objectscript
    /// Class Demo.ContinueNotInLoop
    /// {
    ///
    /// ClassMethod Keep(item As %String) As %Boolean
    /// {
    ///     If item = "" Continue //! A5789
    ///     Quit 1
    /// }
    ///
    /// }
    /// ```
    #[code = "A5789"]
    #[severity = Error]
    #[message = "CONTINUE is not within a loop"]
    ContinueNotInLoop,
    /// Two members of one kind share a name, such as two properties `Name`, or a method and a class
    /// method both named `Run`. A property and a method may share a name. IRIS refuses to load the
    /// class (`Element name conflict`). The second declaration is marked. Rename it, or merge the
    /// two.
    ///
    /// ```objectscript
    /// Class Demo.DuplicatedMemberName Extends %RegisteredObject
    /// {
    ///
    /// Property Name As %String;
    ///
    /// Property Name As %String(MAXLEN = 100); //! A3119
    ///
    /// }
    /// ```
    #[code = "A3119"]
    #[severity = Error]
    #[message = "Member '{name}' is defined twice"]
    DuplicatedMemberName { name: String },
    /// A method has the name of a label in an include file that the class or a superclass
    /// `Include`s, or that such a file `#include`s. IRIS compiles a class's methods into one
    /// routine with the lines of its include files, each method under a label of its name. The
    /// method's label redefines the include file's label, and IRIS refuses to compile the class
    /// (`<LABELREDEF>`). Rename the method, or the label.
    ///
    /// ```objectscript
    /// ROUTINE Demo.Formatting [Type=INC]
    /// Pad(text, width) {
    ///     Quit $Justify(text, width)
    /// }
    /// Version
    ///     Quit "1.0"
    /// ```
    ///
    /// ```objectscript
    /// Include Demo.Formatting
    ///
    /// Class Demo.Report Extends %RegisteredObject
    /// {
    ///
    /// ClassMethod Pad(text As %String) As %String //! A6442
    /// {
    ///     Quit $Justify(text, 10)
    /// }
    ///
    /// ClassMethod Version() As %String //! A6442
    /// {
    ///     Quit "2.0"
    /// }
    ///
    /// }
    /// ```
    #[code = "A6442"]
    #[severity = Error]
    #[message = "Method '{name}' has the name of a label in include file '{include}', which IRIS refuses (<LABELREDEF>)"]
    MethodNamedLikeIncludedLabel { name: String, include: String },
    /// Another open file declares a class of this name, so the workspace holds two definitions.
    /// IRIS stores one definition per class name, so loading both files makes the second overwrite
    /// the first. Keep one file, or rename one class.
    #[code = "A3717"]
    #[severity = Warning]
    #[message = "Class '{name}' is also declared in {other_uri}"]
    DuplicateClassName { name: String, other_uri: String },
    /// Two class methods or class queries take one SQL name in one schema: a member marked
    /// `SqlProc`, and a class query without it too, as in the second example, although SQL cannot
    /// call that one. The name is `Class_Member`, or the member's `SqlName` instead, and a
    /// subclass projects each member it inherits as `Subclass_Member`. SQL ignores letter case in
    /// these names. IRIS refuses to compile the class (`ERROR #5083` in the example). When the two
    /// are in different classes, IRIS refuses the one it compiles second. When two methods of one
    /// class have SQL names that differ only in letter case, IRIS compiles the class and projects
    /// only the method whose name sorts last, so a call meant for the other runs that one. Give one
    /// of the two another `SqlName`.
    ///
    /// In one class, the later declaration is marked, or the class's name when both are inherited.
    /// In two classes, both are marked. A member that may project no procedure is not counted, such
    /// as a method generator or a member of a class that is not in the workspace.
    ///
    /// Tables and views share names of their own. A persistent class takes its `SqlTableName`, else
    /// its own name, for its table; a class query marked `SqlView` takes its `SqlViewName`, else
    /// its own name, and a subclass takes each view it inherits again. IRIS refuses the class that
    /// finds the name taken (`ERROR #5523` for its table, `ERROR #5521` for its view as in the
    /// third example); compiling two classes together, it may accept both and project one view
    /// only. The class's name is marked for its table or a view it inherits.
    ///
    /// ```objectscript
    /// Class Demo.Invoice
    /// {
    ///
    /// ClassMethod Net(amount As %Numeric) As %Numeric [ SqlName = Total, SqlProc ]
    /// {
    ///     Quit amount
    /// }
    ///
    /// ClassMethod Taxed(amount As %Numeric, rate As %Numeric) As %Numeric [ SqlName = Total, SqlProc ] //! A8823
    /// {
    ///     Quit amount * rate
    /// }
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Class Demo.Shipment
    /// {
    ///
    /// Query Pending() As %SQLQuery
    /// {
    /// SELECT 1 AS Parcels
    /// }
    ///
    /// ClassMethod Waiting() As %Integer [ SqlName = Shipment_Pending, SqlProc ] //! A8823
    /// {
    ///     Quit 1
    /// }
    ///
    /// }
    /// ```
    ///
    /// ```objectscript
    /// Class Demo.Parcel Extends %Persistent
    /// {
    ///
    /// Query Parcel() As %SQLQuery [ SqlView ] //! A8823
    /// {
    /// SELECT 1 AS Weight
    /// }
    ///
    /// }
    /// ```
    #[code = "A8823"]
    #[severity = Error]
    #[message = "The SQL name '{name}' is already taken by {kind} '{other}'"]
    SqlProcedureNameDuplicated { name: String, kind: SqlMemberKind, other: String },
    /// A method body, or an argument default in `{braces}`, does not parse. When the body does not
    /// parse, ascot checks nothing in it. IRIS refuses to compile the class
    /// (`ERROR #1026: Invalid command` in the example). The message names the mistake where it is
    /// clear, and otherwise lists what could come next at that point. Correct the marked line.
    ///
    /// ```objectscript
    /// Class Demo.InvalidSyntax
    /// {
    ///
    /// ClassMethod Greet(name As %String)
    /// {
    ///     Wrte "Hello, ", name, ! //! A8073
    /// }
    ///
    /// }
    /// ```
    #[code = "A8073"]
    #[severity = Error]
    #[message = "Syntax error {scope}: {detail}"]
    InvalidSyntax {
        scope: SyntaxScope,
        detail: String,
    },
    /// A formal argument's default is neither a literal nor an expression in `{braces}`, as in
    /// `= $Username` or `= $$$OK`. A literal is a string or a number with an optional sign. IRIS
    /// refuses to compile the class (`ERROR #5559`). Write a literal, or put the expression in
    /// braces, as in `= {$Username}`.
    ///
    /// ```objectscript rejected
    /// Class Demo.UnbracedDefault
    /// {
    ///
    /// ClassMethod Greet(name As %String = $Username) As %String //! A7415
    /// {
    ///     Quit "Hello, " _ name
    /// }
    ///
    /// }
    /// ```
    #[code = "A7415"]
    #[severity = Error]
    #[message = "Argument default '{default}' is neither a literal nor an expression in braces, which IRIS refuses (ERROR #5559)"]
    UnbracedDefaultExpression { default: String },
    /// A class header or member declaration, or a line of a routine or include file, does not
    /// parse. A method body that does not parse is A8073. ascot checks nothing else in the
    /// document. IRIS refuses to compile a class definition it cannot parse (`ERROR #5559`). A
    /// routine still compiles, though IRIS reports the bad line (`ERROR #1026`), and that line
    /// raises `<SYNTAX>` when it runs. An include file's bad line gets the same report in every
    /// routine that includes it. Correct the marked line.
    ///
    /// ```objectscript rejected
    /// Class Demo.DocumentSyntaxError
    /// {
    ///
    /// Property Name As %String [ Required ; //! A1727
    ///
    /// }
    /// ```
    #[code = "A1727"]
    #[severity = Error]
    #[message = "Syntax error {scope}: {detail}"]
    DocumentSyntaxError {
        scope: SyntaxScope,
        detail: String,
    },
    /// The body of a label, or a routine's main body, ends without a `Quit` or `Return`, and no
    /// label follows for it to fall into. Either is reported when nothing follows it or a procedure
    /// block comes next. IRIS compiles the body and quits at its end implicitly, so the code runs.
    /// End the body with an explicit `Quit` to show that it ends on purpose. The last label inside
    /// the braces of an `If` or similar block is reported too. There IRIS goes on after the closing
    /// brace, so move the label to the top level of the body rather than add a `Quit`.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.MissingQuit
    /// Main
    ///     Do Report
    ///     Write "done", !
    ///     Quit
    /// Report
    ///     Write "reporting", ! //! A7548
    /// ```
    #[code = "A7548"]
    #[severity = Warning]
    #[message = "No QUIT or RETURN at the end of the body"]
    MissingQuit,
    /// The marked form is one IRIS does not allow where it stands. IRIS refuses to compile:
    ///
    /// - an error trap set inside `Try`, an offset in a trap label, or a block in braces after an
    ///   argumentless `If`;
    /// - a by-reference argument that is not a variable name or indirection;
    /// - `New` of a special variable other than `$ESTACK`, `$ETRAP`, `$NAMESPACE` or `$ROLES`;
    /// - in a procedure block, `Goto @target`, a `Goto` or `Do` with an offset to one of its
    ///   labels, or a `$ZTRAP` value that is not a literal label of its own.
    ///
    /// Two forms compile but fail when they run: `ZQUIT` in a procedure block with private
    /// variables raises `<COMMAND>`, and `$ZTRAP` among several `Set` targets raises
    /// `<UNIMPLEMENTED>`. Use a form IRIS accepts there.
    ///
    /// ```objectscript
    /// Class Demo.NotAllowedIn
    /// {
    ///
    /// ClassMethod Parse(text As %String) As %Integer
    /// {
    ///     Try {
    ///         Set $ZTrap = "Fail" //! A4304
    ///         Return +text
    ///     } Catch ex {
    ///         Return -1
    ///     }
    /// Fail
    ///     Return 0
    /// }
    ///
    /// }
    /// ```
    #[code = "A4304"]
    #[severity = Error]
    #[message = "{what} is not allowed in {context} (IRIS: {iris})"]
    NotAllowedIn {
        what: String,
        context: &'static str,
        iris: &'static str,
    },
    /// The argument of `ZQUIT` is a literal below 1, such as `0` or a negative, or a non-number.
    /// `ZQUIT n` removes `n` stack levels, and `n` must be an integer of 1 or more. IRIS compiles
    /// the command, but such an argument acts as a bare `ZQUIT` and clears the whole stack. Write
    /// the integer meant, or a bare `ZQUIT` to clear the stack on purpose.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.ZQuitArgument
    /// Main
    ///     Set $ZTrap = "Fail"
    ///     Do Work
    ///     Write "done", !
    ///     Quit
    /// Work
    ///     Set value = ^Demo.ZQuitArgument("missing")
    ///     Write value, !
    ///     Quit
    /// Fail
    ///     Write "failed: ", $ZError, !
    ///     ZQuit 0 //! A6613
    ///     Quit
    /// ```
    #[code = "A6613"]
    #[severity = Warning]
    #[message = "ZQUIT takes an integer of 1 or more; {value} acts as a bare ZQUIT and clears the whole stack"]
    ZQuitArgument { value: String },
    /// An error is raised on purpose inside the handler the trap still names, or inside the
    /// `$ETRAP` code itself. It comes from `ZTrap`, a `Throw` outside a `Try`, or `$ECODE` set to a
    /// non-empty value. IRIS compiles it. With `$ZTRAP`, the new error re-enters the handler, and
    /// so on without end. With `$ETRAP`, it goes up to the caller, and each frame on the way that
    /// holds the same `$ETRAP` runs the handler once more. Clear `$ZTRAP` first (`Set $ZTrap = ""`)
    /// so the error goes to the caller.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.TrapReenters
    /// Main
    ///     Set $ZTrap = "Fail"
    ///     Set rate = ^Demo.TrapReenters("rate")
    ///     Write rate, !
    ///     Quit
    /// Fail
    ///     Write "no rate: ", $ZError, !
    ///     ZTrap "RATE" //! A4344
    /// ```
    #[code = "A4344"]
    #[severity = Warning]
    #[message = "An error here re-enters the handler {var} still names"]
    TrapReenters { var: &'static str },
    /// The `$ETRAP` code is not a single `Goto Label`, or the value given to `$ZTRAP`, `$ETRAP`,
    /// `$ECODE` or `ZQUIT` is not a literal. ascot takes the value on trust and does not check what
    /// happens when an error comes. IRIS compiles it, and compiles `$ETRAP` code only when an error
    /// runs it, so a mistake in that code is found only then. Nothing needs changing for IRIS. A
    /// literal label or a `Try` block would let ascot check the handling.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.NotChecked
    /// Main
    ///     Set $ETrap = "Do Report Quit" //! A3913
    ///     Set rate = ^Demo.NotChecked("rate")
    ///     Write rate, !
    ///     Quit
    /// Report
    ///     Write "no rate: ", $ZError, !
    ///     Quit
    /// ```
    #[code = "A3913"]
    #[severity = Information]
    #[message = "{what} is beyond what ascot checks"]
    NotChecked { what: &'static str },
    /// A `Set`, `Merge`, `Read`, `Kill`, `ZKill` or `New` command, or an argument passed by
    /// reference, names its target with `@`, so the variable it changes is chosen at run time.
    /// ascot cannot tell which variable that is. From here it no longer knows what any variable
    /// holds, and after `Kill`, `ZKill` or `New` it takes every public variable as possibly
    /// undefined. IRIS compiles and runs the code like any other. Nothing needs changing for
    /// IRIS. To keep what ascot knows, name the variable itself, or keep the values in one array
    /// under a subscript, as in `Set totals(name) = 1`.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.IndirectTarget
    /// Main(name)
    ///     Set total = 0
    ///     Set @name = 1 //! A7914
    ///     Write total, !
    ///     Quit
    /// ```
    #[code = "A7914"]
    #[severity = Information]
    #[message = "The target is chosen at run time, so what is known of every variable is forgotten from here"]
    IndirectTarget,
    /// `ZQUIT` stands in a procedure block that has no private variables. IRIS compiles it and lets
    /// it unwind. The same block with any private variable, whether a formal argument or a local,
    /// also compiles, but its `ZQUIT` raises `<COMMAND>` when it runs. The code works as it stands,
    /// until a variable is added to the block.
    ///
    /// ```objectscript compiles
    /// Class Demo.ZQuitWithoutPrivates
    /// {
    ///
    /// ClassMethod Unwind()
    /// {
    ///     Write "unwinding", !
    ///     ZQuit 1 //! A5780
    /// }
    ///
    /// }
    /// ```
    #[code = "A5780"]
    #[severity = Hint]
    #[message = "ZQUIT unwinds here only because this procedure block has no private variables; with any, it fails with <COMMAND>"]
    ZQuitWithoutPrivates,
    /// A `$ETRAP` is set to a single `Goto Label`. IRIS compiles it and sends an error to `Label`,
    /// as `$ZTRAP` does, but the two differ in where the label runs. `$ZTRAP` unwinds to this
    /// frame, and the label's `Quit` returns normally. `$ETRAP` runs the label in the frame where
    /// the error happened, and its `Quit` passes the error on unless the label clears `$ECODE`.
    /// Keep `$ETRAP` to cover the frames this one calls, or use `$ZTRAP` for this frame alone.
    ///
    /// ```objectscript compiles
    /// ROUTINE Demo.ETrapGoto
    /// Main
    ///     Set $ETrap = "Goto Fail" //! A1765
    ///     Set rate = ^Demo.ETrapGoto("rate")
    ///     Write rate, !
    ///     Quit
    /// Fail
    ///     Write "no rate: ", $ZError, !
    ///     Quit
    /// ```
    #[code = "A1765"]
    #[severity = Hint]
    #[message = "A $ETRAP that only jumps to a label is what `Set $ZTrap = \"{label}\"` does; $ZTRAP is scoped to this frame, where $ETRAP is inherited by callees"]
    ETrapGoto { label: String },
}

// The conditional parts of messages, each rendering nothing or a fragment of its kind's message.

/// "; did you mean: …?", or nothing without suggestions.
impl TypeErrorKind {
    pub(crate) fn at(self, range: Range) -> TypeError {
        TypeError::new(self, range, vec![])
    }
}

#[derive(Debug)]
pub struct Suggestions(pub Vec<String>);

impl std::fmt::Display for Suggestions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            Ok(())
        } else {
            write!(f, "; did you mean: {}?", self.0.join(", "))
        }
    }
}

// A `Display` over an `Option` newtype: the format of its value, or the text for `None`.
macro_rules! option_fragment {
    ($($t:ident => $some:literal, $none:literal;)*) => {$(
        impl std::fmt::Display for $t {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match &self.0 {
                    Some(value) => write!(f, $some, value),
                    None => f.write_str($none),
                }
            }
        }
    )*};
}

option_fragment! {
    Replacement => "; use {} instead", ", deprecated with no replacement";
    DynamicGet => " (or, if it's a dynamic property, %Get(\"{}\"))", "";
    InRoutine => "routine '{}'", "this routine";
    Declared => "declared as '{}'", "undeclared";
    Detail => ": {}", "";
    Expansion => " (`{}`)", "";
}

/// What replaces a legacy `$ZUTIL` function, if anything.
#[derive(Debug)]
pub struct Replacement(pub Option<String>);

/// What a failed IRIS lookup was for.
#[derive(Debug)]
pub struct IrisLookup {
    pub kind: crate::DocKind,
    pub name: String,
}

impl std::fmt::Display for IrisLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.kind {
            crate::DocKind::Cls => "class",
            crate::DocKind::Inc => "include file",
            crate::DocKind::Rtn => "routine",
        };
        write!(f, "{kind} '{}'", self.name)
    }
}

/// `%Get`'s suggestion for a member, if the class has dynamic properties.
#[derive(Debug)]
pub struct DynamicGet(pub Option<String>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mode(pub Option<RefMode>);

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            None => "a by-value",
            Some(RefMode::Output) => "an Output",
            Some(RefMode::ByRef) => "a ByRef",
        })
    }
}

/// "a superclass of ", for a member found missing on a superclass.
#[derive(Debug)]
pub struct SuperclassOf(pub bool);

/// A class in a hierarchy that can't be read: its workspace file doesn't parse, or nothing holds it.
#[derive(Debug)]
pub enum UnseenClass {
    Unparsed(String),
    Missing(String),
}

impl std::fmt::Display for UnseenClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unparsed(cls) => write!(f, "{cls}, whose file in the workspace doesn't parse"),
            Self::Missing(cls) => {
                write!(
                    f,
                    "{cls}, which is not in the workspace or on the IRIS instance"
                )
            }
        }
    }
}

/// "routine '…'", or "this routine" for a label looked up locally.
#[derive(Debug)]
pub struct InRoutine(pub Option<String>);

/// What to say after an unrecognized type parameter.
#[derive(Debug)]
pub enum TypeParamHint {
    // The name is a property keyword, misplaced in the type's parameters.
    PropertyKeyword(String),
    Suggestions(Suggestions),
}

impl std::fmt::Display for TypeParamHint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TypeParamHint::PropertyKeyword(name) => write!(
                f,
                " -- '{name}' is a property keyword, so it belongs in the `[ ... ]` list, not the type's own `( ... )` parameters"
            ),
            TypeParamHint::Suggestions(suggestions) => suggestions.fmt(f),
        }
    }
}

/// How an override departs from the method it overrides (A1841, A3604).
#[derive(Debug)]
pub enum OverrideDifference {
    Count {
        has: usize,
        declares: usize,
    },
    Mode {
        arg: String,
        has: Option<RefMode>,
        declares: Option<RefMode>,
    },
    Narrower {
        arg: String,
        has: Ty,
        declares: Ty,
    },
    Wider {
        arg: String,
        has: Ty,
        declares: Ty,
    },
    Return {
        has: Option<Ty>,
        declares: Ty,
        masked: bool,
    },
}

fn mode_words(mode: Option<RefMode>) -> &'static str {
    match mode {
        None => "by value",
        Some(RefMode::ByRef) => "ByRef",
        Some(RefMode::Output) => "Output",
    }
}

fn counted(n: usize, noun: &str) -> String {
    match n {
        0 => format!("no {noun}s"),
        1 => format!("1 {noun}"),
        n => format!("{n} {noun}s"),
    }
}

impl std::fmt::Display for OverrideDifference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Count { has, declares } => write!(
                f,
                "with {} where it declares {}",
                counted(*has, "formal argument"),
                counted(*declares, "formal argument")
            ),
            Self::Mode { arg, has, declares } => write!(
                f,
                "with formal argument '{arg}' {} where it declares {}",
                mode_words(*has),
                mode_words(*declares)
            ),
            Self::Narrower { arg, has, declares } => write!(
                f,
                "takes formal argument '{arg}' As {has}, a subclass of the {declares} it declares, which a caller holding the superclass may pass"
            ),
            Self::Wider { arg, has, declares } => write!(
                f,
                "takes formal argument '{arg}' As {has}, neither the {declares} it declares nor a subclass, which IRIS refuses (ERROR #5478)"
            ),
            Self::Return {
                has,
                declares,
                masked,
            } => {
                match has {
                    Some(has) => write!(
                        f,
                        "returns {has}, neither the {declares} it declares nor a subclass"
                    )?,
                    None => write!(f, "returns nothing where it declares {declares}")?,
                }
                let refused = ", which IRIS refuses (ERROR #5478)";
                f.write_str(if *masked { "" } else { refused })
            }
        }
    }
}

/// "declared as '…'", or "undeclared".
#[derive(Debug)]
pub struct Declared(pub Option<Ty>);

/// ": …", the source text an undefined value came from, if known.
#[derive(Debug)]
pub struct Detail(pub Option<String>);

/// "no arguments", "1 argument", "2 arguments".
#[derive(Debug)]
pub struct ArgCount(pub usize);

/// "1 argument", "at most 1 argument", "1 or 2 arguments", "2 to 4 arguments", "at least 1 argument".
#[derive(Debug)]
pub struct Arity(pub usize, pub Option<usize>);

impl std::fmt::Display for Arity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Arity(min, Some(max)) if min == max => ArgCount(min).fmt(f),
            Arity(0, Some(max)) => write!(f, "at most {}", ArgCount(max)),
            Arity(min, Some(max)) if max == min + 1 => write!(f, "{min} or {max} arguments"),
            Arity(min, Some(max)) => write!(f, "{min} to {max} arguments"),
            Arity(min, None) => write!(f, "at least {}", ArgCount(min)),
        }
    }
}

impl std::fmt::Display for ArgCount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&counted(self.0, "argument"))
    }
}

// How a statement reaches a stored procedure: `CALL`, as a function in an expression, or as a
// table-valued function in `FROM`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlProcedureUse {
    Call,
    Function,
    Table,
}

impl std::fmt::Display for SqlProcedureUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SqlProcedureUse::Call => "procedure",
            SqlProcedureUse::Function => "function",
            SqlProcedureUse::Table => "table-valued function",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SqlMemberKind {
    Method,
    Query,
    Class,
}

impl std::fmt::Display for SqlMemberKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SqlMemberKind::Method => "method",
            SqlMemberKind::Query => "class query",
            SqlMemberKind::Class => "class",
        })
    }
}

/// Whether a brace style wants a line break at a spot (`true`) or none (`false`).
#[derive(Debug)]
pub struct Break(pub bool);

/// The `space-after-comma` style: one space after and none before, or none on either side.
#[derive(Debug)]
pub struct CommaSpace(pub bool);

// `Display` for a `bool` fragment: the first text when `true`, the second when `false`.
macro_rules! bool_fragment {
    ($($t:ident => $yes:literal, $no:literal;)*) => {$(
        impl std::fmt::Display for $t {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(if self.0 { $yes } else { $no })
            }
        }
    )*};
}

bool_fragment! {
    SuperclassOf => "a superclass of ", "";
    Break => "a line break", "no line break";
    CommaSpace => "one space after it and none before", "no space on either side";
}

/// What an `#if` condition's macros expanded to, when that differs from what was written.
#[derive(Debug)]
pub struct Expansion(pub Option<String>);

/// Where a syntax error sits, after "Syntax error": the document's own parse (A1727) or a method
/// body's (A8073).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxScope {
    ClassDefinition,
    Routine,
    IncludeFile,
    MethodBody,
    ArgumentDefault,
}

impl std::fmt::Display for SyntaxScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SyntaxScope::ClassDefinition => "in the class definition",
            SyntaxScope::Routine => "in the routine",
            SyntaxScope::IncludeFile => "in the include file",
            SyntaxScope::MethodBody => "in the method body",
            SyntaxScope::ArgumentDefault => "in an argument default",
        })
    }
}

impl TypeError {
    // A syntax error in one line: the grammar's own words where it has some (an unknown command, a
    // function given the wrong arguments, a value that fails a check), else what could come next.
    fn syntax_error_text(error: &tygr::Error, src: &str) -> String {
        // A function's arguments (`cos::fun_args!`) are a rule named after it, which words the whole
        // message; when several of its forms fail at the same spot, the first form's stands for all.
        let mut named = std::collections::HashSet::new();
        let mut friendly: Vec<String> = error
            .traces()
            .iter()
            .filter_map(|trace| {
                // The rule a conversion failed in: a function's arguments are a rule named after it.
                let rule = trace.context.last().map_or("", |frame| frame.node);
                match &trace.expectation {
                    tygr::Expectation::Convertible { error, .. } if rule.starts_with('$') => {
                        named.insert(rule).then(|| format!("{rule} {error}"))
                    }
                    tygr::Expectation::Convertible { error, .. } if error.starts_with('$') => {
                        Some(error.to_string())
                    }
                    tygr::Expectation::Convertible { range, error, .. } => {
                        Some(format!("`{}` must {error}", &src[range.clone()]))
                    }
                    tygr::Expectation::Rejected {
                        range, requirement, ..
                    } => Some(format!("`{}` must {requirement}", &src[range.clone()])),
                    _ => None,
                }
            })
            .collect();
        let mut seen = std::collections::HashSet::new();
        friendly.retain(|message| seen.insert(message.clone()));
        if !friendly.is_empty() {
            return friendly.join("; ");
        }
        let pos = error.pos();
        let mut expected: Vec<String> = error
            .traces()
            .iter()
            .filter_map(|trace| match trace.context.last() {
                Some(frame) if frame.pos == pos => Some(rule_in_words(frame.node)),
                _ => match &trace.expectation {
                    tygr::Expectation::Token { text, .. } => Some(token_in_words(text)),
                    tygr::Expectation::CharClass(class) => Some(class_in_words(class)),
                    tygr::Expectation::Rejected { node, .. } => Some(rule_in_words(node)),
                    tygr::Expectation::Convertible { into, .. } => Some(rule_in_words(into)),
                    _ => None,
                },
            })
            .collect();
        // The broad before the narrow: "a variable" says more than the ten tokens that may
        // start one, and an expression or a command more than a particular variable.
        let rank = |what: &str| match what {
            "an expression" => 0,
            "a command" => 1,
            "a variable" => 2,
            "a number" | "a global" | "a comment" => 3,
            w if w.starts_with('`') => 5,
            _ => 4,
        };
        expected.sort_by_key(|what| (rank(what), what.clone()));
        expected.dedup();
        match expected.len() {
            0 => "unexpected text".into(),
            1 => format!("expected {}", expected[0]),
            n if n <= 10 => format!(
                "expected {} or {}",
                expected[..n - 1].join(", "),
                expected[n - 1]
            ),
            n => format!("expected {} or {} more", expected[..9].join(", "), n - 9),
        }
    }
}

// A grammar rule's name as the message says it: `GenericExpr` is "an expression", every
// `*Command` "a command", `CacheDirectCallback` "a cache direct callback".
fn rule_in_words(name: &str) -> String {
    let words = match name {
        "Variable" | "LocalVariable" => "variable".to_string(),
        "GlobalRef" => "global".to_string(),
        "Number" | "Digits" => "number".to_string(),
        "LineComment" | "RangeComment" => "comment".to_string(),
        "FunctionCall" => "function".to_string(),
        "MemberRef" => "member".to_string(),
        n if n.ends_with("Expr") => "expression".to_string(),
        n if n.ends_with("Command") => "command".to_string(),
        n => {
            let mut words = String::new();
            let mut prev = ' ';
            for c in n.chars() {
                if c.is_uppercase() && prev.is_lowercase() {
                    words.push(' ');
                }
                words.extend(c.to_lowercase());
                prev = c;
            }
            words
        }
    };
    let article = if words.starts_with(['a', 'e', 'i', 'o']) || words.starts_with("un") {
        "an"
    } else {
        "a"
    };
    format!("{article} {words}")
}

// How a character class reads in a message.
fn class_in_words(class: &str) -> String {
    match class {
        "whitespace" | "space" | "not line breaking whitespace" => "a space".into(),
        "digit" | "numeric" => "a digit".into(),
        "alphabetic" => "a letter".into(),
        "letter or number" => "a letter or digit".into(),
        "letter or percent sign" => "a letter or %".into(),
        "any" => "any character".into(),
        _ => format!("a {class} character"),
    }
}

// A literal the parser wanted, in backticks, whitespace by name.
fn token_in_words(token: &str) -> String {
    match token {
        "\n" => "a line break".into(),
        "\r\n" => "a line break".into(),
        " " => "a space".into(),
        "\t" => "a tab".into(),
        _ => format!("`{token}`"),
    }
}

#[derive(Debug)]
pub struct TypeError {
    pub kind: TypeErrorKind,
    pub range: Range,
    pub related_information: Vec<DiagnosticRelatedInformation>,
}

impl TypeError {
    fn new(
        kind: TypeErrorKind,
        range: Range,
        related_information: Vec<DiagnosticRelatedInformation>,
    ) -> Self {
        Self {
            kind,
            range,
            related_information,
        }
    }

    pub(crate) fn duplicate_class_name(range: Range, name: String, other: Location) -> Self {
        Self::new(
            TypeErrorKind::DuplicateClassName {
                name,
                other_uri: other.uri.clone(),
            },
            range,
            related(other, "Also declared here"),
        )
    }

    pub fn syntax_error(range: Range, err: &tygr::Error, src: &str, scope: SyntaxScope) -> Self {
        let detail = Self::syntax_error_text(err, src);
        let kind = match scope {
            SyntaxScope::MethodBody | SyntaxScope::ArgumentDefault => {
                TypeErrorKind::InvalidSyntax { scope, detail }
            }
            _ => TypeErrorKind::DocumentSyntaxError { scope, detail },
        };
        kind.at(range)
    }

    pub fn mismatch_argument_mode(
        name: String,
        wanted: Option<RefMode>,
        actual: Option<RefMode>,
        range: Range,
        declared_at: Option<Location>,
    ) -> Self {
        // The call works as written (the caller's `.` decides); the annotation is what lets the
        // checker follow the variable, so ask for it without sending anyone after the `.`.
        let message = if wanted.is_none() && actual == Some(RefMode::ByRef) {
            format!(
                "Parameter declared here. If the `.` in the call is intended, add `&{name}` for a \
                 label or `ByRef`/`Output` for a method."
            )
        } else {
            "Parameter declared here.".to_string()
        };
        Self::new(
            TypeErrorKind::MismatchArgumentAndArgumentMode {
                name,
                wanted: Mode(wanted),
                actual: Mode(actual),
            },
            range,
            declared_at
                .map(|location| related(location, &message))
                .unwrap_or_default(),
        )
    }

    pub fn by_value_to_by_ref(name: String, range: Range, declared_at: Option<Location>) -> Self {
        Self::new(
            TypeErrorKind::ByValueToByRef { name },
            range,
            declared_at
                .map(|location| related(location, "Parameter declared here."))
                .unwrap_or_default(),
        )
    }

    pub fn duplicated_member_name(range: Range, name: String, previous: Location) -> Self {
        Self::new(
            TypeErrorKind::DuplicatedMemberName { name },
            range,
            related(previous, "Previous definition"),
        )
    }

    // `report` on a keyword list in the document `uri`.
    pub(crate) fn keyword_report(report: keywords::Report, uri: &str) -> Self {
        let because = (report.because.into_iter())
            .flat_map(|(at, what)| related(Location::new(uri.to_string(), at), what));
        Self::new(report.kind, report.at, because.collect())
    }

    pub fn method_named_like_included_label(
        range: Range,
        name: String,
        include: String,
        label: Option<Location>,
    ) -> Self {
        Self::new(
            TypeErrorKind::MethodNamedLikeIncludedLabel { name, include },
            range,
            label
                .map(|location| related(location, "Label declared here"))
                .unwrap_or_default(),
        )
    }

    pub(crate) fn sql_procedure_name_duplicated(
        range: Range,
        name: String,
        kind: SqlMemberKind,
        other: String,
        projected: Option<Location>,
    ) -> Self {
        Self::new(
            TypeErrorKind::SqlProcedureNameDuplicated { name, kind, other },
            range,
            projected
                .map(|location| related(location, "Taken here"))
                .unwrap_or_default(),
        )
    }

    pub fn redeclare_variable(name: String, range: Range, previous: Location) -> Self {
        Self::new(
            TypeErrorKind::RedeclareVariable { name },
            range,
            related(previous, "Previous declaration"),
        )
    }

    pub fn redundant_new(name: String, range: Range, previous: Location) -> Self {
        Self::new(
            TypeErrorKind::RedundantNew { name },
            range,
            related(previous, "Previous NEW"),
        )
    }

    pub fn unrecognized_type_param(
        name: String,
        class: String,
        is_property_keyword: bool,
        suggestions: Vec<String>,
        range: Range,
    ) -> Self {
        TypeErrorKind::UnrecognizedTypeParam {
            hint: if is_property_keyword {
                TypeParamHint::PropertyKeyword(name.clone())
            } else {
                TypeParamHint::Suggestions(Suggestions(suggestions))
            },
            name,
            class,
        }
        .at(range)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_distinct_and_well_formed() {
        let codes = TypeErrorKind::CODES;
        let distinct: std::collections::HashSet<_> = codes.iter().collect();
        assert_eq!(distinct.len(), codes.len(), "a code is used twice");
        for code in codes {
            // `S` is a style rule, `A` everything else.
            let digits = code.strip_prefix(['A', 'S']).expect(code);
            assert!(
                digits.len() == 4 && digits.bytes().all(|b| b.is_ascii_digit()),
                "{code}"
            );
        }
    }
}
