//! What `--cache` is told to keep: `--keep` and `OXICLEAN_KEEP`.
//!
//! An entry is a name in the cache directory (`mozilla`) or a path to one
//! (`~/.cache/mozilla/firefox`), and entries are separated by `:`, as in `PATH`.
//! A path keeps the whole top-level entry it lies in, because that is the unit
//! `--cache` removes. There are no patterns.
//!
//! The list only adds to what `--cache` spares. Since it protects, an entry that
//! cannot be understood stops the run: passing it over would remove what it was
//! written to keep.

use std::path::{Component, Path};

use crate::output;

/// The variable that holds the list.
pub(crate) const ENV: &str = "OXICLEAN_KEEP";

/// Where an entry was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    Flag,
    Env,
}

impl Origin {
    /// How a message names it.
    fn says(self) -> &'static str {
        match self {
            Origin::Flag => "--keep",
            Origin::Env => ENV,
        }
    }
}

/// One entry, as it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    given: String,
    origin: Origin,
}

/// An entry that cannot be used, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Problem {
    given: String,
    origin: Origin,
    why: &'static str,
}

/// What an entry comes to for one cache directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Held {
    /// The top-level entry of the cache directory that it names.
    Entry(String),
    /// A place inside a top-level entry, so the whole entry is kept.
    Within(String),
    /// The cache directory itself.
    Everything,
    /// Somewhere `--cache` does not go.
    Outside,
}

impl Held {
    /// The top-level entry that is kept, if one is.
    pub(crate) fn entry(&self) -> Option<&str> {
        match self {
            Held::Entry(name) | Held::Within(name) => Some(name),
            Held::Everything | Held::Outside => None,
        }
    }
}

/// The entries of `--keep` and `OXICLEAN_KEEP`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct List {
    entries: Vec<Entry>,
    problems: Vec<Problem>,
}

impl List {
    /// The entries of every `--keep` and of the value of the variable, in that
    /// order. An empty piece is nothing, as in `PATH`.
    pub(crate) fn parse(flag: &[String], env: Option<&str>) -> List {
        let from_flag = flag.iter().map(|value| (value.as_str(), Origin::Flag));
        let from_env = env.into_iter().map(|value| (value, Origin::Env));
        let mut list = List::default();
        for (value, origin) in from_flag.chain(from_env) {
            for given in value.split(':').filter(|piece| !piece.is_empty()) {
                let given = given.to_string();
                match unusable(&given) {
                    None => list.entries.push(Entry { given, origin }),
                    Some(why) => list.problems.push(Problem { given, origin, why }),
                }
            }
        }
        list
    }

    /// What stops a run: the first entry that cannot be used.
    pub(crate) fn problem(&self) -> Option<String> {
        self.problems
            .first()
            .map(|p| format!("{}: '{}' {}", p.origin.says(), p.given, p.why))
    }

    /// The entries that can be used, in the order they were written.
    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Each entry that cannot be used, as written, and why.
    pub(crate) fn problems(&self) -> impl Iterator<Item = (&str, &'static str)> {
        self.problems.iter().map(|p| (p.given.as_str(), p.why))
    }

    /// What each entry comes to when the cache directory is `base` and `~` is
    /// `home`.
    pub(crate) fn held(&self, base: &Path, home: Option<&Path>) -> Vec<(&Entry, Held)> {
        self.entries
            .iter()
            .map(|entry| (entry, entry.held(base, home)))
            .collect()
    }
}

impl Entry {
    /// The entry as it was written.
    pub(crate) fn given(&self) -> &str {
        &self.given
    }

    /// See [`List::held`]. A path is read as it is written: a link in it is not
    /// followed.
    pub(crate) fn held(&self, base: &Path, home: Option<&Path>) -> Held {
        let given = self.given.as_str();
        let path = match given.strip_prefix('~') {
            Some(rest) => match home {
                Some(home) => home.join(rest.trim_start_matches('/')),
                None => return Held::Outside,
            },
            None => Path::new(given).to_path_buf(),
        };
        if path.is_absolute() {
            return path
                .strip_prefix(base)
                .map_or(Held::Outside, |rest| held_below(rest, Held::Everything));
        }
        held_below(&path, Held::Outside)
    }
}

