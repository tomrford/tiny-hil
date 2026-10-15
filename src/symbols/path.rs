//! C access paths: `g_block.cal[2].gain`, `timer.c::ticks`, `tick::calls[1]`.

use std::fmt;
use std::str::FromStr;

use super::SymbolsError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Path {
    pub root: Root,
    pub steps: Vec<Step>,
}

/// The variable a path starts from. `owners` qualify statics: a source file
/// path suffix, a function name, or both (`file.c::function::name`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    pub owners: Vec<String>,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Field(String),
    Index(u64),
}

impl FromStr for Path {
    type Err = SymbolsError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let bad = |reason| SymbolsError::BadPath {
            path: text.to_owned(),
            reason,
        };
        // Owners may contain dots and slashes (file paths), and members
        // cannot contain ::, so everything before the last :: is owners.
        let (owners, rest) = match text.rsplit_once("::") {
            Some((owners, rest)) => {
                let owners: Vec<String> = owners.split("::").map(str::to_owned).collect();
                if owners.iter().any(String::is_empty) {
                    return Err(bad("empty owner before ::"));
                }
                (owners, rest)
            }
            None => (Vec::new(), text),
        };
        let end = rest.find(['.', '[']).unwrap_or(rest.len());
        let name = identifier(&rest[..end]).ok_or_else(|| bad("expected a variable name"))?;
        let root = Root { owners, name };

        let mut steps = Vec::new();
        let mut rest = &rest[end..];
        while let Some(first) = rest.chars().next() {
            match first {
                '.' => {
                    let end = rest[1..].find(['.', '[']).map_or(rest.len(), |end| end + 1);
                    let field = identifier(&rest[1..end])
                        .ok_or_else(|| bad("expected a field name after ."))?;
                    steps.push(Step::Field(field));
                    rest = &rest[end..];
                }
                '[' => {
                    let end = rest.find(']').ok_or_else(|| bad("unclosed ["))?;
                    let index = rest[1..end]
                        .trim()
                        .parse()
                        .map_err(|_| bad("index must be a non-negative integer"))?;
                    steps.push(Step::Index(index));
                    rest = &rest[end + 1..];
                }
                _ => return Err(bad("expected . or [")),
            }
        }
        Ok(Self { root, steps })
    }
}

fn identifier(text: &str) -> Option<String> {
    let valid = !text.is_empty()
        && !text.starts_with(|c: char| c.is_ascii_digit())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    valid.then(|| text.to_owned())
}

impl fmt::Display for Root {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for owner in &self.owners {
            write!(f, "{owner}::")?;
        }
        f.write_str(&self.name)
    }
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.root)?;
        for step in &self.steps {
            match step {
                Step::Field(name) => write!(f, ".{name}")?,
                Step::Index(index) => write!(f, "[{index}]")?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Path {
        text.parse().unwrap_or_else(|err| panic!("{text}: {err}"))
    }

    #[test]
    fn parses_and_prints_round_trip() {
        for text in [
            "g_block",
            "g_block.cal[2].gain",
            "g_block.grid[1][2]",
            "fixture.c::s_counter",
            "fixture_tick::s_calls",
            "timer.c::state.slots[3].next",
            "motor/control.c::init::calls[0]",
        ] {
            assert_eq!(parse(text).to_string(), text);
        }
        let path = parse("fixture.c::s_counter.x[ 4 ]");
        assert_eq!(path.root.owners, ["fixture.c"]);
        assert_eq!(path.root.name, "s_counter");
        assert_eq!(path.steps, [Step::Field("x".to_owned()), Step::Index(4)]);
    }

    #[test]
    fn rejects_malformed_paths() {
        for (text, reason) in [
            ("", "variable name"),
            ("::x", "empty owner"),
            ("a::::x", "empty owner"),
            ("a.", "field name"),
            ("a..b", "field name"),
            ("a[", "unclosed"),
            ("a[-1]", "non-negative"),
            ("a[x]", "non-negative"),
            ("a]", "variable name"),
            ("a[0]b", "expected . or ["),
            ("1abc", "variable name"),
        ] {
            let err = text.parse::<Path>().expect_err(text).to_string();
            assert!(err.contains(reason), "{text:?}: {err}");
        }
    }
}
