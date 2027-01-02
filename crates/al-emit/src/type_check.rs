//! Type, control flow and declaration checks of procedure and trigger bodies.
//!
//! The checks read the syntax tree and report what Microsoft's compiler is
//! known to refuse, under its own codes: `AL0118`, `AL0121`, `AL0122`,
//! `AL0123`, `AL0126`, `AL0130`, `AL0133`, `AL0134`, `AL0135`, `AL0137`,
//! `AL0139`, `AL0155`, `AL0173`, `AL0185`, `AL0196` and `AL0873`. `binding` reports undeclared
//! names and members, and both share its [`BindingSymbols`].
//!
//! Every answer is one of three. A fact the declarations prove is an error.
//! Advice on valid code is a warning. A name that a package not loaded could
//! declare is an `ALN2005` information. An expression whose type is not known
//! here has no type, and nothing is reported for it.
//!
//! Standard routes checked: `al_syntax`'s `TypeResolver` gives a variable's
//! type keyword without array dimensions, text length or the rule that a source
//! table's fields hide globals, so the declarations are read through
//! [`TypeShape`] here. No crate holds AL's implicit conversions: the
//! interpreter converts values when they are assigned and does not refuse a
//! type. [`accepts`] is the table `alc` 18.1 gave for each pair of types.

use al_syntax::IdentifierText;
use std::collections::{HashMap, HashSet};

use al_symbols::model::ObjectKind;
use al_syntax::{language_data, node_text_clean, SourceLines};
use al_types::app_json::AppJson;
use tree_sitter::{Node, Tree};

use crate::binding::{
    contains_kind, diagnostic_at, has_property, is_declaration, is_record_method_argument,
    source_table, BindingSymbols, GLOBAL_FUNCTIONS, SYSTEM_FIELDS,
};
use crate::symbol_reference::{type_keyword_kind, version_key};
use crate::type_text::{ConversionContext, TypeShape, TypeSubject};
use crate::{EmitObject, ExternalSymbols, VerificationDiagnostic, VerificationSeverity};

/// The runtime that has the `continue` statement.
const CONTINUE_RUNTIME: u32 = 15;

/// Packages the `application` and `platform` versions of `app.json` stand for.
const APPLICATION_PACKAGES: &[(&str, &str)] = &[
    ("c1335042-3002-4257-bf8a-75c898ccb1b8", "Application"),
    ("437dbf0e-84ff-417a-965d-ed2bb9650972", "Base Application"),
    ("63ca2fa4-4f03-4f2b-a480-172fef340d3f", "System Application"),
];
const PLATFORM_PACKAGE: (&str, &str) = ("8874ed3a-0643-4247-9ced-7a7002f7135d", "System");

/// What the checks need to know about the project around an object.
pub(crate) struct Project<'a> {
    symbols: &'a BindingSymbols,
    /// Objects of the project and of the loaded packages, names in lower case.
    objects: HashSet<(ObjectKind, String)>,
    /// Packages the manifest asks for that are not loaded at the version it
    /// asks for. An object that is not found may be in one of them.
    missing_packages: Vec<String>,
    /// Tables with an extension in the project, whose procedures can add
    /// overloads to the table's own.
    extended_tables: HashSet<String>,
    /// The `continue` statement exists.
    has_continue: bool,
    record_ref_by_value: bool,
    /// Objects already reported as undecided.
    undecided: HashSet<(ObjectKind, String)>,
    /// Binding messages already reported as undecided.
    undecided_messages: HashSet<String>,
}

impl<'a> Project<'a> {
    pub(crate) fn new(
        app: &AppJson,
        objects: &[EmitObject],
        external: &ExternalSymbols,
        symbols: &'a BindingSymbols,
    ) -> Self {
        let mut names = external.object_kinds.clone();
        names.extend(
            objects
                .iter()
                .map(|object| (object.entry.kind, object.entry.name.identifier_key())),
        );
        let extended_tables = objects
            .iter()
            .filter(|object| object.entry.kind == ObjectKind::TableExtension)
            .filter_map(|object| object.entry.extends.as_deref())
            .filter_map(al_syntax::clean_identifier_text)
            .map(|name| name.identifier_key())
            .collect();
        Self {
            symbols,
            objects: names,
            missing_packages: missing_packages(app, external),
            extended_tables,
            has_continue: version_key(&app.runtime)
                .is_none_or(|version| version[0] >= CONTINUE_RUNTIME),
            // alc 18.1 first accepts Record <-> RecordRef arguments at runtime 16.
            record_ref_by_value: version_key(&app.runtime).is_none_or(|v| v[0] >= 16),
            undecided: HashSet::new(),
            undecided_messages: HashSet::new(),
        }
    }
}

impl Project<'_> {
    /// Turn a binding error into an undecided result when a package the
    /// manifest asks for is not loaded and can declare what was not found: a
    /// field or method of a record, which the package can add with a table
    /// extension, or a name followed by `.` or `::`, which can be an object of
    /// the package. Each message is reported once.
    pub(crate) fn settle_binding(
        &mut self,
        source: &str,
        mut diagnostic: VerificationDiagnostic,
    ) -> Option<VerificationDiagnostic> {
        let settle = match diagnostic.code {
            "AL0132" => true,
            "AL0118" => text_after(source, diagnostic.end_line, diagnostic.end_column)
                .is_some_and(|rest| rest.starts_with('.') || rest.starts_with("::")),
            _ => false,
        };
        if self.missing_packages.is_empty() || !settle {
            return Some(diagnostic);
        }
        diagnostic.message = format!(
            "{} The project's symbols are incomplete. Not loaded at the version app.json asks for: {}",
            diagnostic.message,
            self.missing_packages.join(", ")
        );
        if !self.undecided_messages.insert(diagnostic.message.clone()) {
            return None;
        }
        diagnostic.severity = VerificationSeverity::Info;
        diagnostic.code = "ALN2005";
        Some(diagnostic)
    }
}

/// The rest of a line from a one-based line and UTF-16 column.
fn text_after(source: &str, line: u32, column: u32) -> Option<&str> {
    let text = source.lines().nth(line.checked_sub(1)? as usize)?;
    let mut units = 0;
    for (index, character) in text.char_indices() {
        if units + 1 >= column as usize {
            return Some(&text[index..]);
        }
        units += character.len_utf16();
    }
    Some("")
}

fn missing_packages(app: &AppJson, external: &ExternalSymbols) -> Vec<String> {
    let mut wanted: Vec<(&str, &str, &str)> = app
        .dependencies
        .iter()
        .map(|dependency| {
            (
                dependency.id.as_str(),
                dependency.name.as_str(),
                dependency.version.as_str(),
            )
        })
        .collect();
    if !app.application.is_empty() {
        wanted.extend(
            APPLICATION_PACKAGES
                .iter()
                .map(|(id, name)| (*id, *name, app.application.as_str())),
        );
    }
    if !app.platform.is_empty() {
        wanted.push((PLATFORM_PACKAGE.0, PLATFORM_PACKAGE.1, &app.platform));
    }
    wanted
        .into_iter()
        // The application package and the apps under it do not depend on
        // themselves.
        .filter(|(id, _, _)| !app.id.eq_ignore_ascii_case(id))
        .filter(|(id, _, version)| {
            let Some(loaded) = external.package_versions.get(*id) else {
                return true;
            };
            match (version_key(loaded), version_key(version)) {
                (Some(loaded), Some(version)) => loaded < version,
                _ => true,
            }
        })
        .map(|(_, name, _)| name.to_string())
        .collect()
}

/// The types the checks tell apart. A type that is not here has no `Type`.
#[derive(Debug, Clone, PartialEq)]
enum Type {
    Boolean,
    Integer,
    BigInteger,
    Decimal,
    Byte,
    Char,
    Duration,
    Option,
    Enum(String),
    Text(Option<i32>),
    Code(Option<i32>),
    Label,
    Guid,
    Date,
    Time,
    DateTime,
    DateFormula,
    /// A literal of one character, which is a Text and converts as a Char.
    OneCharacter,
    /// A type whose arguments can require an exact storage type.
    Closed(Box<TypeShape>),
    /// The result of a procedure that returns nothing.
    Nothing,
}

/// Type keywords of [`Type::Closed`].
const CLOSED_TYPES: &[&str] = &[
    "record",
    "codeunit",
    "list",
    "dictionary",
    "jsonobject",
    "jsonarray",
    "jsontoken",
    "jsonvalue",
    "instream",
    "outstream",
    "recordref",
    "fieldref",
    "errorinfo",
];