/// What a path from the cache directory comes to; `nothing` when it names no
/// entry.
fn held_below(path: &Path, nothing: Held) -> Held {
    let mut names = path.components().filter_map(|part| match part {
        Component::Normal(name) => name.to_str(),
        _ => None,
    });
    match (names.next(), names.next()) {
        (Some(name), None) => Held::Entry(name.to_string()),
        (Some(name), Some(_)) => Held::Within(name.to_string()),
        (None, _) => nothing,
    }
}

/// Why `entry` cannot be used, if it cannot.
fn unusable(entry: &str) -> Option<&'static str> {
    if entry.starts_with('~') && entry != "~" && !entry.starts_with("~/") {
        return Some("starts with ~ and a name, which is not understood: write the path out");
    }
    let path = Path::new(entry);
    if path.components().any(|part| part == Component::ParentDir) {
        return Some("has .. in it: name the entry in the cache directory, or give its full path");
    }
    let from_the_cache = !path.is_absolute() && !entry.starts_with('~');
    if from_the_cache
        && !path
            .components()
            .any(|part| matches!(part, Component::Normal(_)))
    {
        return Some("names no entry of the cache directory");
    }
    None
}

/// Where the first entry that is the cache directory itself was written.
pub(crate) fn names_the_cache(held: &[(&Entry, Held)]) -> Option<&'static str> {
    held.iter()
        .find(|(_, held)| *held == Held::Everything)
        .map(|(entry, _)| entry.origin.says())
}

/// The top-level names the entries hold that are not spared already, each once,
/// with where it was first written.
pub(crate) fn names_to_add(held: &[(&Entry, Held)], already: &[String]) -> Vec<(String, Origin)> {
    let mut added: Vec<(String, Origin)> = Vec::new();
    for (entry, held) in held {
        if let Some(name) = held.entry() {
            if !already.iter().any(|known| known == name)
                && !added.iter().any(|(known, _)| known == name)
            {
                added.push((name.to_string(), entry.origin));
            }
        }
    }
    added
}

/// One line for each place the list was written, naming what it kept: the added
/// names that are in the cache. A mistyped name is in none, so it says nothing.
fn kept_lines(added: &[(String, Origin)], spared: &[String]) -> Vec<String> {
    [Origin::Flag, Origin::Env]
        .into_iter()
        .filter_map(|origin| {
            let names: Vec<&str> = added
                .iter()
                .filter(|(name, from)| *from == origin && spared.contains(name))
                .map(|(name, _)| name.as_str())
                .collect();
            (!names.is_empty())
                .then(|| format!("Kept because of {}: {}", origin.says(), names.join(", ")))
        })
        .collect()
}

