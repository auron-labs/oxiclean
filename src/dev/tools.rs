//! Single-cache tools: gh, mise, ccache, cargo, go (modules and build caches), golangci-lint, gem,
//! composer, gradle and maven.

use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::paths::{env_path_list, locate, tool_home, Paths, Probe};
use super::scope::Ctx;
use super::{Busy, DevCache, Kind, Owner, OwnerEnv, Plan, Planned, Tool};
use crate::process::ProcessMatcher;
use crate::removal::MeasuredContents;
use crate::{exec, output, removal, roots};

pub(super) static GH: Tool = Tool {
    name: "gh",
    skip_name: "gh",
    note: "safe",
    redownload: false,
    busy: Some(Busy {
        names: &["gh"],
        argv: &[],
        under_roots: false,
    }),
    kind: Kind::Owner(
        || roots::xdg_cache_join("gh").map(|path| vec![path]),
        Owner {
            programs: &["gh"],
            args: &["config", "clear-cache"],
            env: &[OwnerEnv::ParentOfRoot("XDG_CACHE_HOME")],
        },
    ),
};

pub(super) static MISE: Tool = Tool {
    name: "mise",
    skip_name: "mise",
    note: "safe",
    redownload: false,
    busy: Some(Busy {
        names: &["mise"],
        argv: &[],
        under_roots: false,
    }),
    kind: Kind::Remove(|| {
        locate(
            Some("MISE_CACHE_DIR"),
            Some(Probe::single("mise", &["cache", "path"])),
            roots::xdg_cache_join("mise"),
        )
    }),
};

/// Install directories of tool versions no tracked mise config or stub selects.
///
/// A tool with a linked install is left out: mise only points at files another
/// installer owns (its Rust versions are links to `$CARGO_HOME/bin`, and
/// pruning one uninstalls the rustup toolchain).
fn mise_unused_plan() -> Option<Plan> {
    let output = exec::capture_user("mise", &["ls", "--prunable", "--json"], exec::OWNER_TIMEOUT)?;
    let mut tools = parse_mise_prunable(&output)?;
    tools.retain(|(_, installs)| !installs.iter().any(|path| path.is_symlink()));
    let (targets, installs): (Vec<_>, Vec<_>) = tools.into_iter().unzip();
    Some(Plan {
        roots: installs.concat(),
        reclaimable: None,
        targets,
    })
}

/// Each tool with prunable versions, and where those are installed.
fn parse_mise_prunable(output: &str) -> Option<Vec<(String, Vec<PathBuf>)>> {
    let tools: serde_json::Map<String, serde_json::Value> = serde_json::from_str(output).ok()?;
    let mut prunable = Vec::new();
    for (tool, versions) in tools {
        let mut paths = Vec::new();
        for version in versions.as_array()? {
            if version.get("installed")?.as_bool()? {
                let path = PathBuf::from(version.get("install_path")?.as_str()?);
                if !path.is_absolute() {
                    return None;
                }
                paths.push(path);
            }
        }
        if !paths.is_empty() {
            prunable.push((tool, paths));
        }
    }
    Some(prunable)
}

pub(super) static MISE_UNUSED: Tool = Tool {
    name: "mise unused versions",
    skip_name: "mise",
    note: "mise prune",
    redownload: false,
    busy: None,
    kind: Kind::Planned(Planned {
        plan: mise_unused_plan,
        owner: Owner {
            programs: &["mise"],
            args: &["prune", "--tools"],
            env: &[OwnerEnv::Set("MISE_YES", "1")],
        },
        // Installed versions live in mise's data directory, not a cache.
        cache: || None,
    }),
};

/// Parse ccache's complete `--show-config` report and retain its effective
/// cache directory. The source prefix identifies each setting as ccache output
/// rather than a bare path emitted by an error message.
fn parse_ccache_cache_dir(output: &str) -> Option<Vec<PathBuf>> {
    let mut cache_dir = None;
    for line in output.lines() {
        let (source, setting) = line.split_once(") ")?;
        if source.len() == 1 || !source.starts_with('(') {
            return None;
        }
        let (key, value) = setting.split_once(" = ")?;
        if key.is_empty() {
            return None;
        }
        if key == "cache_dir" {
            let path = (!value.is_empty()).then(|| PathBuf::from(value))?;
            if cache_dir.replace(path).is_some() {
                return None;
            }
        }
    }
    cache_dir.map(|path| vec![path])
}