impl Type {
    /// `None` for an array and for a type the checks do not know.
    fn of(shape: &TypeShape) -> Option<Self> {
        if !shape.dimensions.is_empty() {
            return None;
        }
        let keyword = shape.keyword().to_ascii_lowercase();
        Some(match keyword.as_str() {
            "boolean" => Self::Boolean,
            "integer" => Self::Integer,
            "biginteger" => Self::BigInteger,
            "decimal" => Self::Decimal,
            "byte" => Self::Byte,
            "char" => Self::Char,
            "duration" => Self::Duration,
            "option" => Self::Option,
            "enum" => Self::Enum(shape.to_text()),
            // A length that is not a number is a constant of the source.
            "text" => Self::Text(shape.length()),
            "code" => Self::Code(shape.length()),
            "label" | "textconst" => Self::Label,
            "guid" => Self::Guid,
            "date" => Self::Date,
            "time" => Self::Time,
            "datetime" => Self::DateTime,
            "dateformula" => Self::DateFormula,
            _ if CLOSED_TYPES.contains(&keyword.as_str()) => Self::Closed(Box::new(shape.clone())),
            _ => return None,
        })
    }

    fn name(&self) -> String {
        match self {
            Self::Text(Some(length)) => format!("Text[{length}]"),
            Self::Code(Some(length)) => format!("Code[{length}]"),
            Self::Text(None) => "Text".to_string(),
            Self::Code(None) => "Code".to_string(),
            Self::OneCharacter => "Char".to_string(),
            Self::Enum(name) => name.clone(),
            Self::Closed(shape) => shape.to_text(),
            Self::Nothing => "None".to_string(),
            other => format!("{other:?}"),
        }
    }

    fn is_number(&self) -> bool {
        matches!(
            self,
            Self::Integer
                | Self::BigInteger
                | Self::Decimal
                | Self::Byte
                | Self::Char
                | Self::Duration
        )
    }

    /// Result of a single AL arithmetic operation, checked against alc 18.
    /// Assignment conversions alone cannot tell a date offset from a
    /// difference, or resolve a one-character literal against a Byte.
    fn arithmetic(&self, op: &str, right: &Self) -> Option<Self> {
        use Type::*;
        let number = |t: &Self| t.is_number() || *t == OneCharacter;
        Some(match (self, op, right) {
            (Date, "-", Date) | (Time, "-", Time) => Integer,
            (DateTime, "-", DateTime) => Duration,
            (Date | Time | DateTime, "+" | "-", offset) if number(offset) => self.clone(),
            // Two literals concatenate, but a Char plus a one-character
            // literal adds their codes. Decide at each + in source order.
            (left, "+", right) if left.is_text() && right.is_text() => Text(None),
            (Text(_) | Code(_) | Label, "+", Char) | (Char, "+", Text(_) | Code(_) | Label) => {
                Text(None)
            }
            (left, _, right) if !number(left) || !number(right) => return None,
            // Byte with a literal is ambiguous, even where a Char works.
            (OneCharacter, _, Byte | OneCharacter) | (Byte, _, OneCharacter) => return None,
            (Duration, "div" | "mod", Duration) => BigInteger,
            (_, "/", _) | (Duration | Decimal, _, _) | (_, _, Duration | Decimal) => Decimal,
            (BigInteger, _, _) | (_, _, BigInteger) => BigInteger,
            (Byte, _, Char) | (Char, _, Byte) => Char,
            _ => Integer,
        })
    }

    fn is_text(&self) -> bool {
        matches!(
            self,
            Self::Text(_) | Self::Code(_) | Self::Label | Self::OneCharacter
        )
    }
}

/// Whether a value of type `source` converts to `target` by itself. An
/// argument converts from fewer types than an assignment or `exit`. `None`
/// where the compiler's answer depends on more than the two types.
fn accepts(target: &Type, source: &Type, argument: bool) -> Option<bool> {
    use Type::*;
    let option_like = matches!(source, Option | Enum(_));
    if let (Closed(left), Closed(right)) = (target, source) {
        // alc 18.1 rejects assignments across all distinct CLOSED_TYPES,
        // even Record <-> RecordRef. Calls have separate conversion rules.
        debug_assert!(!argument);
        if !left.keyword().eq_ignore_ascii_case(right.keyword()) {
            return Some(false);
        }
        // Different subjects may still denote the same object.
        return left.same_storage_type(right).filter(|same| *same);
    }
    Some(match target {
        Label | OneCharacter | Nothing => return None,
        Boolean => *source == Boolean,
        Integer | BigInteger => {
            source.is_number() || option_like || (*source == OneCharacter && !argument)
        }
        Decimal | Duration => {
            source.is_number() || *source == Option || (*source == OneCharacter && !argument)
        }
        Byte | Char => source.is_number() || matches!(source, Option | OneCharacter),
        Option => source.is_number() || option_like || (*source == OneCharacter && !argument),
        Enum(_) => matches!(source, Integer | BigInteger) || option_like,
        Text(None) => source.is_text() || matches!(source, Char | Guid),
        // A Guid is too long for most lengths, which is another error.
        Text(Some(_)) | Code(_) if *source == Guid => return None,
        Text(Some(_)) | Code(_) => source.is_text() || *source == Char,
        Guid if *source == OneCharacter => return None,
        Guid => source.is_text() || *source == Guid,
        Date | Time | DateTime | DateFormula | Closed(_) => source == target,
    })
}

/// Whether a variable of type `source` can be passed to a `var` parameter of
/// type `target`. `None` for the types whose answer was not recorded.
fn accepts_by_reference(target: &Type, source: &Type) -> Option<bool> {
    use Type::*;
    let recorded = |ty: &Type| !matches!(ty, Closed(_) | Nothing | OneCharacter);
    if !recorded(target) || !recorded(source) {
        return None;
    }
    Some(match (target, source) {
        (Text(_), Text(_)) | (Code(_), Code(_)) => true,
        (Integer | BigInteger, Integer | BigInteger) => true,
        (Option | Enum(_), Option | Enum(_)) => true,
        _ => target == source,
    })
}

/// The editor and verifier share argument conversions. Assignments use
/// different rules, including for Record and RecordRef.
fn accepts_argument(
    target: &Type,
    source: &Type,
    by_reference: bool,
    record_ref_by_value: bool,
) -> Option<bool> {
    use Type::*;
    match (target, source) {
        (Closed(left), Closed(right)) => {
            if !by_reference
                && matches!(
                    (left.keyword(), right.keyword()),
                    ("Record", "RecordRef") | ("RecordRef", "Record")
                )
            {
                return Some(record_ref_by_value);
            }
            left.same_storage_type(right)
        }
        (Closed(_), _) | (_, Closed(_)) if by_reference => Some(false),
        _ if by_reference => accepts_by_reference(target, source),
        _ => accepts(target, source, true),
    }
}

impl TypeShape {
    // Containers are invariant. An overload key drops text lengths, but
    // alc rejects List of [Text[8]] as an argument of type List of [Text].
    fn same_storage_type(&self, value: &Self) -> Option<bool> {
        if !self.keyword().eq_ignore_ascii_case(value.keyword()) {
            return Some(false);
        }
        if !self.name.eq_ignore_ascii_case(&value.name) {
            let symbolic = |ty: &Self| ty.name.contains('[') && ty.length().is_none();
            return (!symbolic(self) && !symbolic(value)).then_some(false);
        }
        match (&self.subject, &value.subject) {
            (Some(left), Some(right)) => return left.same_object(right),
            (None, None) => {}
            _ => return None,
        }
        if self.arguments.len() != value.arguments.len() {
            return None;
        }
        for (left, right) in self.arguments.iter().zip(&value.arguments) {
            if !left.same_storage_type(right)? {
                return Some(false);
            }
        }
        Some(true)
    }

    /// Apply the same compiler-derived conversions as the native checker.
    /// `None` means the conversion depends on other information, or the
    /// checker does not model these types. A `var` argument must also be
    /// a writable expression, which the caller checks separately.
    pub fn accepts_value(&self, value: &Self, context: ConversionContext) -> Option<bool> {
        let target = Type::of(self)?;
        let source = Type::of(value)?;
        match context {
            ConversionContext::Assignment => accepts(&target, &source, false),
            // Without a manifest, allow conversions available on newer runtimes.
            _ => accepts_argument(
                &target,
                &source,
                context == ConversionContext::VarArgument,
                true,
            ),
        }
    }
}