pub(crate) fn say_kept(added: &[(String, Origin)], spared: &[String]) {
    for line in kept_lines(added, spared) {
        output::skip(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(flag: &[&str], env: Option<&str>) -> List {
        let flag: Vec<String> = flag.iter().map(std::string::ToString::to_string).collect();
        List::parse(&flag, env)
    }

    fn given(list: &List) -> Vec<(&str, Origin)> {
        list.entries
            .iter()
            .map(|entry| (entry.given.as_str(), entry.origin))
            .collect()
    }

    fn name(entry: &str) -> Held {
        Held::Entry(entry.to_string())
    }

    fn within(entry: &str) -> Held {
        Held::Within(entry.to_string())
    }

    fn held(entry: &str, home: Option<&str>) -> Held {
        let list = parse(&[], Some(entry));
        let entry = list
            .entries
            .first()
            .unwrap_or_else(|| panic!("{entry} cannot be used"));
        entry.held(Path::new("/home/u/.cache"), home.map(Path::new))
    }

    #[test]
    fn test_entries_are_separated_by_colons_and_an_empty_piece_is_nothing() {
        let list = parse(&["a:b", "c"], Some("d::e:"));
        assert_eq!(
            given(&list),
            [
                ("a", Origin::Flag),
                ("b", Origin::Flag),
                ("c", Origin::Flag),
                ("d", Origin::Env),
                ("e", Origin::Env),
            ]
        );
        assert_eq!(list.problem(), None);
        assert_eq!(parse(&[""], Some("::")), List::default());
    }

    #[test]
    fn test_what_cannot_be_understood_is_a_problem_that_names_it() {
        for entry in [
            "../Documents",
            "a/../b",
            "/home/u/.cache/../.ssh",
            "~/../x",
            "~bob/x",
            ".",
            "./",
        ] {
            let list = parse(&[], Some(entry));
            assert!(list.entries.is_empty(), "{entry} was taken");
            let said = list
                .problem()
                .unwrap_or_else(|| panic!("{entry} was not refused"));
            assert!(said.starts_with("OXICLEAN_KEEP: "), "{said}");
            assert!(said.contains(entry), "{said}");
        }
        let said = parse(&["../x"], None).problem().unwrap();
        assert!(said.starts_with("--keep: "), "{said}");
    }

    #[test]
    fn test_dots_that_are_not_parents_are_fine() {
        for entry in ["..cache", "a..b", ".hidden", "...", "a/.b/c.."] {
            let list = parse(&[], Some(entry));
            assert_eq!(list.problem(), None, "{entry}");
            assert_eq!(list.entries.len(), 1, "{entry}");
        }
    }

    #[test]
    fn test_a_name_or_a_path_keeps_the_top_level_entry_it_lies_in() {
        for entry in [
            "mozilla",
            "mozilla/",
            "./mozilla",
            "mozilla/.",
            "/home/u/.cache/mozilla",
            "/home/u/.cache/mozilla/",
            "~/.cache/mozilla",
            "~//.cache/mozilla",
        ] {
            assert_eq!(held(entry, Some("/home/u")), name("mozilla"), "{entry}");
        }
        for entry in [
            "mozilla/firefox",
            "./mozilla/firefox/profile",
            "mozilla//a/",
            "/home/u/.cache/mozilla/firefox",
            "~/.cache/mozilla/firefox",
        ] {
            assert_eq!(held(entry, Some("/home/u")), within("mozilla"), "{entry}");
        }
    }

    #[test]
    fn test_the_cache_directory_itself_is_everything_and_the_rest_is_outside() {
        for entry in ["/home/u/.cache", "/home/u/.cache/", "~/.cache"] {
            assert_eq!(held(entry, Some("/home/u")), Held::Everything, "{entry}");
        }
        for entry in [
            "/home/u/.cache2/mozilla",
            "/home/u/mozilla",
            "/elsewhere/.cache/mozilla",
            "~/Documents",
            "~/.cachemozilla",
            "~",
            "/",
        ] {
            assert_eq!(held(entry, Some("/home/u")), Held::Outside, "{entry}");
        }
        assert_eq!(held("~/.cache/mozilla", None), Held::Outside);
    }

    #[test]
    fn test_only_what_is_not_spared_already_is_added_once_and_said_if_there() {
        let list = parse(
            &["mozilla", "huggingface"],
            Some("mozilla:chromium:~/Documents:chromium/x:mistyped"),
        );
        let asked = list.held(Path::new("/home/u/.cache"), Some(Path::new("/home/u")));
        assert_eq!(names_the_cache(&asked), None);
        let added = names_to_add(&asked, &["huggingface".to_string()]);
        assert_eq!(
            added,
            [
                ("mozilla".to_string(), Origin::Flag),
                ("chromium".to_string(), Origin::Env),
                ("mistyped".to_string(), Origin::Env),
            ]
        );

        let spared = ["mozilla", "chromium", "huggingface"].map(String::from);
        assert_eq!(
            kept_lines(&added, &spared),
            [
                "Kept because of --keep: mozilla",
                "Kept because of OXICLEAN_KEEP: chromium",
            ]
        );
        assert!(
            kept_lines(&added, &[]).is_empty(),
            "{:?}",
            kept_lines(&added, &[])
        );
    }

    #[test]
    fn test_the_cache_directory_itself_is_noticed_with_its_origin() {
        for (flag, env, expected) in [
            (&[][..], Some("mozilla:~/.cache"), Some("OXICLEAN_KEEP")),
            (&["/home/u/.cache"][..], None, Some("--keep")),
            (&["mozilla"][..], Some("chromium"), None),
        ] {
            let list = parse(flag, env);
            let asked = list.held(Path::new("/home/u/.cache"), Some(Path::new("/home/u")));
            assert_eq!(names_the_cache(&asked), expected);
        }
    }
}