pub(super) static CCACHE: Tool = Tool {
    name: "ccache",
    skip_name: "ccache",
    note: "empties the compile cache; next build recompiles",
    redownload: true,
    busy: None,
    kind: Kind::Owner(
        || {
            locate(
                Some("CCACHE_DIR"),
                Some(Probe {
                    program: "ccache",
                    args: &["--show-config"],
                    parse: parse_ccache_cache_dir,
                }),
                roots::xdg_cache_join("ccache"),
            )
        },
        Owner {
            programs: &["ccache"],
            args: &["-C"],
            env: &[],
        },
    ),
};

const CARGO_BUSY: Busy = Busy {
    names: &[
        "cargo",
        "rustc",
        "rustdoc",
        "rust-analyzer",
        "clippy-driver",
        "cargo-nextest",
    ],
    argv: &[],
    under_roots: false,
};

/// A directory inside the cargo home. Never the home itself: `bin/` holds
/// installed tools and `registry/index` and credentials are not caches.
fn cargo_dir(suffix: &str) -> Option<Vec<PathBuf>> {
    tool_home("CARGO_HOME", ".cargo").map(|home| vec![home.join(suffix)])
}

pub(super) static CARGO_REGISTRY_SRC: Tool = Tool {
    name: "cargo registry/src",
    skip_name: "cargo",
    note: "re-extract; offline/IDE impact",
    redownload: true,
    busy: Some(CARGO_BUSY),
    kind: Kind::Remove(|| cargo_dir("registry/src")),
};

pub(super) static CARGO_GIT_CHECKOUTS: Tool = Tool {
    name: "cargo git/checkouts",
    skip_name: "cargo",
    note: "re-extract; offline/IDE impact",
    redownload: true,
    busy: Some(CARGO_BUSY),
    kind: Kind::Remove(|| cargo_dir("git/checkouts")),
};

pub(super) static CARGO_REGISTRY_CACHE: Tool = Tool {
    name: "cargo registry/cache",
    skip_name: "cargo",
    note: "re-download on next build",
    redownload: true,
    busy: Some(CARGO_BUSY),
    kind: Kind::Remove(|| cargo_dir("registry/cache")),
};

pub(super) static CARGO_GIT_DB: Tool = Tool {
    name: "cargo git/db",
    skip_name: "cargo",
    note: "re-download on next build",
    redownload: true,
    busy: Some(CARGO_BUSY),
    kind: Kind::Remove(|| cargo_dir("git/db")),
};

fn go_modcache() -> Option<Vec<PathBuf>> {
    if roots::env_path("GOMODCACHE").is_none() {
        // Go downloads modules under the first GOPATH entry only.
        if let Some(gopath) = env_path_list("GOPATH") {
            return Some(vec![gopath[0].join("pkg/mod")]);
        }
    }
    locate(
        Some("GOMODCACHE"),
        Some(Probe::single("go", &["env", "GOMODCACHE"])),
        roots::home_join("go/pkg/mod"),
    )
}

pub(super) static GO: Tool = Tool {
    name: "go modules",
    skip_name: "go",
    note: "re-download on next build",
    redownload: true,
    busy: None,
    kind: Kind::Owner(
        go_modcache,
        Owner {
            programs: &["go"],
            args: &["clean", "-modcache"],
            env: &[],
        },
    ),
};

fn go_build_cache() -> Option<Vec<PathBuf>> {
    locate(
        Some("GOCACHE"),
        Some(Probe::single("go", &["env", "GOCACHE"])),
        roots::xdg_cache_join("go-build"),
    )
}