/// A declared variable, parameter or field of the source.
#[derive(Debug, Clone)]
struct Variable {
    /// `None` when the checks do not know the type.
    ty: Option<Type>,
    dimensions: usize,
    constant: bool,
}

impl Variable {
    fn declared(type_node: Node, src: &[u8]) -> Self {
        let shape = TypeShape::parse(type_node.utf8_text(src).unwrap_or_default());
        let mut element = shape.clone();
        element.dimensions.clear();
        Self {
            ty: Type::of(&element),
            dimensions: shape.dimensions.len(),
            constant: false,
        }
    }

    fn unknown() -> Self {
        Self {
            ty: None,
            dimensions: 0,
            constant: false,
        }
    }

    fn label() -> Self {
        Self {
            ty: Some(Type::Label),
            dimensions: 0,
            constant: true,
        }
    }

    /// The type of the variable used as a whole.
    fn whole(&self) -> Option<Type> {
        (self.dimensions == 0).then(|| self.ty.clone()).flatten()
    }
}

struct Parameter {
    name: String,
    by_reference: bool,
    variable: Variable,
    type_text: String,
}

enum Returns {
    Nothing,
    Value(Option<Type>),
}

struct Signature {
    name: String,
    parameters: Vec<Parameter>,
    returns: Returns,
}

impl Signature {
    fn read(procedure: Node, src: &[u8]) -> Option<Self> {
        let name = node_text_clean(procedure.child_by_field_name("name")?, src)?;
        let mut parameters = Vec::new();
        for parameter in parameters_of(procedure) {
            let type_node = parameter.child_by_field_name("type")?;
            let mut cursor = parameter.walk();
            let by_reference = parameter
                .children(&mut cursor)
                .any(|child| child.kind() == "kw_var");
            parameters.push(Parameter {
                name: node_text_clean(parameter.child_by_field_name("name")?, src)?,
                by_reference,
                variable: Variable::declared(type_node, src),
                type_text: TypeShape::parse(type_node.utf8_text(src).ok()?).to_text(),
            });
        }
        let returns = if is_try_function(procedure, src) {
            Returns::Value(Some(Type::Boolean))
        } else {
            match procedure.child_by_field_name("return_type") {
                Some(ty) => Returns::Value(Variable::declared(ty, src).whole()),
                None => Returns::Nothing,
            }
        };
        Some(Self {
            name,
            parameters,
            returns,
        })
    }

    fn text(&self) -> String {
        let types: Vec<&str> = self
            .parameters
            .iter()
            .map(|parameter| parameter.type_text.as_str())
            .collect();
        format!("'{}({})'", self.name, types.join(", "))
    }
}

enum OverloadError<'a> {
    NoMatch(&'a Signature),
    Ambiguous(&'a Signature, &'a Signature),
}

/// Only decide calls with known, by-value scalar conversions. In particular,
/// two applicable methods alone do not prove a tie (Integer converts to both
/// BigInteger and Decimal, but alc prefers one).
fn overload_error<'a>(
    fitting: &[&'a Signature],
    sources: &[(Type, &[u8])],
    record_ref_by_value: bool,
) -> Option<OverloadError<'a>> {
    let mut viable = Vec::new();
    for &candidate in fitting {
        let mut applicable = true;
        for (parameter, (source, _)) in candidate.parameters.iter().zip(sources) {
            let target = parameter.variable.whole()?;
            if parameter.by_reference
                || matches!(target, Type::Closed(_))
                || matches!(source, Type::Closed(_) | Type::Nothing)
            {
                return None;
            }
            applicable &= accepts_argument(&target, source, false, record_ref_by_value)?;
        }
        if applicable {
            viable.push(candidate);
        }
    }
    match viable.as_slice() {
        // alc reports the conversions against the first same-arity declaration.
        [] => Some(OverloadError::NoMatch(fitting.first()?)),
        [left, right] => {
            // For a tie with reversed numeric parameter types,
            // each method wins one exact match and needs the same conversion.
            let [(a, lhs), (b, rhs)] = sources else {
                return None;
            };
            let first = left.parameters[0].variable.whole()?;
            let second = left.parameters[1].variable.whole()?;
            // Every Integer fits in Decimal, even when the expressions differ.
            // Keep the text guard for other pairs: Narrow(1, 300) selects
            // (Byte, Integer) because 300 does not fit in Byte.
            let widens_to_decimal = matches!(a, Type::Integer)
                && matches!(
                    (&first, &second),
                    (Type::Integer, Type::Decimal) | (Type::Decimal, Type::Integer)
                );
            ((lhs == rhs || widens_to_decimal)
                && a == b
                && a.is_number()
                && first.is_number()
                && second.is_number()
                && first != second
                && (a == &first || a == &second)
                && right.parameters[0].variable.whole()? == second
                && right.parameters[1].variable.whole()? == first)
                .then_some(OverloadError::Ambiguous(left, right))
        }
        _ => None,
    }
}

/// What a bare name outside the locals can stand for.
enum Scope {
    /// The object's own members and nothing else.
    Own,
    /// The object's own members, then the members of this table.
    OwnThenTable(String),
    /// The members of this table, then the object's own.
    TableThenOwn(String),
    /// Declarations the checks do not read. Only locals are known.
    Open,
}

enum Binding<'o> {
    Variable(&'o Variable),
    Procedures(&'o [Signature]),
    /// Nothing in reach declares the name, so a system function can have it.
    Absent,
    Unknown,
}

struct ObjectFacts {
    kind: String,
    name: String,
    globals: HashMap<String, Variable>,
    procedures: HashMap<String, Vec<Signature>>,
    /// Another object can add overloads to the object's procedures.
    open_procedures: bool,
    scope: Scope,
}

impl ObjectFacts {
    fn read(project: &Project, object: Node, src: &[u8]) -> Option<Self> {
        let kind = object
            .child_by_field_name("kind")?
            .utf8_text(src)
            .ok()?
            .to_ascii_lowercase();
        let name = al_syntax::extract_object_name(object, src).unwrap_or_default();
        let table = |name: &str| {
            let key = name.identifier_key();
            project.symbols.table(&key).map(|_| key)
        };
        let scope = match kind.as_str() {
            "codeunit" if !has_property(object, src, "TableNo") => Scope::Own,
            "table" => table(&name).map_or(Scope::Open, Scope::OwnThenTable),
            "tableextension" => al_syntax::object_extends_target(object, src)
                .and_then(|target| table(&target))
                .map_or(Scope::Open, Scope::OwnThenTable),
            "page" => match source_table(object, src) {
                Some(source) => table(&source).map_or(Scope::Open, Scope::TableThenOwn),
                None if has_property(object, src, "SourceTable") => Scope::Open,
                None => Scope::Own,
            },
            _ => Scope::Open,
        };
        let mut facts = Self {
            open_procedures: kind == "tableextension"
                || project.extended_tables.contains(&name.identifier_key()) && kind == "table",
            kind,
            name,
            globals: HashMap::new(),
            procedures: HashMap::new(),
            scope,
        };
        let body = object.child_by_field_name("body")?;
        let mut cursor = body.walk();
        for child in body.children(&mut cursor) {
            match child.kind() {
                "object_var_section" => {
                    for (name, variable) in variables(child, src) {
                        if let Some(text) = node_text_clean(name, src) {
                            facts.globals.insert(text.identifier_key(), variable);
                        }
                    }
                }
                "procedure_declaration" | "event_procedure_declaration" => {
                    let Some(signature) = Signature::read(child, src) else {
                        facts.open_procedures = true;
                        continue;
                    };
                    facts
                        .procedures
                        .entry(signature.name.identifier_key())
                        .or_default()
                        .push(signature);
                }
                _ => {}
            }
        }
        Some(facts)
    }

    fn own(&self, key: &str) -> Option<Binding<'_>> {
        if let Some(variable) = self.globals.get(key) {
            return Some(Binding::Variable(variable));
        }
        let procedures = self.procedures.get(key)?;
        // `Run` is the codeunit's own method and, in a page, the page's.
        Some(if self.open_procedures || key == "run" {
            Binding::Unknown
        } else {
            Binding::Procedures(procedures)
        })
    }

    fn lookup(&self, symbols: &BindingSymbols, key: &str) -> Binding<'_> {
        let in_table = |table: &str| {
            symbols.table(table).is_none_or(|facts| {
                facts.has_field(key)
                    || facts.has_member(key)
                    || SYSTEM_FIELDS.contains(&key)
                    || language_data::is_record_method(key)
            })
        };
        match &self.scope {
            Scope::Open => Binding::Unknown,
            Scope::Own => self.own(key).unwrap_or(Binding::Absent),
            Scope::TableThenOwn(table) if in_table(table) => Binding::Unknown,
            Scope::TableThenOwn(_) => self.own(key).unwrap_or(Binding::Absent),
            Scope::OwnThenTable(table) => match self.own(key) {
                Some(Binding::Variable(variable)) => Binding::Variable(variable),
                // A table's own procedure and a Record method of the same
                // name are overloads.
                Some(_) if language_data::is_record_method(key) => Binding::Unknown,
                Some(own) => own,
                None if in_table(table) => Binding::Unknown,
                None => Binding::Absent,
            },
        }
    }
}

