//! What a run is told to leave out: `--skip` and `OXICLEAN_SKIP`.
//!
//! A name is an operation (`cache`, `dev`, ...) or a group of `--dev` tools
//! (`npm`, `uv`, ...). The flag and the variable add up, and both only take
//! something out of a run.
//!
//! On the command line a name that does not suit the run is a mistake: whoever
//! typed it expects it to do something. The variable is a setting for every run,
//! so names that do not suit this one are passed over there. A name that nothing
//! is called is an error in both, because passing it over would leave in the run
//! what it was written to leave out.

use crate::cli::Op;
use crate::dev;

/// The variable that holds the list.
pub(crate) const ENV: &str = "OXICLEAN_SKIP";

/// What a name is the name of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Operation(Op),
    Tool,
}

/// What `name` is the name of, if it is the name of anything.
pub(crate) fn kind_of(name: &str) -> Option<Kind> {
    if let Some(op) = operations().find(|op| op.name() == name) {
        return Some(Kind::Operation(op));
    }
    dev::tool_names()
        .any(|tool| tool == name)
        .then_some(Kind::Tool)
}

/// The operations that can be left out. Projects run only for the directory
/// that `--projects-root` names.
fn operations() -> impl Iterator<Item = Op> {
    Op::ALL.into_iter().filter(|&op| op != Op::Projects)
}

/// Which of the flags that select by group a run was given.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Scope {
    pub(crate) all: bool,
    pub(crate) full: bool,
    pub(crate) dev: bool,
}

impl Scope {
    /// Whether the run has anything to leave out of.
    pub(crate) fn takes_names(self) -> bool {
        self.all || self.full || self.dev
    }

    /// Whether the run has `kind` to leave out.
    pub(crate) fn suits(self, kind: Kind) -> bool {
        match kind {
            Kind::Operation(op) => self.full || (self.all && op.in_all()),
            Kind::Tool => self.full || self.dev,
        }
    }
}

/// The flags, any of which gives a name of `kind` something to do.
fn needs(kind: Kind) -> &'static str {
    match kind {
        Kind::Operation(op) if op.in_all() => "--all or --full",
        Kind::Operation(_) => "--full",
        Kind::Tool => "--dev or --full",
    }
}

/// Where a name was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Flag,
    Env,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: String,
    origin: Origin,
}

/// The names of `--skip` and of `OXICLEAN_SKIP`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct List {
    entries: Vec<Entry>,
}

impl List {
    /// The names of every `--skip` and of the value of the variable, in that
    /// order. Commas and white space separate names.
    pub(crate) fn parse(flag: &[String], env: Option<&str>) -> List {
        let from_flag = flag.iter().map(|value| (value.as_str(), Origin::Flag));
        let from_env = env.into_iter().map(|value| (value, Origin::Env));
        let entries = from_flag
            .chain(from_env)
            .flat_map(|(value, origin)| {
                value
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|piece| !piece.is_empty())
                    .map(move |name| Entry {
                        name: name.to_string(),
                        origin,
                    })
            })
            .collect();
        List { entries }
    }

    /// Every name as it was written, known or not, in that order.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.name.as_str())
    }

    /// Whether `name` is on the list, however it was written.
    pub(crate) fn leaves_out(&self, name: &str) -> bool {
        self.entries.iter().any(|entry| entry.name == name)
    }

    /// What the variable leaves out of the run and the command line does not,
    /// each name once: what a person may have forgotten, so what a run says.
    pub(crate) fn left_out_by_the_variable(&self, scope: Scope) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for entry in &self.entries {
            let name = entry.name.as_str();
            let suits = kind_of(name).is_some_and(|kind| scope.suits(kind));
            let named_by_flag = self
                .entries
                .iter()
                .any(|other| other.origin == Origin::Flag && other.name == name);
            if entry.origin == Origin::Env && suits && !named_by_flag && !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    /// What is wrong with the first name that cannot be used in this run.
    pub(crate) fn check(&self, scope: Scope) -> Result<(), String> {
        for Entry { name, origin } in &self.entries {
            let Some(kind) = kind_of(name) else {
                let flag = match origin {
                    Origin::Flag => "--skip",
                    Origin::Env => ENV,
                };
                return Err(format!("{flag}: unknown name '{name}'. {}", valid_names()));
            };
            if *origin == Origin::Flag && !scope.suits(kind) {
                return Err(format!(
                    "--skip {name} only works together with {}",
                    needs(kind)
                ));
            }
        }
        Ok(())
    }
}