pub(super) static GO_BUILD: Tool = Tool {
    name: "go build cache",
    skip_name: "go",
    note: "safe",
    redownload: false,
    // A running build limits the cleanup instead of blocking it.
    busy: None,
    kind: Kind::GoBuild(go_build_cache),
};

/// The default build cache while `GOCACHE` points elsewhere. Go commands
/// started without that setting, such as from a service, still fill it.
fn default_go_build_cache() -> Option<Vec<PathBuf>> {
    let mut default = vec![roots::xdg_cache_join("go-build")?];
    let configured = go_build_cache()?;
    default.retain(|path| !configured.contains(path));
    Some(default)
}

pub(super) static GO_BUILD_DEFAULT: Tool = Tool {
    name: "go build cache (default)",
    skip_name: "go",
    note: "safe",
    redownload: false,
    busy: None,
    kind: Kind::GoBuild(default_go_build_cache),
};

const GO_CLEAN_CACHE: Owner = Owner {
    programs: &["go"],
    args: &["clean", "-cache"],
    env: &[OwnerEnv::Root("GOCACHE")],
};

/// How long an entry must be unused to be removed while Go may be running. Go
/// updates an entry's modification time when it uses it, at most once an hour,
/// and itself removes entries that way during other builds after five days.
const GO_BUILD_IDLE: Duration = Duration::from_secs(24 * 60 * 60);

/// Clear the whole cache while no Go command runs, else only idle entries.
pub(super) fn clean_go_build(c: &DevCache, ctx: &Ctx, paths: Paths) -> u64 {
    let go = ProcessMatcher {
        names: &["go"],
        argv: &[],
        under: &[],
    };
    if ctx.running(&go) != Some(false) {
        output::skip(&format!(
            "{} is in use — removing only entries unused for {} hours",
            c.name,
            GO_BUILD_IDLE.as_secs() / 3600
        ));
        return c
            .roots
            .iter()
            .map(|root| remove_idle_go_entries(root, ctx))
            .sum();
    }
    match GO_CLEAN_CACHE.program() {
        Some(program) => GO_CLEAN_CACHE.run(program, &[], c, ctx, paths()),
        None => c.roots.iter().map(|root| removal::rm_contents(root)).sum(),
    }
}

/// Entries are the `-a` and `-d` children of the cache's `00` to `ff`
/// directories; everything else, such as the fuzzing corpus, is left alone.
fn idle_go_entry(name: &OsStr, metadata: &Metadata, now: SystemTime) -> bool {
    let name = name.as_encoded_bytes();
    (name.ends_with(b"-a") || name.ends_with(b"-d"))
        && metadata
            .modified()
            .is_ok_and(|used| removal::is_stale(now, used, GO_BUILD_IDLE))
}

fn remove_idle_go_entries(root: &Path, ctx: &Ctx) -> u64 {
    let Ok(buckets) = fs::read_dir(root) else {
        return 0;
    };
    buckets
        .flatten()
        .filter(|bucket| {
            let name = bucket.file_name();
            name.len() == 2 && name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
        })
        .filter_map(|bucket| {
            let idle = MeasuredContents::scan_selected_lenient(&bucket.path(), |name, metadata| {
                idle_go_entry(name, metadata, ctx.now)
            })
            .ok()?;
            // Checked again per entry: a build may have picked one up since.
            Some(idle.remove_selected(|path, metadata| {
                idle_go_entry(path.file_name().unwrap_or_default(), metadata, ctx.now)
            }))
        })
        .sum()
}

pub(super) static GOLANGCI_LINT: Tool = Tool {
    name: "golangci-lint",
    skip_name: "golangci-lint",
    note: "safe",
    redownload: false,
    busy: Some(Busy {
        names: &["golangci-lint"],
        argv: &[],
        under_roots: false,
    }),
    kind: Kind::Remove(|| {
        locate(
            Some("GOLANGCI_LINT_CACHE"),
            None,
            roots::xdg_cache_join("golangci-lint"),
        )
    }),
};