fn is_procedure(kind: &str) -> bool {
    matches!(
        kind,
        "procedure_declaration" | "event_procedure_declaration" | "trigger_declaration"
    )
}

fn parameters_of(procedure: Node) -> Vec<Node> {
    let mut found = Vec::new();
    if let Some(list) = procedure.child_by_field_name("parameters") {
        let mut cursor = list.walk();
        found.extend(
            list.children(&mut cursor)
                .filter(|child| child.kind() == "parameter"),
        );
    }
    found
}

fn is_try_function(procedure: Node, src: &[u8]) -> bool {
    let mut cursor = procedure.walk();
    let found = procedure.children(&mut cursor).any(|child| {
        child.kind() == "attribute"
            && child
                .child_by_field_name("name")
                .and_then(|name| name.utf8_text(src).ok())
                .is_some_and(|name| name.eq_ignore_ascii_case("TryFunction"))
    });
    found
}

/// The name nodes a `var` section declares, in source order.
fn variables<'t>(section: Node<'t>, src: &[u8]) -> Vec<(Node<'t>, Variable)> {
    let mut found: Vec<(Node, Variable)> = Vec::new();
    let mut stack = vec![section];
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        let names: Vec<Node> = node.children_by_field_name("name", &mut cursor).collect();
        if !names.is_empty() && is_declaration(node.kind()) {
            let variable = match node.child_by_field_name("type") {
                Some(ty) => Variable::declared(ty, src),
                None if node.kind() == "label_declaration" => Variable::label(),
                None => Variable::unknown(),
            };
            found.extend(names.into_iter().map(|name| (name, variable.clone())));
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    found.sort_by_key(|(name, _)| name.start_byte());
    found
}

/// What a check of one procedure or trigger knows about it.
struct Body {
    locals: HashMap<String, Variable>,
    /// The body has a `with` statement, inside which the fields of a record
    /// hide every other name.
    has_with: bool,
}

/// Check the objects of one parsed source.
pub(crate) fn check_tree(
    project: &mut Project,
    file: &str,
    source: &str,
    tree: &Tree,
    out: &mut Vec<VerificationDiagnostic>,
) {
    let root = tree.root_node();
    // Syntax errors have their own codes, and a repaired tree declares and
    // calls the wrong things.
    if root.has_error() {
        return;
    }
    let src = source.as_bytes();
    let lines = SourceLines::new(src);
    let mut cursor = root.walk();
    for object in root.children(&mut cursor) {
        if object.kind() != "object_declaration" {
            continue;
        }
        let Some(facts) = ObjectFacts::read(project, object, src) else {
            continue;
        };
        Checker {
            project,
            facts: &facts,
            src,
            lines: &lines,
            file,
            out,
        }
        .object(object);
    }
}

struct Checker<'a, 'p, 's> {
    project: &'a mut Project<'p>,
    facts: &'a ObjectFacts,
    src: &'s [u8],
    lines: &'a SourceLines<'s>,
    file: &'a str,
    out: &'a mut Vec<VerificationDiagnostic>,
}

impl<'project> Checker<'_, 'project, '_> {
    fn report(
        &mut self,
        node: Node,
        severity: VerificationSeverity,
        code: &'static str,
        message: String,
    ) {
        self.report_span(node, node, severity, code, message);
    }

    fn report_span(
        &mut self,
        first: Node,
        last: Node,
        severity: VerificationSeverity,
        code: &'static str,
        message: String,
    ) {
        self.out.push(diagnostic_at(
            self.file,
            self.lines,
            first.start_position(),
            last.end_position(),
            severity,
            code,
            message,
        ));
    }

    /// A fact the declarations prove, which the compiler refuses.
    fn proven(&mut self, node: Node, code: &'static str, message: String) {
        self.report(node, VerificationSeverity::Error, code, message);
    }

    fn advise(&mut self, node: Node, code: &'static str, message: String) {
        self.report(node, VerificationSeverity::Warning, code, message);
    }

    fn text(&self, node: Node) -> String {
        node_text_clean(node, self.src).unwrap_or_default()
    }

