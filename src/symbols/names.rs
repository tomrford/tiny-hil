//! Qualified names for statics.
//!
//! In C, a file static is unique by (file, name) and a function static by
//! (file, function, name): static functions in different files may share a
//! name. Qualified names use the shortest form that is still unique in the
//! image, so they read as `ticks`, `timer.c::ticks` or `tick::calls` in the
//! common case and grow only on a collision:
//!
//! - a file is named by the shortest path suffix that no other source file
//!   shares, `control.c` or `motor/control.c`;
//! - a function static is prefixed with its file when another file has a
//!   function of the same name with statics, `motor/control.c::init::calls`;
//! - statics of one name in different blocks of one function take the
//!   compiler's linkage name, `tick::calls$2`, if it tells them apart.
//!
//! Lookups accept any form that matches exactly one variable, with either
//! the name or the linkage name.

use std::collections::{HashMap, HashSet};

use super::{Scope, Variable};

/// Fills in [`Variable::qualified_name`] for every variable.
pub(super) fn qualify(variables: &mut [Variable]) {
    let names: Vec<String> = {
        let files: HashSet<&str> = variables
            .iter()
            .filter_map(|variable| variable.scope.file())
            .collect();
        let labels = file_labels(files);
        let mut functions: HashMap<&str, HashSet<&str>> = HashMap::new();
        for variable in variables.iter() {
            if let Scope::Function { file, function } = &variable.scope {
                functions.entry(function).or_default().insert(file);
            }
        }
        let qualify = |variable: &Variable, name: &str| match &variable.scope {
            Scope::Global => name.to_owned(),
            Scope::File { file } => format!("{}::{name}", labels[file.as_str()]),
            Scope::Function { file, function } if functions[function.as_str()].len() > 1 => {
                format!("{}::{function}::{name}", labels[file.as_str()])
            }
            Scope::Function { function, .. } => format!("{function}::{name}"),
        };
        let mut names: Vec<String> = variables
            .iter()
            .map(|variable| qualify(variable, &variable.name))
            .collect();
        let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, name) in names.iter().enumerate() {
            groups.entry(name).or_default().push(index);
        }
        let renames: Vec<(usize, String)> = groups
            .into_values()
            .filter(|group| group.len() > 1)
            .filter_map(|group| {
                let linkage: Option<Vec<&str>> = group
                    .iter()
                    .map(|&index| variables[index].linkage_name.as_deref())
                    .collect();
                let linkage = linkage?;
                let distinct: HashSet<&str> = linkage.iter().copied().collect();
                (distinct.len() == group.len()).then(|| {
                    group
                        .iter()
                        .zip(linkage)
                        .map(|(&index, name)| (index, qualify(&variables[index], name)))
                        .collect::<Vec<_>>()
                })
            })
            .flatten()
            .collect();
        for (index, name) in renames {
            names[index] = name;
        }
        names
    };
    for (variable, name) in variables.iter_mut().zip(names) {
        variable.qualified_name = name;
    }
}

/// Whether the owners written before a name (`a::b::name` gives `[a, b]`)
/// select a variable in this scope.
pub(super) fn owners_match(scope: &Scope, owners: &[String]) -> bool {
    match (scope, owners) {
        (_, []) => true,
        (Scope::File { file }, [owner]) => is_path_suffix(file, owner),
        (Scope::Function { function, .. }, [owner]) => function == owner,
        (Scope::Function { file, function }, [file_owner, owner]) => {
            function == owner && is_path_suffix(file, file_owner)
        }
        _ => false,
    }
}

/// The shortest path suffix, by whole components, that identifies each file
/// among the others.
fn file_labels<'a>(files: impl IntoIterator<Item = &'a str>) -> HashMap<&'a str, String> {
    let files: Vec<&str> = files.into_iter().collect();
    files
        .iter()
        .map(|&file| {
            let components: Vec<&str> = file.split('/').collect();
            let label = (1..=components.len())
                .map(|count| components[components.len() - count..].join("/"))
                .find(|suffix| {
                    files
                        .iter()
                        .filter(|&&other| is_path_suffix(other, suffix))
                        .count()
                        == 1
                })
                .unwrap_or_else(|| file.to_owned());
            (file, label)
        })
        .collect()
}

/// Whether `suffix` ends `path` on a component boundary. Both use `/`.
fn is_path_suffix(path: &str, suffix: &str) -> bool {
    let suffix = suffix.replace('\\', "/");
    path == suffix
        || path
            .strip_suffix(suffix.as_str())
            .is_some_and(|rest| rest.ends_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbols::TypeId;

    fn variable(name: &str, scope: Scope) -> Variable {
        Variable {
            name: name.to_owned(),
            linkage_name: None,
            qualified_name: String::new(),
            scope,
            address: 0,
            ty: Ok(TypeId(0)),
            overlaid: false,
        }
    }

    fn file(path: &str) -> Scope {
        Scope::File {
            file: path.to_owned(),
        }
    }

    fn function(path: &str, name: &str) -> Scope {
        Scope::Function {
            file: path.to_owned(),
            function: name.to_owned(),
        }
    }

    #[test]
    fn names_grow_only_on_collision() {
        let mut variables = vec![
            variable("g_mode", Scope::Global),
            variable("ticks", file("src/timer.c")),
            variable("state", file("src/motor/control.c")),
            variable("state", file("src/pfc/control.c")),
            variable("calls", function("src/timer.c", "tick")),
            variable("calls", function("src/motor/control.c", "init")),
            variable("calls", function("src/pfc/control.c", "init")),
        ];
        qualify(&mut variables);
        let names: Vec<&str> = variables
            .iter()
            .map(|v| v.qualified_name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "g_mode",
                "timer.c::ticks",
                "motor/control.c::state",
                "pfc/control.c::state",
                "tick::calls",
                "motor/control.c::init::calls",
                "pfc/control.c::init::calls",
            ]
        );
    }

    #[test]
    fn block_statics_take_their_linkage_names() {
        let linked = |name: &str, linkage: &str| Variable {
            linkage_name: Some(linkage.to_owned()),
            ..variable(name, function("a.c", "tick"))
        };
        let mut variables = vec![
            linked("calls", "calls$1"),
            linked("hits", "hits$2"),
            linked("hits", "hits$3"),
            // Locals of a stackless core have no linkage name: they stay
            // ambiguous.
            variable("v", function("a.c", "pwm")),
            variable("v", function("a.c", "pwm")),
        ];
        qualify(&mut variables);
        let names: Vec<&str> = variables
            .iter()
            .map(|v| v.qualified_name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "tick::calls",
                "tick::hits$2",
                "tick::hits$3",
                "pwm::v",
                "pwm::v"
            ]
        );
    }

    #[test]
    fn owners_select_by_file_suffix_and_function() {
        let owners = |text: &str| -> Vec<String> { text.split("::").map(str::to_owned).collect() };
        let control = file("src/motor/control.c");
        assert!(owners_match(&control, &[]));
        assert!(owners_match(&control, &owners("control.c")));
        assert!(owners_match(&control, &owners("motor/control.c")));
        assert!(owners_match(&control, &owners(r"motor\control.c")));
        assert!(!owners_match(&control, &owners("otor/control.c")));
        assert!(!owners_match(&control, &owners("pfc/control.c")));

        let init = function("src/motor/control.c", "init");
        assert!(owners_match(&init, &owners("init")));
        assert!(owners_match(&init, &owners("control.c::init")));
        assert!(!owners_match(&init, &owners("control.c")));
        assert!(!owners_match(&init, &owners("pfc/control.c::init")));
        assert!(!owners_match(&Scope::Global, &owners("init")));
    }
}
