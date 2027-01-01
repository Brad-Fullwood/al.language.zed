//! The tests one run covers, normalized once.
//!
//! A request can name a codeunit, methods of it, or both, in any order and
//! spelling. [`TestSelection`] turns it into one entry per codeunit with the
//! declared method names, and the router's report, the backends, the result
//! summaries, the history, JUnit, coverage and mutation testing all read that.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use al_analysis::queries::tests::{other_codeunit, OtherCodeunit, TestCodeunit};
use al_syntax::IdentifierText;
use al_workspace::Workspace;

use crate::error::TestRunnerError;
use crate::session::{method_name_matches, TestId};

/// The key two spellings of one AL name share: no quotes, case folded.
pub fn al_name_key(name: &str) -> String {
    name.unquote_identifier().identifier_key()
}

/// What a run reports for a method its codeunit does not declare.
pub(crate) fn undeclared_method(method: &str, codeunit: &str) -> String {
    format!("test procedure '{method}' is absent from discovered codeunit '{codeunit}'")
}

/// A test codeunit that only a symbol package declares.
#[derive(Debug, Clone)]
pub struct PackagedTests {
    pub name: String,
    pub package: String,
    /// The test methods the package lists. Empty when it lists none.
    pub methods: Vec<String>,
}

/// One codeunit of a run.
#[derive(Debug, Clone)]
pub struct SelectedCodeunit {
    pub codeunit_id: i32,
    /// The declared name, or the name the request gave for a codeunit whose
    /// declaration is not known.
    pub codeunit_name: String,
    /// The workspace declaration. `None` when the workspace has no test
    /// codeunit with this ID.
    pub discovered: Option<Arc<TestCodeunit>>,
    /// The package declaration of a codeunit the workspace does not have.
    pub packaged: Option<Arc<PackagedTests>>,
    /// The methods to run, each once. A whole codeunit lists its methods in
    /// declaration order, followed by requested names it does not declare.
    /// `None` is the whole of a codeunit whose methods are not known.
    pub methods: Option<Vec<String>>,
}

impl SelectedCodeunit {
    /// Whether `method` is missing from a codeunit whose methods are known.
    pub fn lacks_method(&self, method: &str) -> bool {
        declared_methods(self.discovered.as_deref(), self.packaged.as_deref()).is_some_and(
            |declared| {
                let key = al_name_key(method);
                !declared.iter().any(|name| al_name_key(name) == key)
            },
        )
    }

    /// What a backend runs for this codeunit: one target per method, or one
    /// for the codeunit itself when its methods are not known.
    pub fn targets(&self) -> Vec<TestId> {
        let target = |method_name| TestId {
            codeunit_id: self.codeunit_id,
            codeunit_name: self.codeunit_name.clone(),
            method_name,
        };
        match &self.methods {
            Some(methods) => methods.iter().cloned().map(Some).map(target).collect(),
            None => vec![target(None)],
        }
    }
}

/// The tests one run covers: each codeunit once, in the order the request
/// first named it.
#[derive(Debug, Clone, Default)]
pub struct TestSelection {
    codeunits: Vec<SelectedCodeunit>,
}

impl TestSelection {
    /// [`resolve`](Self::resolve) for a request that can name any codeunit.
    ///
    /// A codeunit that test discovery did not return is looked up in the
    /// workspace and its packages. A test codeunit of a package is selected,
    /// and an ID that names no codeunit or one without tests is an error.
    pub fn resolve_in(
        workspace: &Workspace,
        requested: &[TestId],
        discovered: &[Arc<TestCodeunit>],
        filter: Option<&str>,
    ) -> Result<Self, TestRunnerError> {
        let mut known: HashSet<i32> = discovered.iter().map(|codeunit| codeunit.id).collect();
        let mut packaged = HashMap::new();
        for target in requested {
            let id = target.codeunit_id;
            if !known.insert(id) {
                continue;
            }
            match other_codeunit(workspace, id)? {
                Some(OtherCodeunit::PackagedTests {
                    name,
                    package,
                    methods,
                }) => {
                    packaged.insert(
                        id,
                        Arc::new(PackagedTests {
                            name,
                            package,
                            methods,
                        }),
                    );
                }
                Some(OtherCodeunit::NotTest { name, place }) => {
                    return Err(TestRunnerError::NotATestCodeunit { id, name, place });
                }
                None => return Err(TestRunnerError::CodeunitNotFound(id)),
            }
        }
        Self::select(requested, discovered, &packaged, filter)
    }