    fn object(&mut self, object: Node) {
        self.duplicate_globals(object);
        let mut stack = vec![object];
        while let Some(node) = stack.pop() {
            match node.kind() {
                "type_reference" => self.type_name(node),
                kind if is_procedure(kind) => self.procedure(node),
                _ => {}
            }
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
    }

    fn duplicate_globals(&mut self, object: Node) {
        let Some(body) = object.child_by_field_name("body") else {
            return;
        };
        let mut declared: HashSet<String> = self.facts.procedures.keys().cloned().collect();
        let mut cursor = body.walk();
        for section in body.children(&mut cursor) {
            if section.kind() != "object_var_section" {
                continue;
            }
            for (name, _) in variables(section, self.src) {
                let text = self.text(name);
                if !declared.insert(text.identifier_key()) {
                    let message = format!(
                        "A member of type GlobalVariable with name '{text}' is already defined in {} '{}'.",
                        self.facts.kind, self.facts.name
                    );
                    self.proven(name, "AL0155", message);
                }
            }
        }
    }

    /// `A: BogusType`. A type with a subject names its object in the subject.
    fn type_name(&mut self, node: Node) {
        let text = node.utf8_text(self.src).unwrap_or_default();
        let mut shapes = vec![TypeShape::parse(text)];
        while let Some(shape) = shapes.pop() {
            let keyword = shape.keyword();
            if !keyword.is_empty()
                && shape.subject.is_none()
                && language_data::nav_type_kind_name(keyword).is_none()
            {
                let message = format!(
                    "'{keyword}' is not recognized as a valid type. Verify the type name is correct and the required dependencies are referenced."
                );
                self.proven(node, "AL0134", message);
            }
            shapes.extend(shape.arguments);
        }
    }

    /// A local variable of an object that does not exist. The types of
    /// globals, parameters, return values and fields are in the package and
    /// need the object's id, so `verification` refuses those.
    fn local_object(&mut self, declaration: Node) {
        let text = declaration.utf8_text(self.src).unwrap_or_default();
        let mut shapes = vec![TypeShape::parse(text)];
        while let Some(shape) = shapes.pop() {
            let name = shape.subject.as_ref().and_then(TypeSubject::object_name);
            if let (Some(kind), Some(name)) = (type_keyword_kind(shape.keyword()), name) {
                let key = (kind, name.identifier_key());
                if !self.project.objects.contains(&key) {
                    self.missing_object(declaration, key, name);
                }
            }
            shapes.extend(shape.arguments);
        }
    }

    fn missing_object(&mut self, node: Node, key: (ObjectKind, String), name: &str) {
        let kind = match key.0 {
            ObjectKind::Table => "Table".to_string(),
            other => other.to_string(),
        };
        let mut missing = self.project.missing_packages.clone();
        // A system object needs the platform's package, which a manifest
        // without `platform` does not ask for.
        if missing.is_empty() && language_data::system_object_id(name).is_some() {
            missing.push(PLATFORM_PACKAGE.1.to_string());
        }
        if missing.is_empty() {
            self.proven(node, "AL0185", format!("{kind} '{name}' is missing"));
        } else if self.project.undecided.insert(key) {
            let message = format!(
                "{kind} '{name}' was not found, and the project's symbols are incomplete. Not loaded at the version app.json asks for: {}",
                missing.join(", ")
            );
            self.report(node, VerificationSeverity::Info, "ALN2005", message);
        }
    }

    fn procedure(&mut self, procedure: Node) {
        let mut locals: HashMap<String, Variable> = HashMap::new();
        for parameter in parameters_of(procedure) {
            let (Some(name), Some(ty)) = (
                parameter.child_by_field_name("name"),
                parameter.child_by_field_name("type"),
            ) else {
                continue;
            };
            // Two parameters of one name are `verification`'s ALN1106.
            locals.insert(
                self.text(name).identifier_key(),
                Variable::declared(ty, self.src),
            );
        }
        let return_type = procedure.child_by_field_name("return_type");
        let return_name = procedure.child_by_field_name("return_var");
        if let Some(name) = return_name {
            let text = self.text(name);
            let key = text.identifier_key();
            let variable =
                return_type.map_or_else(Variable::unknown, |ty| Variable::declared(ty, self.src));
            if locals.insert(key.clone(), variable).is_some() {
                locals.insert(key, Variable::unknown());
                let message = format!("The return value name '{text}' is already defined.");
                self.proven(name, "AL0123", message);
            }
        }
        let mut body = None;
        let mut cursor = procedure.walk();
        for child in procedure.children(&mut cursor) {
            match child.kind() {
                "var_section" => {
                    for (name, variable) in variables(child, self.src) {
                        let text = self.text(name);
                        let key = text.identifier_key();
                        if locals.insert(key.clone(), variable).is_some() {
                            // Which of the two a use means is not known.
                            locals.insert(key, Variable::unknown());
                            let message = format!("The variable name '{text}' is already defined.");
                            self.proven(name, "AL0121", message);
                        }
                    }
                    let mut stack = vec![child];
                    while let Some(node) = stack.pop() {
                        if node.kind() == "type_reference" {
                            self.local_object(node);
                            continue;
                        }
                        let mut inner = node.walk();
                        stack.extend(node.children(&mut inner));
                    }
                }
                "begin_end_block" => body = Some(child),
                _ => {}
            }
        }
        let Some(block) = body else {
            return;
        };
        let scope = Body {
            locals,
            has_with: contains_kind(block, "with_statement"),
        };
        self.statements(procedure, block, &scope);
    }

    /// Walk a body. A statement inside a loop knows it.
    fn statements(&mut self, procedure: Node, block: Node, body: &Body) {
        let is_trigger = procedure.kind() == "trigger_declaration";
        let is_try = is_try_function(procedure, self.src);
        let return_type = procedure.child_by_field_name("return_type");
        let returned = return_type.and_then(|ty| Variable::declared(ty, self.src).whole());
        let (mut valued, mut bare) = (Vec::new(), Vec::new());
        let mut stack = vec![(block, false)];
        while let Some((node, in_loop)) = stack.pop() {
            let mut inside = in_loop;
            match node.kind() {
                "expression_statement" => self.assignment(node, body),
                "postfix_expression" => self.call(node, body),
                "if_statement" | "empty_if_statement" => self.condition(node, body),
                "unary_expression" => self.negation(node, body),
                "while_statement" | "repeat_statement" => {
                    self.condition(node, body);
                    inside = true;
                }
                "for_statement" => {
                    self.bounds(node, body);
                    inside = true;
                }
                "foreach_statement" => inside = true,
                "break_statement" if !in_loop => self.proven(
                    node,
                    "AL0137",
                    "No enclosing loop out of which to break. The 'break' statement can only be used inside a for, while, or repeat loop.".to_string(),
                ),
                "continue_statement" => self.continue_statement(node, in_loop, body),
                "exit_statement" => match exit_value(node) {
                    None => bare.push(node),
                    Some(value) => {
                        valued.push(node);
                        if return_type.is_some() {
                            if let Some(target) = &returned {
                                self.converts(value, target, body);
                            }
                        } else if !is_trigger && !is_try {
                            let message = format!(
                                "Since '{}' doesn't have a return value, EXIT cannot be called with a value",
                                procedure
                                    .child_by_field_name("name")
                                    .map(|name| self.text(name))
                                    .unwrap_or_default()
                            );
                            self.proven(value, "AL0139", message);
                        }
                    }
                },
                _ => {}
            }
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor).map(|child| (child, inside)));
        }
        if return_type.is_some()
            && !is_trigger
            && procedure.child_by_field_name("return_var").is_none()
        {
            self.advise_on_returns(procedure, block, &valued, &bare);
        }
    }

    /// The compiler accepts a procedure that leaves its return value unset.
    fn advise_on_returns(&mut self, procedure: Node, block: Node, valued: &[Node], bare: &[Node]) {
        let Some(name) = procedure.child_by_field_name("name") else {
            return;
        };
        let text = self.text(name);
        if valued.is_empty() {
            self.advise(
                name,
                "ALN2203",
                format!("procedure '{text}' has a return type but no exit(value) statement"),
            );
        }
        for exit in bare {
            self.advise(
                *exit,
                "ALN2204",
                format!("procedure '{text}' has a return type but this exit has no value"),
            );
        }
        // `if Found then exit(Value);` as the last statement.
        let last = last_statement(block).filter(|statement| {
            statement.kind() == "if_statement"
                && statement.child_by_field_name("alternative").is_none()
        });
        let returns = last
            .and_then(|statement| statement.child_by_field_name("consequence"))
            .and_then(unwrap_statement)
            .is_some_and(|statement| {
                statement.kind() == "exit_statement" && exit_value(statement).is_some()
            });
        if let (Some(last), true) = (last, returns) {
            self.advise(
                last,
                "ALN2210",
                format!(
                    "procedure '{text}' has a conditional exit(value) but no unconditional return"
                ),
            );
        }
    }

    fn continue_statement(&mut self, node: Node, in_loop: bool, body: &Body) {
        // A variable or procedure can have the name.
        if body.has_with
            || body.locals.contains_key("continue")
            || !matches!(
                self.facts.lookup(self.project.symbols, "continue"),
                Binding::Absent
            )
        {
            return;
        }
        if !self.project.has_continue {
            self.proven(
                node,
                "AL0118",
                "The name 'continue' does not exist in the current context.".to_string(),
            );
        } else if !in_loop {
            self.proven(
                node,
                "AL0873",
                "No enclosing loop within which to continue.".to_string(),
            );
        }
    }

    fn condition(&mut self, statement: Node, body: &Body) {
        if let Some(condition) = statement.child_by_field_name("condition") {
            self.converts(condition, &Type::Boolean, body);
        }
    }

    /// `not` of a value that is not a Boolean.
    fn negation(&mut self, unary: Node, body: &Body) {
        let (Some(operator), Some(operand)) = (unary.named_child(0), unary.named_child(1)) else {
            return;
        };
        if operator.kind() != "unary_operator"
            || !operator
                .utf8_text(self.src)
                .is_ok_and(|text| text.eq_ignore_ascii_case("not"))
        {
            return;
        }
        let ty = self.expressions(body).type_of_operand(operand);
        let Some(ty) = ty else {
            return;
        };
        if ty.is_number()
            || ty.is_text()
            || matches!(
                ty,
                Type::Option | Type::Date | Type::Time | Type::DateTime | Type::Closed(_)
            )
        {
            let message = format!(
                "Operator 'not' cannot be applied to an operand of type '{}'",
                ty.name()
            );
            self.proven(unary, "AL0173", message);
        }
    }

    fn bounds(&mut self, statement: Node, body: &Body) {
        if statement
            .child_by_field_name("assign")
            .is_some_and(|assign| self.text(assign) != ":=")
        {
            return;
        }
        let Some(iterator) = statement
            .child_by_field_name("iterator")
            .and_then(|name| node_text_clean(name, self.src))
        else {
            return;
        };
        let Some(target) = self
            .variable(&iterator, body)
            .and_then(|variable| variable.whole())
        else {
            return;
        };
        for field in ["from", "to"] {
            if let Some(bound) = statement.child_by_field_name(field) {
                self.converts(bound, &target, body);
            }
        }
    }

    /// `AL0122` when the expression's type is known and does not convert.
    fn converts(&mut self, expression: Node, target: &Type, body: &Body) {
        self.parts_convert(&expression_parts(expression), target, body);
    }

    fn parts_convert(&mut self, parts: &[Node], target: &Type, body: &Body) {
        let (Some(first), Some(last)) = (parts.first(), parts.last()) else {
            return;
        };
        let source = self.expressions(body).type_of_parts(parts);
        let Some(source) = source else {
            return;
        };
        if accepts(target, &source, false) == Some(false) {
            let message = format!(
                "Cannot implicitly convert type '{}' to '{}'. Use an explicit conversion or change the type.",
                source.name(),
                target.name()
            );
            self.report_span(
                *first,
                *last,
                VerificationSeverity::Error,
                "AL0122",
                message,
            );
        }
    }

    fn assignment(&mut self, statement: Node, body: &Body) {
        let Some(expression) = statement.named_child(0) else {
            return;
        };
        let parts = expression_parts(expression);
        if parts.len() < 3
            || parts[1].kind() != "binary_operator"
            || parts[1].utf8_text(self.src) != Ok(":=")
        {
            return;
        }
        // The target is a variable or an element of one. A field or a member
        // has no type here.
        let Some(postfix) = parts[0]
            .named_child(0)
            .filter(|node| node.kind() == "postfix_expression")
        else {
            return;
        };
        if let Some(target) = self.variable_type(postfix, body) {
            self.parts_convert(&parts[2..], &target, body);
        }
    }

    /// The variable a name stands for, when no other declaration can have it.
    fn variable(&self, name: &str, body: &Body) -> Option<Variable> {
        if body.has_with {
            return None;
        }
        let key = name.identifier_key();
        if let Some(variable) = body.locals.get(&key) {
            return Some(variable.clone());
        }
        match self.facts.lookup(self.project.symbols, &key) {
            Binding::Variable(variable) => Some(variable.clone()),
            _ => None,
        }
    }

    /// The type of `Name` or `Name[Index]`.
    fn variable_type(&self, postfix: Node, body: &Body) -> Option<Type> {
        let variable = self.variable(&self.text(primary_name(postfix)?), body)?;
        let suffix = postfix.named_child(1);
        if postfix.named_child_count() > 2 {
            return None;
        }
        let Some(suffix) = suffix else {
            return variable.whole();
        };
        if suffix.kind() != "index_suffix" {
            return None;
        }
        if variable.dimensions == 0 {
            return matches!(variable.ty, Some(Type::Text(_) | Type::Code(_)))
                .then_some(Type::Char);
        }
        variable.ty
    }

    fn expressions<'a>(
        &'a self,
        body: &'a Body,
    ) -> ExpressionTypes<'a, impl Fn(Node, Node) -> Option<Type> + 'a + use<'a, 'project>> {
        ExpressionTypes {
            src: self.src,
            resolve: move |postfix: Node, name: Node| {
                if !matches!(name.kind(), "name" | "type_keyword") {
                    return None;
                }
                self.type_of_name(postfix, name, body)
            },
        }
    }
}