/// The names that can be written, by the flags they go with.
fn valid_names() -> String {
    let named = |in_all: bool| {
        operations()
            .filter(|op| op.in_all() == in_all)
            .map(Op::name)
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "For --all: {}; for --full also: {}; for --dev: {}",
        named(true),
        named(false),
        dev::tool_names().collect::<Vec<_>>().join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Scope = Scope {
        all: false,
        full: false,
        dev: false,
    };
    const ALL: Scope = Scope { all: true, ..NONE };
    const DEV: Scope = Scope { dev: true, ..NONE };
    const FULL: Scope = Scope { full: true, ..NONE };

    fn list(flag: &[&str], env: Option<&str>) -> List {
        let flag: Vec<String> = flag.iter().map(std::string::ToString::to_string).collect();
        List::parse(&flag, env)
    }

    #[test]
    fn test_commas_and_white_space_separate_names_and_empty_pieces_are_none() {
        let parsed = list(&["cache", "aur uv", ",,"], Some("go,\tnpm,\nbun "));
        let names: Vec<&str> = parsed.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["cache", "aur", "uv", "go", "npm", "bun"]);
        assert_eq!(list(&["", " "], Some(" , ")), List::default());
    }

    #[test]
    fn test_no_name_is_on_the_lists_twice() {
        let names: Vec<String> = operations()
            .map(Op::name)
            .chain(dev::tool_names().map(str::to_string))
            .collect();
        for (at, name) in names.iter().enumerate() {
            assert!(!names[at + 1..].contains(name), "{name} is listed twice");
        }
    }

    #[test]
    fn test_a_name_is_an_operation_or_a_tool_or_nothing() {
        assert_eq!(kind_of("tmp"), Some(Kind::Operation(Op::Tmp)));
        assert_eq!(kind_of("docker"), Some(Kind::Operation(Op::Docker)));
        assert_eq!(kind_of("golangci-lint"), Some(Kind::Tool));
        for name in ["projects", "all", "Cache", "pypoetry", ".cache", "npx", ""] {
            assert_eq!(kind_of(name), None, "{name:?}");
        }
    }

    #[test]
    fn test_a_name_of_the_flag_has_to_suit_the_run() {
        for (name, scope) in [
            ("cache", ALL),
            ("cache", FULL),
            ("dev", FULL),
            ("uv", DEV),
            ("uv", FULL),
        ] {
            assert_eq!(list(&[name], None).check(scope), Ok(()), "{name} {scope:?}");
        }
        for (name, scope, needed) in [
            ("cache", DEV, "--all or --full"),
            ("cache", NONE, "--all or --full"),
            ("trim", ALL, "--full"),
            ("uv", ALL, "--dev or --full"),
        ] {
            assert_eq!(
                list(&[name], None).check(scope),
                Err(format!("--skip {name} only works together with {needed}"))
            );
        }
    }

    #[test]
    fn test_a_name_of_the_variable_that_does_not_suit_the_run_is_passed_over() {
        for scope in [NONE, ALL, DEV, FULL] {
            assert_eq!(list(&[], Some("cache,dev,uv")).check(scope), Ok(()));
        }
    }

    #[test]
    fn test_an_unknown_name_is_an_error_wherever_it_was_written() {
        let why = list(&["pacakges"], None).check(ALL).unwrap_err();
        assert!(
            why.starts_with("--skip: unknown name 'pacakges'. For --all: cache, packages, "),
            "{why}"
        );
        assert!(
            why.contains("; for --full also: dev, docker, trim; "),
            "{why}"
        );
        assert!(why.contains("for --dev: npm, yarn, "), "{why}");

        let why = list(&[], Some("aur,pacakges")).check(DEV).unwrap_err();
        assert!(
            why.starts_with("OXICLEAN_SKIP: unknown name 'pacakges'. "),
            "{why}"
        );
    }

    #[test]
    fn test_only_what_the_variable_adds_to_this_run_is_said() {
        let skip = list(&["aur"], Some("aur,uv,cache,uv,dev"));
        let said = |scope| skip.left_out_by_the_variable(scope);
        assert_eq!(said(ALL), ["cache"]);
        assert_eq!(said(DEV), ["uv"]);
        assert_eq!(said(FULL), ["uv", "cache", "dev"]);
        assert!(said(NONE).is_empty(), "{:?}", said(NONE));
    }
}