/// `gem cleanup` walks every gem directory and removes old versions, so the
/// roots hold installed gems and the row cannot be sized.
fn gem_paths() -> Option<Vec<PathBuf>> {
    env_path_list("GEM_PATH").or_else(|| {
        exec::capture_user("gem", &["env", "path"], exec::PROBE_TIMEOUT)
            .and_then(|output| super::paths::parse_path_list(&output))
    })
}

/// A project whose `Gemfile.lock` names a removed version needs
/// `bundle install` again.
pub(super) static GEM: Tool = Tool {
    name: "ruby gems (old versions)",
    skip_name: "gem",
    note: "old versions; locked projects need bundle install",
    redownload: true,
    busy: None,
    kind: Kind::Unsized {
        paths: gem_paths,
        owner: Owner {
            programs: &["gem"],
            args: &["cleanup"],
            env: &[],
        },
        shallow_only: false,
    },
};

const COMPOSER_CACHE_SETTINGS: [&str; 4] = [
    "cache-dir",
    "cache-files-dir",
    "cache-repo-dir",
    "cache-vcs-dir",
];

/// Composer's `--absolute` output retains the configured expression followed
/// by its resolved path for values derived from `cache-dir`.
fn parse_composer_cache_value(value: &str) -> Option<PathBuf> {
    let path = if value.starts_with('{') {
        value.rsplit_once(" (")?.1.strip_suffix(')')?
    } else {
        value
    };
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// Parse all paths affected by `composer clear-cache`. A partial report could
/// hide a separately configured cache subdirectory, so require every setting.
fn parse_composer_cache_paths(output: &str) -> Option<Vec<PathBuf>> {
    let mut paths: [Option<PathBuf>; 4] = [None, None, None, None];
    for line in output.lines() {
        let (key, value) = line.strip_prefix('[')?.split_once("] ")?;
        let Some(index) = COMPOSER_CACHE_SETTINGS
            .iter()
            .position(|expected| key == *expected)
        else {
            continue;
        };
        if paths[index]
            .replace(parse_composer_cache_value(value)?)
            .is_some()
        {
            return None;
        }
    }
    paths.into_iter().collect()
}

fn composer_has_project_config() -> bool {
    roots::env_path("COMPOSER").is_some_and(|path| path.is_file())
        || Path::new("composer.json").is_file()
}

fn composer_cache() -> Option<Vec<PathBuf>> {
    let args: &[&str] = if composer_has_project_config() {
        &["config", "--list", "--absolute", "--no-interaction"]
    } else {
        &[
            "config",
            "--global",
            "--list",
            "--absolute",
            "--no-interaction",
        ]
    };
    locate(
        None,
        Some(Probe {
            program: "composer",
            args,
            parse: parse_composer_cache_paths,
        }),
        // Used only by `protected_user_cache_paths`: the row itself exists
        // only while composer is installed and reports its paths.
        roots::xdg_cache_join("composer"),
    )
}

pub(super) static COMPOSER: Tool = Tool {
    name: "composer",
    skip_name: "composer",
    note: "safe",
    redownload: false,
    busy: None,
    kind: Kind::Owner(
        composer_cache,
        Owner {
            programs: &["composer"],
            args: &["clear-cache", "--no-interaction"],
            env: &[],
        },
    ),
};

const GRADLE_BUSY: Busy = Busy {
    names: &["gradle"],
    argv: &["org.gradle.launcher.daemon.bootstrap.GradleDaemon"],
    under_roots: false,
};

fn gradle_dir(suffix: &str) -> Option<Vec<PathBuf>> {
    tool_home("GRADLE_USER_HOME", ".gradle").map(|home| vec![home.join(suffix)])
}

pub(super) static GRADLE_BUILD_CACHE: Tool = Tool {
    name: "gradle build cache",
    skip_name: "gradle",
    note: "safe",
    redownload: false,
    busy: Some(GRADLE_BUSY),
    kind: Kind::Remove(|| gradle_dir("caches/build-cache-1")),
};

pub(super) static GRADLE_DEPENDENCIES: Tool = Tool {
    name: "gradle dependencies",
    skip_name: "gradle",
    note: "re-download on next build",
    redownload: true,
    busy: Some(GRADLE_BUSY),
    kind: Kind::Remove(|| gradle_dir("caches/modules-2")),
};

pub(super) static MAVEN: Tool = Tool {
    name: "maven (.m2)",
    skip_name: "maven",
    note: "re-download on next build; what was installed here is kept",
    redownload: true,
    busy: None,
    kind: Kind::Maven(|| roots::home_join(".m2/repository").map(|path| vec![path])),
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev::scope::Ctx;
    use crate::test_support::{block, isolated};
    use std::fs;

    #[test]
    fn mise_prunable_lists_installed_versions_only() {
        assert_eq!(
            parse_mise_prunable(
                r#"{"zig":[{"version":"0.16.0","install_path":"/h/.local/share/mise/installs/zig/0.16.0","installed":true,"active":false}],
                    "node":[{"version":"20","install_path":"/h/node/20","installed":false,"active":false}]}"#
            ),
            Some(vec![(
                "zig".to_owned(),
                vec![PathBuf::from("/h/.local/share/mise/installs/zig/0.16.0")]
            )])
        );
        assert_eq!(parse_mise_prunable("{}"), Some(Vec::new()));
        assert!(
            parse_mise_prunable(r#"{"zig":[{"install_path":"zig","installed":true}]}"#).is_none()
        );
        assert!(parse_mise_prunable("mise ERROR").is_none());
    }

    #[test]
    fn a_gopath_list_names_one_module_cache() {
        let Some(root) = isolated(
            concat!(module_path!(), "::a_gopath_list_names_one_module_cache"),
            "",
            |root| {
                let list = std::env::join_paths([root.join("one"), root.join("two")]).unwrap();
                vec![("GOPATH", list)]
            },
        ) else {
            return;
        };
        assert_eq!(go_modcache(), Some(vec![root.join("one/pkg/mod")]));
    }

    #[test]
    fn ccache_config_must_be_complete_and_name_one_cache_dir() {
        let output = "(default) base_dir = \n(/home/u/.config/ccache/ccache.conf) cache_dir = /cache/ccache\n(default) max_size = 5.0 GB";
        assert_eq!(
            parse_ccache_cache_dir(output),
            Some(vec![PathBuf::from("/cache/ccache")])
        );
        assert_eq!(parse_ccache_cache_dir("(default) max_size = 5.0 GB"), None);
        assert_eq!(parse_ccache_cache_dir("cache_dir = /cache/ccache"), None);
        assert_eq!(
            parse_ccache_cache_dir(
                "(default) cache_dir = /cache/one\n(default) cache_dir = /cache/two"
            ),
            None
        );
    }

    #[test]
    fn composer_config_must_name_every_cache_path_once() {
        let output = "[cache-dir] /cache/base\n[cache-files-dir] {$cache-dir}/files (/cache/files)\n[cache-repo-dir] /cache/repo\n[cache-vcs-dir] {$cache-dir}/vcs (/cache/vcs)\n[home] /home/u/.config/composer";
        assert_eq!(
            parse_composer_cache_paths(output),
            Some(vec![
                PathBuf::from("/cache/base"),
                PathBuf::from("/cache/files"),
                PathBuf::from("/cache/repo"),
                PathBuf::from("/cache/vcs"),
            ])
        );
        for incomplete in [
            "[cache-dir] /cache/base\n[cache-files-dir] /cache/files\n[cache-repo-dir] /cache/repo",
            "[cache-dir] /cache/base\n[cache-dir] /cache/other\n[cache-files-dir] /cache/files\n[cache-repo-dir] /cache/repo\n[cache-vcs-dir] /cache/vcs",
            "[cache-dir] /cache/base\n[cache-files-dir] {$cache-dir}/files\n[cache-repo-dir] /cache/repo\n[cache-vcs-dir] /cache/vcs",
        ] {
            assert_eq!(parse_composer_cache_paths(incomplete), None, "{incomplete}");
        }
    }

    /// Cargo's rows cover only the four cache directories of the cargo home,
    /// whether it is the default, relocated, or (invalid: relative) unusable.
    #[test]
    fn cargo_rows_never_reach_installed_tools() {
        for mode in ["fallback", "custom", "invalid"] {
            let Some(base) = isolated(
                concat!(module_path!(), "::cargo_rows_never_reach_installed_tools"),
                mode,
                |base| {
                    fs::create_dir_all(base.join("home")).unwrap();
                    let mut envs = vec![
                        ("HOME", base.join("home").into()),
                        ("CARGO_UNIT_MODE", mode.into()),
                    ];
                    match mode {
                        "custom" => envs.push(("CARGO_HOME", base.join("configured-cargo").into())),
                        "invalid" => envs.push(("CARGO_HOME", "relative-cargo".into())),
                        _ => {}
                    }
                    envs
                },
            ) else {
                continue;
            };
            let fallback = base.join("home/.cargo");
            let configured = base.join("configured-cargo");
            let (cargo_home, other_home) = if mode == "custom" {
                (&configured, &fallback)
            } else {
                (&fallback, &configured)
            };
            let targets = [
                (&CARGO_REGISTRY_SRC, "registry/src", "source"),
                (&CARGO_GIT_CHECKOUTS, "git/checkouts", "checkout"),
                (&CARGO_REGISTRY_CACHE, "registry/cache", "archive"),
                (&CARGO_GIT_DB, "git/db", "database"),
            ];
            let preserved = [
                "bin/installed-tool",
                "config.toml",
                "credentials.toml",
                "registry/index/github/index",
                "toolchains/stable/bin/rustc",
            ];
            for root in [cargo_home, other_home] {
                for (_, suffix, file) in targets {
                    let path = root.join(suffix).join(file);
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    fs::write(path, b"cache").unwrap();
                }
                for suffix in preserved {
                    let path = root.join(suffix);
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    fs::write(path, b"keep").unwrap();
                }
            }

            let mut ctx = Ctx::new(true, |_| Some(false));
            let mut rows: Vec<_> = targets
                .iter()
                .filter_map(|(tool, _, _)| tool.kind.scan(tool, &ctx).pop())
                .collect();
            if mode == "invalid" {
                assert!(rows.is_empty());
                continue;
            }
            assert_eq!(rows.len(), 4);
            for (row, (_, suffix, _)) in rows.iter().zip(targets) {
                assert_eq!(
                    row.action_roots,
                    [fs::canonicalize(cargo_home.join(suffix)).unwrap()]
                );
            }

            ctx.running = |_| Some(true);
            assert_eq!(
                rows.iter_mut()
                    .map(|r| crate::dev::clean_row(r, &ctx))
                    .sum::<u64>(),
                0
            );
            ctx.running = |_| Some(false);
            for row in &mut rows {
                assert_eq!(crate::dev::clean_row(row, &ctx), block());
            }
            for (_, suffix, file) in targets {
                assert!(!cargo_home.join(suffix).join(file).exists());
                assert!(other_home.join(suffix).join(file).exists());
            }
            for suffix in preserved {
                assert!(cargo_home.join(suffix).exists(), "removed {suffix}");
            }
        }
    }

    /// The gradle rows follow `GRADLE_USER_HOME` and leave the rest of the
    /// gradle home (wrapper distributions, JDKs, transforms, properties) alone.
    #[test]
    fn gradle_rows_follow_the_gradle_home_and_stay_inside_two_caches() {
        for relocated in [false, true] {
            let Some(base) = isolated(
                concat!(
                    module_path!(),
                    "::gradle_rows_follow_the_gradle_home_and_stay_inside_two_caches"
                ),
                if relocated { "relocated" } else { "default" },
                |base| {
                    fs::create_dir_all(base.join("home")).unwrap();
                    let mut envs = vec![("HOME", base.join("home").into())];
                    if relocated {
                        envs.push(("GRADLE_USER_HOME", base.join("relocated-gradle").into()));
                    }
                    envs
                },
            ) else {
                continue;
            };
            let gradle_home = if relocated {
                base.join("relocated-gradle")
            } else {
                base.join("home/.gradle")
            };
            for (suffix, contents) in [
                ("caches/build-cache-1/output", b"build".as_slice()),
                ("caches/modules-2/dependency", b"dependency".as_slice()),
                ("caches/transforms-4/keep", b"transform".as_slice()),
                ("caches/jars-9/keep", b"jar".as_slice()),
                ("wrapper/dists/keep", b"wrapper".as_slice()),
                ("jdks/keep", b"jdk".as_slice()),
                ("gradle.properties", b"property".as_slice()),
            ] {
                let path = gradle_home.join(suffix);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, contents).unwrap();
            }

            let mut ctx = Ctx::new(false, |_| Some(false));
            let scan = |ctx: &Ctx| -> Vec<_> {
                [&GRADLE_BUILD_CACHE, &GRADLE_DEPENDENCIES]
                    .into_iter()
                    .filter_map(|tool| tool.kind.scan(tool, ctx).pop())
                    .collect()
            };
            let mut rows = scan(&ctx);
            assert_eq!(rows.len(), 2);
            assert_eq!(
                rows[0].action_roots,
                [fs::canonicalize(gradle_home.join("caches/build-cache-1")).unwrap()]
            );

            assert_eq!(crate::dev::clean_row(&mut rows[0], &ctx), block());
            assert_eq!(crate::dev::clean_row(&mut rows[1], &ctx), 0, "needs --deep");
            ctx.deep = true;
            let mut rows = scan(&ctx);
            assert_eq!(rows.len(), 1, "the build cache is already empty");
            assert_eq!(crate::dev::clean_row(&mut rows[0], &ctx), block());
            for kept in [
                "caches/transforms-4/keep",
                "caches/jars-9/keep",
                "wrapper/dists/keep",
                "jdks/keep",
                "gradle.properties",
            ] {
                assert!(gradle_home.join(kept).exists(), "removed {kept}");
            }
            assert!(!gradle_home.join("caches/modules-2/dependency").exists());
        }
    }

    /// mise's cache is emptied in place and gh's by its own command, but only
    /// while the tool is idle; a busy or unreadable process table frees nothing.
    #[test]
    fn a_go_build_cache_in_use_loses_only_idle_entries() {
        let Some(base) = isolated(
            concat!(
                module_path!(),
                "::a_go_build_cache_in_use_loses_only_idle_entries"
            ),
            "",
            |base| {
                fs::create_dir_all(base.join("home")).unwrap();
                fs::create_dir_all(base.join("bin")).unwrap();
                vec![
                    ("HOME", base.join("home").into()),
                    ("PATH", base.join("bin").into()),
                    ("GOCACHE", base.join("go-cache").into()),
                ]
            },
        ) else {
            return;
        };
        let configured = base.join("go-cache");
        let default = base.join("home/.cache/go-build");
        let hour = Duration::from_secs(60 * 60);
        let mut ctx = Ctx::new(false, |_| Some(true));

        type Running = fn(&ProcessMatcher<'_>) -> Option<bool>;
        for running in [(|_| Some(true)) as Running, |_| None] {
            ctx.running = running;
            for (tool, root) in [(&GO_BUILD, &configured), (&GO_BUILD_DEFAULT, &default)] {
                for (path, idle) in [
                    ("0a/1-a", 25),
                    ("0a/1-d", 25),
                    ("ff/2-d", 23),
                    ("0a/notes", 25),
                    ("fuzz/corpus-d", 25),
                    ("trim.txt", 25),
                ] {
                    let path = root.join(path);
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    fs::write(&path, b"entry").unwrap();
                    fs::File::open(&path)
                        .unwrap()
                        .set_modified(ctx.now - hour * idle)
                        .unwrap();
                }
                let mut row = tool.kind.scan(tool, &ctx).pop().expect("row scanned");
                assert_eq!(row.size, 6 * block());
                assert_eq!(crate::dev::clean_row(&mut row, &ctx), 2 * block());
                assert!(!root.join("0a/1-a").exists() && !root.join("0a/1-d").exists());
                for kept in ["ff/2-d", "0a/notes", "fuzz/corpus-d", "trim.txt"] {
                    assert!(root.join(kept).exists(), "removed {kept}");
                }
            }
        }

        ctx.running = |_| Some(false);
        let mut row = GO_BUILD.kind.scan(&GO_BUILD, &ctx).pop().unwrap();
        assert_eq!(crate::dev::clean_row(&mut row, &ctx), 4 * block());
        assert!(!configured.join("ff").exists());
    }

    #[test]
    fn the_default_go_build_cache_is_listed_once() {
        let Some(base) = isolated(
            concat!(
                module_path!(),
                "::the_default_go_build_cache_is_listed_once"
            ),
            "",
            |base| {
                let home = base.join("home");
                fs::create_dir_all(home.join(".cache/go-build/00")).unwrap();
                fs::write(home.join(".cache/go-build/00/1-d"), b"entry").unwrap();
                fs::create_dir_all(base.join("bin")).unwrap();
                vec![("HOME", home.into()), ("PATH", base.join("bin").into())]
            },
        ) else {
            return;
        };
        let _ = base;
        let ctx = Ctx::new(false, |_| Some(false));
        assert_eq!(GO_BUILD.kind.scan(&GO_BUILD, &ctx).len(), 1);
        assert!(GO_BUILD_DEFAULT
            .kind
            .scan(&GO_BUILD_DEFAULT, &ctx)
            .is_empty());
    }

    #[test]
    fn mise_and_gh_caches_are_cleaned_only_while_the_tools_are_idle() {
        let Some(base) = isolated(
            concat!(
                module_path!(),
                "::mise_and_gh_caches_are_cleaned_only_while_the_tools_are_idle"
            ),
            "",
            |base| {
                fs::create_dir_all(base.join("home")).unwrap();
                crate::test_support::write_executable(
                    &base.join("bin/gh"),
                    "#!/bin/sh\n[ \"$*\" = 'config clear-cache' ] || exit 8\n[ -e \"$XDG_CACHE_HOME/gh-fails\" ] && exit 7\n/bin/rm -f \"$XDG_CACHE_HOME/gh/entry\"\n",
                );
                vec![
                    ("HOME", base.join("home").into()),
                    ("PATH", base.join("bin").into()),
                    ("XDG_CACHE_HOME", base.join("xdg").into()),
                    ("MISE_CACHE_DIR", base.join("mise-cache").into()),
                ]
            },
        ) else {
            return;
        };
        let mise_entry = base.join("mise-cache/download");
        let gh_entry = base.join("xdg/gh/entry");
        for entry in [&mise_entry, &gh_entry] {
            fs::create_dir_all(entry.parent().unwrap()).unwrap();
            fs::write(entry, b"cache").unwrap();
        }
        let scan = |ctx: &Ctx| {
            [&MISE, &GH].map(|tool| tool.kind.scan(tool, ctx).pop().expect("row scanned"))
        };

        type Running = fn(&crate::process::ProcessMatcher<'_>) -> Option<bool>;
        let mut ctx = Ctx::new(false, |_| Some(true));
        for running in [(|_| Some(true)) as Running, |_| None] {
            ctx.running = running;
            for mut row in scan(&ctx) {
                assert_eq!(crate::dev::clean_row(&mut row, &ctx), 0);
            }
            assert!(mise_entry.exists() && gh_entry.exists());
        }

        ctx.running = |_| Some(false);
        let failing = base.join("xdg/gh-fails");
        fs::write(&failing, b"").unwrap();
        let [_, mut gh] = scan(&ctx);
        assert_eq!(crate::dev::clean_row(&mut gh, &ctx), 0);
        assert!(gh_entry.exists(), "a failed owner leaves the cache alone");
        fs::remove_file(&failing).unwrap();

        let [mut mise, mut gh] = scan(&ctx);
        assert_eq!(crate::dev::clean_row(&mut mise, &ctx), block());
        assert!(!mise_entry.exists());
        assert!(base.join("mise-cache").is_dir(), "the cache root is kept");
        crate::dev::clean_row(&mut gh, &ctx);
        assert!(!gh_entry.exists());
    }
}