fn expression_parts(expression: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = expression.walk();
    expression
        .named_children(&mut cursor)
        .filter(|part| part.kind() != "comment")
        .collect()
}

/// The verifier resolves names against its project snapshot. Editor queries
/// work on unsaved syntax and supply their own lookup. Both use the same
/// literal, operator and parenthesis rules.
struct ExpressionTypes<'a, F> {
    src: &'a [u8],
    resolve: F,
}

impl<F: Fn(Node, Node) -> Option<Type>> ExpressionTypes<'_, F> {
    /// The type of `operand (operator operand)*`, the flat form the grammar
    /// gives an expression.
    fn type_of_parts(&self, parts: &[Node]) -> Option<Type> {
        if let [operand] = parts {
            return self.type_of_operand(*operand);
        }
        if parts.len().is_multiple_of(2) {
            return None;
        }
        let mut operators = Vec::new();
        let mut operands = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            if index % 2 == 0 {
                operands.push(*part);
            } else if part.kind() == "binary_operator" {
                operators.push(part.utf8_text(self.src).ok()?.to_ascii_lowercase());
            } else {
                return None;
            }
        }
        let all = |known: &[&str]| operators.iter().all(|o| known.contains(&o.as_str()));
        const RELATIONS: &[&str] = &["=", "<>", "<", ">", "<=", ">=", "in"];
        const LOGIC: &[&str] = &["and", "or", "xor"];
        const ARITHMETIC: &[&str] = &["+", "-", "*", "/", "div", "mod"];
        if operators.iter().any(|o| {
            ![RELATIONS, LOGIC, ARITHMETIC]
                .iter()
                .any(|set| set.contains(&o.as_str()))
        }) {
            return None;
        }
        // A relation binds weakest, so it is the last operation.
        if operators.iter().any(|o| RELATIONS.contains(&o.as_str())) {
            return Some(Type::Boolean);
        }
        let types: Vec<Type> = operands
            .iter()
            .map(|operand| self.type_of_operand(*operand))
            .collect::<Option<_>>()?;
        if all(LOGIC) {
            return types
                .iter()
                .all(|ty| *ty == Type::Boolean)
                .then_some(Type::Boolean);
        }
        if !all(ARITHMETIC) {
            return None;
        }
        // The tree is flat. Finish the factors of each offset before
        // applying it, then add and subtract from left to right. For
        // example, Due + 2 * Days - Due is an Integer.
        let mut values = types.into_iter();
        let mut left = values.next()?;
        let mut rest = operators.iter().map(String::as_str).zip(values).peekable();
        while let Some((op, mut right)) = rest.next() {
            if matches!(op, "+" | "-") {
                while let Some((mul, factor)) = rest.next_if(|(op, _)| !matches!(*op, "+" | "-")) {
                    right = right.arithmetic(mul, &factor)?;
                }
            }
            left = left.arithmetic(op, &right)?;
        }
        Some(left)
    }

    fn type_of(&self, expression: Node) -> Option<Type> {
        self.type_of_parts(&expression_parts(expression))
    }

    fn type_of_operand(&self, mut operand: Node) -> Option<Type> {
        let mut signs = Vec::new();
        while operand.kind() == "unary_expression" {
            let first = operand.named_child(0)?;
            if first.kind() == "unary_operator" {
                signs.push(first.utf8_text(self.src).ok()?.to_ascii_lowercase());
                operand = al_syntax::binding::next_non_comment(first)?;
            } else {
                operand = first;
            }
        }
        if operand.kind() != "postfix_expression" {
            return None;
        }
        let ty = self.type_of_postfix(operand)?;
        signs
            .iter()
            .rev()
            .try_fold(ty, |ty, sign| match sign.as_str() {
                "not" if ty == Type::Boolean => Some(ty),
                "+" | "-" if matches!(ty, Type::Integer | Type::BigInteger | Type::Decimal) => {
                    Some(ty)
                }
                _ => None,
            })
    }

    fn type_of_postfix(&self, postfix: Node) -> Option<Type> {
        let primary = postfix.named_child(0)?;
        let value = primary.named_child(0)?;
        let alone = postfix.named_child_count() == 1;
        match value.kind() {
            "parenthesized_expression" if alone => {
                let inner = value
                    .named_children(&mut value.walk())
                    .find(|n| n.kind() == "expression")?;
                self.type_of(inner)
            }
            "string" if alone => {
                let text = value.utf8_text(self.src).ok()?;
                Some(if al_syntax::is_char_literal(text) {
                    Type::OneCharacter
                } else {
                    Type::Text(None)
                })
            }
            "string" | "parenthesized_expression" if !alone => (self.resolve)(postfix, value),
            "integer" if alone => {
                let text = value.utf8_text(self.src).ok()?;
                Some(if text.parse::<i32>().is_ok() {
                    Type::Integer
                } else {
                    Type::BigInteger
                })
            }
            "decimal" if alone => Some(Type::Decimal),
            "date_literal" if alone => Some(Type::Date),
            "time_literal" if alone => Some(Type::Time),
            "datetime_literal" if alone => Some(Type::DateTime),
            // Time can be a variable or a call with optional parentheses.
            // The resolver also handles static calls such as ErrorInfo.Create().
            "type_keyword" => (self.resolve)(postfix, value),
            // Enum::Status::Ready starts with a keyword, not a name. The
            // caller with access to the workspace resolves its declared type.
            "object_keyword" if !alone && value.utf8_text(self.src).ok()?.is_identifier("Enum") => {
                (self.resolve)(postfix, value)
            }
            "name" => {
                let raw = value.utf8_text(self.src).ok()?;
                if alone && (raw.eq_ignore_ascii_case("true") || raw.eq_ignore_ascii_case("false"))
                {
                    return Some(Type::Boolean);
                }
                (self.resolve)(postfix, value)
            }
            _ => None,
        }
    }
}

impl TypeShape {
    /// Infer a complete argument expression inside an otherwise unfinished
    /// call. The caller resolves a named postfix (variable, field or call)
    /// using the same snapshot as the syntax node. Leave unknowns open.
    pub fn infer_expression(
        expression: Node,
        source: &[u8],
        resolve: impl Fn(Node) -> Option<Self>,
    ) -> Option<Self> {
        if expression.has_error() || expression.kind() != "expression" {
            return None;
        }
        let types = ExpressionTypes {
            src: source,
            resolve: |postfix: Node, _: Node| Type::of(&resolve(postfix)?),
        };
        let ty = types.type_of(expression)?;
        // A one-character literal can be text or Char depending on the
        // parameter. No single declaration type describes its conversions.
        (!matches!(ty, Type::OneCharacter)).then(|| Self::parse(&ty.name()))
    }
}