    /// Match `requested` with the workspace's test codeunits.
    ///
    /// A target without a method selects every test of its codeunit, whatever
    /// else the request names there. `filter` then keeps the methods whose name
    /// it matches. A codeunit whose methods are not known is kept, because
    /// nothing here can rule it out.
    pub fn resolve(
        requested: &[TestId],
        discovered: &[Arc<TestCodeunit>],
        filter: Option<&str>,
    ) -> Result<Self, TestRunnerError> {
        Self::select(requested, discovered, &HashMap::new(), filter)
    }

    fn select(
        requested: &[TestId],
        discovered: &[Arc<TestCodeunit>],
        packaged: &HashMap<i32, Arc<PackagedTests>>,
        filter: Option<&str>,
    ) -> Result<Self, TestRunnerError> {
        let mut order: Vec<i32> = Vec::new();
        let mut targets: HashMap<i32, Vec<&TestId>> = HashMap::new();
        for target in requested {
            targets
                .entry(target.codeunit_id)
                .or_insert_with(|| {
                    order.push(target.codeunit_id);
                    Vec::new()
                })
                .push(target);
        }

        // The requested name is a display label. RunTests addresses a
        // codeunit by ID alone, so even a matching name cannot break a tie.
        let mut by_id = HashMap::with_capacity(targets.len());
        for codeunit in discovered {
            if targets.contains_key(&codeunit.id) && by_id.insert(codeunit.id, codeunit).is_some() {
                return Err(TestRunnerError::Config(format!(
                    "test codeunit ID {} is ambiguous: multiple workspace test codeunits have this ID",
                    codeunit.id
                )));
            }
        }

        let mut codeunits = Vec::with_capacity(order.len());
        for codeunit_id in order {
            let targets = &targets[&codeunit_id];
            let codeunit = by_id.get(&codeunit_id).map(|found| Arc::clone(found));
            let packaged = packaged.get(&codeunit_id).map(Arc::clone);
            let declared = declared_methods(codeunit.as_deref(), packaged.as_deref());
            let methods = match (selected_methods(declared.as_deref(), targets), filter) {
                (Some(methods), Some(pattern)) => {
                    let kept: Vec<String> = methods
                        .into_iter()
                        .filter(|method| method_name_matches(method, pattern))
                        .collect();
                    if kept.is_empty() {
                        continue;
                    }
                    Some(kept)
                }
                (methods, _) => methods,
            };
            codeunits.push(SelectedCodeunit {
                codeunit_id,
                codeunit_name: match (&codeunit, &packaged) {
                    (Some(codeunit), _) => codeunit.name.clone(),
                    (None, Some(packaged)) => packaged.name.clone(),
                    (None, None) => targets[0].codeunit_name.clone(),
                },
                discovered: codeunit,
                packaged,
                methods,
            });
        }

        // A filter that selects nothing is a typo in the pattern far more often
        // than it is an empty suite, so it must not print a green summary over
        // zero tests.
        match filter {
            Some(pattern) if codeunits.is_empty() && !requested.is_empty() => {
                Err(TestRunnerError::FilterMatchedNothing {
                    pattern: pattern.to_string(),
                    requested: requested.len(),
                })
            }
            _ => Ok(Self { codeunits }),
        }
    }

    pub fn codeunits(&self) -> &[SelectedCodeunit] {
        &self.codeunits
    }

    pub fn is_empty(&self) -> bool {
        self.codeunits.is_empty()
    }

    /// The workspace declarations of the selected codeunits, for the router.
    pub fn discovered(&self) -> Vec<Arc<TestCodeunit>> {
        self.codeunits
            .iter()
            .filter_map(|codeunit| codeunit.discovered.clone())
            .collect()
    }

    /// Split off the codeunits `wanted` accepts. Both halves keep their order.
    pub fn partition(self, wanted: impl FnMut(&SelectedCodeunit) -> bool) -> (Self, Self) {
        let (accepted, rest) = self.codeunits.into_iter().partition(wanted);
        (
            Self {
                codeunits: accepted,
            },
            Self { codeunits: rest },
        )
    }
}

