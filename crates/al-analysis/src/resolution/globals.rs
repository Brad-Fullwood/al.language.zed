//! Global calls must agree in the menu, signature help and hover.
//! The bundled documentation adds descriptions but cannot grant access to
//! a static method of an unrelated type.
use al_semantic::{BuiltinMethod, BuiltinType};
use al_syntax::{
    language_data::{self, BuiltinFunction},
    IdentifierText,
};
use al_types::app_json::Target;

#[derive(Clone, Copy)]
pub(crate) enum Function<'a> {
    Compiler(&'a BuiltinMethod),
    Documented(&'static BuiltinFunction),
}

impl<'a> Function<'a> {
    pub fn name(self) -> &'a str {
        match self {
            Self::Compiler(m) => &m.name,
            Self::Documented(f) => &f.name,
        }
    }

    pub fn signature(self) -> String {
        match self {
            Self::Compiler(m) => super::format_builtin_signature(m),
            Self::Documented(f) => f.signature.clone(),
        }
    }

    pub fn requires_arguments(self) -> bool {
        match self {
            Self::Compiler(method) => method.parameters.iter().any(|p| !p.is_optional),
            Self::Documented(function) => function.parameters.iter().any(|p| p.required),
        }
    }

    pub fn return_type(self) -> Option<&'a str> {
        match self {
            Self::Compiler(m) => m.return_type.as_deref(),
            Self::Documented(f) => f.return_type.as_deref(),
        }
    }

    pub fn docs(self) -> Option<&'static BuiltinFunction> {
        match self {
            Self::Compiler(m) => language_data::builtin_function_by_name(&m.name),
            Self::Documented(f) => Some(f),
        }
    }
}

/// The watched manifest may change while a tab is open. Read it at
/// most once per menu, only if an overload has a deprecation bound.
pub(crate) fn deprecation_check<'a>(
    workspace: &'a al_workspace::Workspace,
    uri: Option<&'a url::Url>,
) -> impl Fn(Function<'_>) -> bool + 'a {
    let runtime = std::cell::LazyCell::new(move || {
        workspace.file_index.runtime_for(&uri?.to_file_path().ok()?)
    });
    move |function| match function {
        Function::Compiler(method) if method.deprecated_since.is_some() => {
            method.deprecated_in(*runtime)
        }
        _ => false,
    }
}

pub(crate) fn functions(
    types: &[BuiltinType],
    target: Target,
) -> impl Iterator<Item = Function<'_>> {
    let mut compiler = types
        .iter()
        .flat_map(BuiltinType::global_methods)
        .peekable();
    // Before a toolchain is available keep the editor's built-in help.
    // Once loaded, even an absent name is significant for this compiler.
    let fallback = if compiler.peek().is_some() {
        &[][..]
    } else {
        language_data::builtin_functions()
    };
    compiler
        .filter(move |m| m.available_in(target))
        .map(Function::Compiler)
        .chain(
            fallback
                .iter()
                .filter(move |f| al_semantic::cache::documented_global_available(&f.name, target))
                .map(Function::Documented),
        )
}

pub(crate) fn named<'a>(
    types: &'a [BuiltinType],
    target: Target,
    name: &'a str,
) -> impl Iterator<Item = Function<'a>> {
    functions(types, target).filter(move |function| function.name().is_identifier(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolution::test_support::builtin_method;

    #[test]
    fn offline_documentation_excludes_methods_that_need_an_owner_or_on_prem_target() {
        let names = |target| {
            functions(&[], target)
                .map(Function::name)
                .collect::<Vec<_>>()
        };
        let cloud = names(Target::Cloud);
        assert!(cloud.contains(&"Message"));
        for invalid in [
            "Sqrt",
            "RunModal",
            "FieldNo",
            "FromInteger",
            "ApplicationPath",
        ] {
            assert!(!cloud.contains(&invalid), "{invalid}");
        }
        assert!(names(Target::OnPrem).contains(&"ApplicationPath"));
    }

    #[test]
    fn compiler_owner_and_overload_scope_precede_bundled_documentation() {
        let mut cloud = builtin_method("Format", "Text");
        cloud.is_static = true;
        let mut on_prem = cloud.clone();
        on_prem.on_prem_only = true;
        on_prem.return_type = Some("Date".into());
        let mut other = cloud.clone();
        other.return_type = Some("Boolean".into());
        let owner = |name: &str, methods| BuiltinType {
            name: name.to_owned(),
            methods,
            enum_values: Vec::new(),
        };
        let types = [
            owner(
                "SystemClass",
                vec![cloud, on_prem, builtin_method("Format", "Integer")],
            ),
            owner("ReportClass", vec![other]),
        ];
        assert_eq!(functions(&types, Target::Cloud).count(), 1);
        let results = |target| {
            named(&types, target, "format")
                .map(Function::return_type)
                .collect::<Vec<_>>()
        };
        assert_eq!(results(Target::Cloud), [Some("Text")]);
        assert_eq!(functions(&types, Target::OnPrem).count(), 2);
        assert_eq!(results(Target::OnPrem), [Some("Text"), Some("Date")]);
        assert!(named(&types, Target::Cloud, "Today").next().is_none());
    }
}