impl Checker<'_, '_, '_> {
    /// A variable, an element of one, or the result of a call.
    fn type_of_name(&self, postfix: Node, name: Node, body: &Body) -> Option<Type> {
        let key = self.text(name).identifier_key();
        if body.has_with {
            return None;
        }
        let suffix = postfix.named_child(1);
        let is_call = suffix.is_some_and(|suffix| suffix.kind() == "call_suffix");
        // A local named Time wins for a bare reference. Time() still
        // resolves against the object's procedures and then the globals.
        if !is_call && self.variable(&key, body).is_some() {
            return self.variable_type(postfix, body);
        }
        if postfix.named_child_count() > 2 || (suffix.is_some() && !is_call) {
            return None;
        }
        match self.facts.lookup(self.project.symbols, &key) {
            Binding::Procedures([only]) => match &only.returns {
                Returns::Nothing => Some(Type::Nothing),
                Returns::Value(ty) => ty.clone(),
            },
            Binding::Absent => {
                let function = language_data::builtin_function_by_name(&key)?;
                Type::of(&TypeShape::parse(function.return_type.as_deref()?))
            }
            _ => None,
        }
    }

    fn is_assignment_target(&self, postfix: Node) -> bool {
        postfix
            .parent()
            .and_then(|operand| operand.next_named_sibling())
            .is_some_and(|operator| {
                operator.kind() == "binary_operator"
                    && self.text(operator).ends_with('=')
                    && !matches!(self.text(operator).as_str(), "=" | "<=" | ">=" | "<>")
            })
    }

    /// A call of one of the object's own procedures, with or without its
    /// parentheses.
    fn call(&mut self, postfix: Node, body: &Body) {
        let Some(name) = primary_name(postfix) else {
            return;
        };
        if body.has_with
            || is_member_argument(postfix)
            || is_record_method_argument(postfix, self.src)
        {
            return;
        }
        let suffix = postfix.named_child(1);
        let key = self.text(name).identifier_key();
        if let Some(member) = suffix.filter(|s| s.kind() == "member_call_suffix") {
            if let Some(receiver) = self.variable(&key, body) {
                self.codeunit_call(receiver, member, body);
                return;
            }
        }
        if body.locals.contains_key(&key) {
            return;
        }
        let call = suffix.filter(|suffix| suffix.kind() == "call_suffix");
        let facts = self.facts;
        let candidates = match facts.lookup(self.project.symbols, &key) {
            Binding::Procedures(candidates) => candidates,
            Binding::Absent if call.is_some() && self.facts.kind == "page" => {
                // `binding` refuses an unknown name that is called in a
                // codeunit or a table. A page has system methods that no
                // catalogue here lists.
                if !language_data::is_builtin_function(&key)
                    && !GLOBAL_FUNCTIONS.contains(&key.as_str())
                    && !language_data::is_keyword(&key)
                    && key != "run"
                {
                    let text = self.text(name);
                    self.advise(
                        name,
                        "ALN2209",
                        format!(
                            "no procedure, table method or system function '{text}' is known here"
                        ),
                    );
                }
                return;
            }
            _ => return,
        };
        if call.is_none() && suffix.is_some_and(|suffix| suffix.kind() == "scope_suffix") {
            return;
        }
        // `Procedure := Value` passes the value as the one argument.
        if call.is_none() && self.is_assignment_target(postfix) {
            return;
        }
        let arguments = call.map(arguments).unwrap_or_default();
        let fitting: Vec<&Signature> = candidates
            .iter()
            .filter(|candidate| candidate.parameters.len() == arguments.len())
            .collect();
        if let ([only], true) = (candidates, fitting.is_empty()) {
            if let Some(missing) = only.parameters.get(arguments.len()) {
                let message = format!(
                    "There is no argument given that corresponds to the required formal parameter '{}' of {}",
                    missing.name,
                    only.text()
                );
                self.proven(name, "AL0135", message);
                return;
            }
        }
        if fitting.is_empty() {
            let known: Vec<String> = candidates.iter().map(Signature::text).collect();
            let message = format!(
                "No overload for method '{}' takes {} arguments. Candidates: {}",
                self.text(name),
                arguments.len(),
                known.join(", ")
            );
            self.proven(name, "AL0126", message);
            return;
        }
        if let [only] = candidates {
            self.check_arguments(&arguments, only, body);
        } else if !language_data::is_builtin_function(&key)
            && !GLOBAL_FUNCTIONS.contains(&key.as_str())
        {
            let Some(sources) = arguments
                .iter()
                .map(|&arg| {
                    Some((
                        self.expressions(body).type_of(arg)?,
                        &self.src[arg.byte_range()],
                    ))
                })
                .collect::<Option<Vec<_>>>()
            else {
                return;
            };
            match overload_error(&fitting, &sources, self.project.record_ref_by_value) {
                Some(OverloadError::NoMatch(first)) => {
                    self.check_arguments(&arguments, first, body)
                }
                Some(OverloadError::Ambiguous(left, right)) => self.proven(
                    name,
                    "AL0196",
                    format!(
                        "The call is ambiguous between the methods {} and {}.",
                        left.text(),
                        right.text()
                    ),
                ),
                None => {}
            }
        }
    }

    // Only the current codeunit's signatures are available here. A different
    // receiver may have an unrelated method of the same name.
    fn codeunit_call(&mut self, receiver: Variable, member: Node, body: &Body) {
        let Some(Type::Closed(shape)) = receiver.whole() else {
            return;
        };
        let Some(TypeSubject::Name(parts)) = &shape.subject else {
            return;
        };
        if self.facts.kind != "codeunit"
            || shape.keyword() != "Codeunit"
            || !matches!(parts.as_slice(), [name] if name.is_identifier(&self.facts.name))
        {
            return;
        }
        let Some(method) = member.child_by_field_name("member") else {
            return;
        };
        let facts = self.facts;
        if let Some(Binding::Procedures([only])) = facts.own(&self.text(method).identifier_key()) {
            self.check_arguments(&arguments(member), only, body);
        }
    }

    fn check_arguments(&mut self, arguments: &[Node], signature: &Signature, body: &Body) {
        if arguments.len() == signature.parameters.len() {
            for (index, (argument, parameter)) in
                arguments.iter().zip(&signature.parameters).enumerate()
            {
                self.argument(index + 1, *argument, parameter, body);
            }
        }
    }

    fn known_argument_shape(&self, shape: &TypeShape) -> bool {
        if let Some(kind) = type_keyword_kind(shape.keyword()) {
            let Some(name) = shape.subject.as_ref().and_then(TypeSubject::object_name) else {
                return false;
            };
            return self
                .project
                .objects
                .contains(&(kind, name.identifier_key()));
        }
        shape
            .arguments
            .iter()
            .all(|arg| self.known_argument_shape(arg))
    }

    fn argument(&mut self, position: usize, argument: Node, parameter: &Parameter, body: &Body) {
        let Some(target) = parameter.variable.whole() else {
            return;
        };
        let source = self.expressions(body).type_of(argument);
        let refused = |source: &Type, prefix: &str| {
            format!(
                "Argument {position}: cannot convert from '{}' to '{prefix}{}'",
                source.name(),
                target.name()
            )
        };
        if let Some(source) = &source {
            if parameter.by_reference && self.is_text_index(argument, body) {
                return;
            }
            // A missing object may still be supplied by an unloaded package.
            for ty in [&target, source] {
                if let Type::Closed(shape) = ty {
                    if !self.known_argument_shape(shape) {
                        return;
                    }
                }
            }
            if accepts_argument(
                &target,
                source,
                parameter.by_reference,
                self.project.record_ref_by_value,
            ) == Some(false)
            {
                let message = refused(source, if parameter.by_reference { "var " } else { "" });
                self.proven(argument, "AL0133", message);
                return;
            }
        }
        if !parameter.by_reference || matches!(target, Type::Closed(_)) {
            return;
        }
        if self.is_value(argument, body) {
            // Microsoft reports a text value passed by reference as a failed
            // conversion, and any other value as a missing variable.
            if let Some(
                source @ (Type::Text(_) | Type::Code(_) | Type::Label | Type::OneCharacter),
            ) = source
            {
                let message = refused(&source, "var ");
                self.proven(argument, "AL0133", message);
                return;
            }
            self.proven(
                argument,
                "AL0130",
                "A 'var' argument must be an assignable variable (field, variable, or parameter), not a constant or expression.".to_string(),
            );
        }
    }

    fn is_text_index(&self, argument: Node, body: &Body) -> bool {
        single_postfix(argument).is_some_and(|postfix| {
            postfix
                .named_child(1)
                .is_some_and(|suffix| suffix.kind() == "index_suffix")
                && primary_name(postfix)
                    .and_then(|name| self.variable(&self.text(name), body))
                    .is_none_or(|variable| variable.dimensions == 0)
        })
    }

    /// The argument is a constant, the result of an operation or the result
    /// of a call, so it has no storage to pass.
    fn is_value(&self, argument: Node, body: &Body) -> bool {
        let Some(postfix) = single_postfix(argument) else {
            return true;
        };
        let Some(primary) = postfix.named_child(0).and_then(|node| node.named_child(0)) else {
            return false;
        };
        if postfix.named_child_count() > 1 {
            return false;
        }
        match primary.kind() {
            "parenthesized_expression"
            | "string"
            | "integer"
            | "decimal"
            | "date_literal"
            | "time_literal"
            | "datetime_literal" => true,
            "name" => self
                .variable(&self.text(primary), body)
                .is_some_and(|variable| variable.constant),
            _ => false,
        }
    }
}