/// The test methods a codeunit declares, or `None` when they are not known:
/// it has no declaration here, or its package lists no test method.
fn declared_methods<'a>(
    codeunit: Option<&'a TestCodeunit>,
    packaged: Option<&'a PackagedTests>,
) -> Option<Vec<&'a str>> {
    match (codeunit, packaged) {
        (Some(codeunit), _) => Some(codeunit.tests.iter().map(|t| t.name.as_str()).collect()),
        (None, Some(packaged)) if !packaged.methods.is_empty() => {
            Some(packaged.methods.iter().map(String::as_str).collect())
        }
        _ => None,
    }
}

/// The methods `targets` select from one codeunit, each once and spelled as
/// declared. `None` is the whole of a codeunit whose methods are not known.
fn selected_methods(declared: Option<&[&str]>, targets: &[&TestId]) -> Option<Vec<String>> {
    let whole = targets.iter().any(|target| target.method_name.is_none());
    if whole && declared.is_none() {
        return None;
    }
    let declared = declared.unwrap_or_default();
    let spelled: HashMap<String, &str> = declared
        .iter()
        .rev()
        .map(|name| (name.identifier_key(), *name))
        .collect();
    let named = targets
        .iter()
        .filter_map(|target| target.method_name.as_deref());

    let mut seen = HashSet::new();
    let mut methods = Vec::new();
    for name in declared.iter().copied().filter(|_| whole).chain(named) {
        // Discovery and the CLI already decoded AL escapes. Prefer that literal
        // name before accepting a source-quoted spelling from an RPC caller.
        let literal = name.identifier_key();
        let key = if spelled.contains_key(&literal) {
            literal
        } else {
            al_name_key(name)
        };
        let name = spelled.get(&key).copied().unwrap_or(name);
        if seen.insert(key) {
            methods.push(name.to_string());
        }
    }
    Some(methods)
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_analysis::queries::tests::TestProcedure;

    fn codeunit(id: i32, name: &str, methods: &[&str]) -> TestCodeunit {
        TestCodeunit {
            name: name.to_string(),
            id,
            file: format!("{name}.al"),
            tests: methods
                .iter()
                .zip(1..)
                .map(|(name, line)| TestProcedure {
                    name: name.to_string(),
                    line,
                    handler_functions: Vec::new(),
                })
                .collect(),
            test_initializers: Vec::new(),
            test_cleanups: Vec::new(),
        }
    }

    fn target(codeunit_id: i32, method: Option<&str>) -> TestId {
        TestId {
            codeunit_id,
            codeunit_name: codeunit_id.to_string(),
            method_name: method.map(str::to_string),
        }
    }

    /// A codeunit name and its selected methods.
    type Selected = (String, Option<Vec<String>>);

    fn resolve(
        targets: &[(i32, Option<&str>)],
        filter: Option<&str>,
    ) -> Result<Vec<Selected>, TestRunnerError> {
        let targets: Vec<TestId> = targets
            .iter()
            .map(|(id, method)| target(*id, *method))
            .collect();
        let discovered = [
            codeunit(50110, "First", &["Good", "Bad", "Über Test"]),
            codeunit(50111, "Second", &["Other"]),
            codeunit(50112, "Empty", &[]),
        ]
        .map(Arc::new);
        Ok(TestSelection::resolve(&targets, &discovered, filter)?
            .codeunits()
            .iter()
            .map(|codeunit| (codeunit.codeunit_name.clone(), codeunit.methods.clone()))
            .collect())
    }

    fn names(methods: &[&str]) -> Option<Vec<String>> {
        Some(methods.iter().map(|name| name.to_string()).collect())
    }

    #[test]
    fn duplicate_test_ids_are_ambiguous_even_with_a_name_or_method() {
        let workspace = Workspace::new();
        let first = Arc::new(codeunit(50110, "First", &["One"]));
        let second = Arc::new(codeunit(50110, "Second", &["Two"]));
        let named = TestId {
            codeunit_name: "Second".to_string(),
            ..target(50110, None)
        };
        let method = TestId {
            method_name: Some("Two".into()),
            ..named.clone()
        };
        let requests = [target(50110, None), named, method];
        for discovered in [[first.clone(), second.clone()], [second, first]] {
            for request in &requests {
                let error = TestSelection::resolve_in(
                    &workspace,
                    std::slice::from_ref(request),
                    &discovered,
                    None,
                )
                .unwrap_err();
                assert!(error.to_string().contains("50110 is ambiguous"), "{error}");
            }
        }
    }

    #[test]
    fn unrelated_duplicate_ids_leave_unique_and_packaged_tests_selectable() {
        let discovered = [
            codeunit(50110, "First", &["One"]),
            codeunit(50110, "Second", &["Two"]),
            codeunit(50111, "Unique", &["Three"]),
        ]
        .map(Arc::new);
        let packaged = Arc::new(PackagedTests {
            name: "Packaged".into(),
            package: "Tests.app".into(),
            methods: vec!["Four".into()],
        });
        let selection = TestSelection::select(
            &[target(50111, None), target(50300, None)],
            &discovered,
            &HashMap::from([(50300, packaged)]),
            None,
        )
        .unwrap();
        let selected = selection.codeunits();
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].methods, names(&["Three"]));
        assert_eq!(selected[1].methods, names(&["Four"]));
    }

    #[test]
    fn the_whole_codeunit_wins_over_its_methods_in_either_order() {
        for targets in [
            [(50110, None), (50110, Some("Bad"))],
            [(50110, Some("Bad")), (50110, None)],
        ] {
            assert_eq!(
                resolve(&targets, None).unwrap(),
                [("First".to_string(), names(&["Good", "Bad", "Über Test"]))]
            );
        }
    }

    #[test]
    fn decoded_method_names_keep_literal_quotes_and_spaces() {
        let declared = ["A", " A ", r#""A""#, r#"A "B""#, r#"A ""B"""#];
        for name in declared {
            let request = target(50110, Some(name));
            assert_eq!(
                selected_methods(Some(&declared), &[&request]),
                names(&[name])
            );
        }
        let all = target(50110, None);
        assert_eq!(selected_methods(Some(&declared), &[&all]), names(&declared));
    }

    #[test]
    fn names_compare_as_al_names_and_take_the_declared_spelling() {
        assert_eq!(
            resolve(
                &[
                    (50110, Some("ÜBER TEST")),
                    (50110, Some("\"good\"")),
                    (50110, Some("GOOD")),
                ],
                None
            )
            .unwrap(),
            [("First".to_string(), names(&["Über Test", "Good"]))]
        );
    }

    #[test]
    fn codeunits_keep_the_order_of_the_request() {
        let selected = resolve(
            &[
                (50111, None),
                (50110, Some("Good")),
                (50111, Some("Other")),
                (59999, None),
            ],
            None,
        )
        .unwrap();
        assert_eq!(
            selected,
            [
                ("Second".to_string(), names(&["Other"])),
                ("First".to_string(), names(&["Good"])),
                ("59999".to_string(), None),
            ]
        );
    }

    #[test]
    fn an_undeclared_method_is_kept_after_the_declared_ones() {
        assert_eq!(
            resolve(&[(50111, Some("Nope")), (50111, None)], None).unwrap(),
            [("Second".to_string(), names(&["Other", "Nope"]))]
        );
        assert_eq!(
            resolve(&[(50112, None)], None).unwrap(),
            [("Empty".to_string(), names(&[]))]
        );
    }

    #[test]
    fn the_filter_drops_codeunits_it_empties_and_refuses_to_select_nothing() {
        assert_eq!(
            resolve(&[(50110, None), (50111, None)], Some("g*")).unwrap(),
            [("First".to_string(), names(&["Good"]))]
        );
        assert_eq!(
            resolve(&[(50110, None), (59999, None)], Some("zz*")).unwrap(),
            [("59999".to_string(), None)],
            "a codeunit with unknown methods cannot be ruled out"
        );
        assert!(matches!(
            resolve(&[(50110, None), (50110, Some("Good"))], Some("zz*")),
            Err(TestRunnerError::FilterMatchedNothing { requested: 2, .. })
        ));
        assert!(resolve(&[], Some("zz*")).unwrap().is_empty());
    }
}