/// The name a postfix expression starts with.
fn primary_name(postfix: Node) -> Option<Node> {
    postfix
        .named_child(0)
        .filter(|node| node.kind() == "primary_expression")?
        .named_child(0)
        .filter(|node| matches!(node.kind(), "name" | "type_keyword"))
}

/// The postfix expression an expression without operators consists of.
fn single_postfix(expression: Node) -> Option<Node> {
    if expression.named_child_count() != 1 {
        return None;
    }
    expression
        .named_child(0)?
        .named_child(0)
        .filter(|node| node.kind() == "postfix_expression")
}

fn arguments(suffix: Node) -> Vec<Node> {
    suffix
        .child_by_field_name("call")
        .map(argument_expressions)
        .unwrap_or_default()
}

fn argument_expressions(list: Node) -> Vec<Node> {
    let mut found = Vec::new();
    let mut cursor = list.walk();
    for child in list.named_children(&mut cursor) {
        if child.kind() == "expression_list" {
            let mut inner = child.walk();
            found.extend(child.children_by_field_name("argument", &mut inner));
        }
    }
    found
}

/// The value of `exit(value)`.
fn exit_value(statement: Node) -> Option<Node> {
    let mut cursor = statement.walk();
    let list = statement
        .named_children(&mut cursor)
        .find(|child| child.kind() == "argument_list")?;
    argument_expressions(list).into_iter().next()
}

/// A bare name passed to a method of another object can be a field or column
/// of that object (`Query.SetRange(Column)`).
fn is_member_argument(postfix: Node) -> bool {
    if postfix.named_child_count() != 1 {
        return false;
    }
    let mut current = postfix;
    while let Some(parent) = current.parent() {
        match parent.kind() {
            "unary_expression" | "expression" | "expression_list" if current.parent().is_some() => {
                current = parent;
            }
            "argument_list" => {
                return parent.parent().is_some_and(|suffix| {
                    matches!(suffix.kind(), "member_call_suffix" | "scope_call_suffix")
                });
            }
            _ => return false,
        }
    }
    false
}

/// A `statement` node holds one statement.
fn unwrap_statement(mut node: Node) -> Option<Node> {
    while node.kind() == "statement" {
        node = node.named_child(0)?;
    }
    Some(node)
}

fn last_statement(block: Node) -> Option<Node> {
    let mut cursor = block.walk();
    let list = block
        .named_children(&mut cursor)
        .find(|child| child.kind() == "statement_list")?;
    let mut cursor = list.walk();
    let last = list
        .named_children(&mut cursor)
        .filter(|child| child.kind() == "statement")
        .last()?;
    unwrap_statement(last)
}

#[cfg(test)]
mod arithmetic_tests {
    use super::TypeShape;

    fn inferred(raw: &str) -> Option<String> {
        let source =
            format!("codeunit 50110 Dispatch {{ procedure RunChecks() begin Check({raw}); end; }}");
        let parsed = al_syntax::AlParser::parse_quick(&source);
        let root = parsed.tree.root_node();
        assert!(!root.has_error(), "{raw}");
        let start = source.find(raw).unwrap();
        let range = start..start + raw.len();
        let node = root
            .descendant_for_byte_range(range.start, range.end)
            .unwrap();
        let expression = std::iter::successors(Some(node), |n| n.parent())
            .find(|n| n.kind() == "expression" && n.byte_range() == range)
            .unwrap();
        TypeShape::infer_expression(expression, source.as_bytes(), |postfix| {
            Some(TypeShape::parse(match &source[postfix.byte_range()] {
                "Due" => "Date",
                "StartAt" | "Time" | "Time()" => "Time",
                "Stamp" => "DateTime",
                "Span" => "Duration",
                "Steps" => "Integer",
                "SmallSteps" => "Byte",
                "Letter" => "Char",
                _ => return None,
            }))
        })
        .map(|shape| shape.name)
    }

    // From alc 18.1.43.24897: passing each expression to a Boolean
    // parameter exposes its actual result type in AL0133.
    #[test]
    fn temporal_arithmetic_obeys_operand_order_and_precedence() {
        for (expr, expected) in [
            ("Due + /* days */ 1", "Date"),
            ("Due + -Steps", "Date"),
            ("Due + - /* days */ Steps", "Date"),
            ("Due + (/* offset */ +Steps)", "Date"),
            ("20261228D + 2 * Steps", "Date"),
            ("Due - (Due + 1)", "Integer"),
            ("Due + 2 * Steps - Due", "Integer"),
            ("StartAt + 1.0", "Time"),
            ("StartAt - StartAt", "Integer"),
            ("StartAt - Time", "Integer"),
            ("Time() - StartAt", "Integer"),
            ("0DT - 1000", "DateTime"),
            ("Stamp + (Stamp - Stamp)", "DateTime"),
            ("Stamp + Span - Stamp", "Duration"),
            ("Stamp - Stamp + Span", "Decimal"),
            ("Span div Span + Steps", "BigInteger"),
            ("Span mod Span", "BigInteger"),
            ("Span * Steps", "Decimal"),
            ("SmallSteps + Letter", "Char"),
            ("Letter + 'A'", "Integer"),
            ("'A' + 'B'", "Text"),
            ("'A' + 'B' + Letter", "Text"),
            ("Letter + 'A' + 'B'", "Integer"),
            ("SmallSteps + Letter + 'AB'", "Text"),
        ] {
            assert_eq!(inferred(expr).as_deref(), Some(expected), "{expr}");
        }
    }

    #[test]
    fn ambiguous_or_invalid_arithmetic_does_not_select_a_parameter() {
        for expr in [
            "1 + Due",
            "Due + Due",
            "Due - StartAt",
            "Span + Stamp",
            "Stamp - Stamp - Stamp",
            "StartAt * 2",
            "Due + Missing",
            "Due - Due * 2",
            "-Span",
            "'A' - 'B'",
            "SmallSteps + 'A'",
            "Letter + 'A' + 'BC'",
        ] {
            assert_eq!(inferred(expr), None, "{expr}");
        }
    }
}

#[test]
fn local_overload_diagnostics_match_alc() {
    // alc 18.1.43.24897. All calls after Mixed(true) also compile in isolation.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("app.json"),
        r#"{
        "id":"c6839c8b-cb16-4519-a039-721327209fa9","name":"Probe","publisher":"Test",
        "version":"1.0.0.0","runtime":"16.0","idRanges":[{"from":50100,"to":50199}]
    }"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("Probe.al"),
        include_str!("../tests/fixtures/OverloadProbe.Codeunit.al"),
    )
    .unwrap();
    let built =
        crate::build_verified_app_from_project(dir.path(), "16.0.0.0", "2026-01-01T00:00:00Z")
            .unwrap();
    let mut actual: Vec<_> = built
        .diagnostics
        .iter()
        .filter(|d| d.severity == VerificationSeverity::Error)
        .map(|d| (d.line, d.column, d.code))
        .collect();
    actual.sort_unstable();
    assert_eq!(
        actual,
        [
            (5, 14, "AL0133"),
            (6, 14, "AL0133"),
            (6, 20, "AL0133"),
            (7, 9, "AL0196"),
            (8, 9, "AL0196"),
            (9, 9, "AL0196"),
            (10, 9, "AL0196"),
            (11, 15, "AL0133"),
        ],
        "{:?}",
        built.diagnostics
    );
}
