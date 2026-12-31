//! The Node ecosystem: npm, npx, yarn, bun, corepack, pnpm, aube and deno.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::paths::{locate, tool_home, Probe};
use super::scope::{self, Ctx, Invocation, Sizing};
use super::{Busy, DevCache, Held, Kind, Owner, OwnerEnv, Plan, Planned, Tool};
use crate::removal::MeasuredContents;
use crate::{exec, roots};

const NO_PROMPT_VAR: &str = "COREPACK_ENABLE_DOWNLOAD_PROMPT";

/// Corepack-managed `pnpm`/`yarn` shims offer to download a missing release and
/// wait for an answer, which would hang a probe; answer "no".
fn corepack_no_prompt() -> (&'static str, &'static Path) {
    (NO_PROMPT_VAR, Path::new("0"))
}

const NO_PROMPT: OwnerEnv = OwnerEnv::Set(NO_PROMPT_VAR, "0");

const NPM_BUSY: Busy = Busy {
    names: &["npm", "npx"],
    argv: &[],
    under_roots: false,
};

fn npm_cache_root() -> Option<PathBuf> {
    locate(
        None,
        Some(Probe::single("npm", &["config", "get", "cache"])),
        roots::home_join(".npm"),
    )?
    .pop()
}

fn npm_cacache() -> Option<Vec<PathBuf>> {
    npm_cache_root().map(|root| vec![root.join("_cacache")])
}

pub(super) static NPM: Tool = Tool {
    name: "npm",
    skip_name: "npm",
    note: "re-download on next install",
    redownload: true,
    busy: Some(NPM_BUSY),
    kind: Kind::Remove(npm_cacache),
};

pub(super) static NPM_VERIFY: Tool = Tool {
    name: "npm cache verify",
    skip_name: "npm",
    note: "gc unreferenced",
    redownload: false,
    busy: Some(NPM_BUSY),
    kind: Kind::Unsized {
        paths: npm_cacache,
        owner: Owner {
            programs: &["npm"],
            args: &["cache", "verify"],
            env: &[],
        },
        shallow_only: true,
    },
};

pub(super) static NPM_LOGS: Tool = Tool {
    name: "npm logs",
    skip_name: "npm",
    note: "diagnostics",
    redownload: false,
    busy: Some(NPM_BUSY),
    kind: Kind::Remove(|| {
        locate(
            None,
            Some(Probe::single("npm", &["config", "get", "logs-dir"])),
            roots::home_join(".npm/_logs"),
        )
    }),
};

pub(super) static NPX: Tool = Tool {
    name: "npx",
    skip_name: "npm",
    note: "re-download on next run",
    redownload: true,
    busy: Some(Busy {
        under_roots: true,
        ..NPM_BUSY
    }),
    kind: Kind::Remove(|| npm_cache_root().map(|root| vec![root.join("_npx")])),
};

fn yarn_major_version(output: &str) -> Option<u64> {
    let version = output.trim();
    if version.is_empty() || version.lines().count() != 1 {
        return None;
    }
    version.split('.').next()?.parse().ok()
}

/// Yarn classic's cache directory, as `yarn cache dir` reports it.
pub(super) fn yarn_classic_paths() -> Option<PathBuf> {
    if let Some(path) = roots::env_path("YARN_CACHE_FOLDER") {
        return Some(path);
    }
    if !exec::which("yarn") || exec::is_inactive_mise_shim("yarn") {
        return roots::xdg_cache_join("yarn");
    }

    let probe = |args: &[&str]| {
        exec::capture_user_env("yarn", args, exec::PROBE_TIMEOUT, &[corepack_no_prompt()])
    };
    match probe(&["--version"])
        .as_deref()
        .and_then(yarn_major_version)
    {
        Some(1) => probe(&["cache", "dir"])
            .and_then(|output| exec::parse_single_path(&output))
            .filter(|path| path.is_absolute()),
        Some(_) => roots::xdg_cache_join("yarn"),
        None => None,
    }
}

pub(super) static YARN_CLASSIC: Tool = Tool {
    name: "yarn (classic)",
    skip_name: "yarn",
    note: "re-download on next install",
    redownload: true,
    busy: None,
    kind: Kind::Remove(|| yarn_classic_paths().map(|path| vec![path])),
};

pub(super) static YARN_BERRY: Tool = Tool {
    name: "yarn (berry)",
    skip_name: "yarn",
    note: "re-download on next install",
    redownload: true,
    busy: None,
    kind: Kind::Remove(|| {
        tool_home("YARN_GLOBAL_FOLDER", ".yarn/berry").map(|path| vec![path.join("cache")])
    }),
};

fn bun_cache() -> Option<Vec<PathBuf>> {
    locate(
        Some("BUN_INSTALL_CACHE_DIR"),
        Some(Probe::single("bun", &["pm", "cache"])),
        roots::home_join(".bun/install/cache"),
    )
}

pub(super) static BUN: Tool = Tool {
    name: "bun",
    skip_name: "bun",
    note: "re-download on next install",
    redownload: true,
    busy: None,
    kind: Kind::OwnerOrRemove(
        bun_cache,
        Owner {
            programs: &["bun"],
            args: &["pm", "cache", "rm"],
            env: &[OwnerEnv::Root("BUN_INSTALL_CACHE_DIR")],
        },
    ),
};

/// bun keeps every version it ever installed as `<name>@<version>@@@<n>`
/// (`@scope/<name>@...` for scoped packages), so a cache grows with each
/// upgrade. Removing superseded versions never forces a download for the
/// versions projects still resolve to, so the row is shallow; `--deep` clears
/// the whole cache through the `bun` row. Bun hardlinks cache files into
/// `node_modules`, so the space actually freed can be less than measured.
pub(super) static BUN_SUPERSEDED: Tool = Tool {
    name: "bun superseded versions",
    skip_name: "bun",
    note: "superseded versions",
    redownload: false,
    busy: Some(Busy {
        names: &["bun"],
        argv: &[],
        under_roots: false,
    }),
    kind: Kind::Superseded(bun_cache),
};

/// The package name and version of a `<name>@<version>@@@<n>` cache entry.
/// Entries of any other shape (metadata files, git or tarball sources) and
/// versions that are not semver are `None`, so they are never removed.
fn parse_bun_entry(name: &str) -> Option<(&str, semver::Version)> {
    let (head, counter) = name.rsplit_once("@@@")?;
    if counter.is_empty() || !counter.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (package, version) = head.rsplit_once('@')?;
    if package.is_empty() || package == "@" {
        return None;
    }
    Some((package, semver::Version::parse(version).ok()?))
}

/// Names of the entries of `dir` whose package has a newer cached version.
fn superseded_bun_entries(dir: &Path) -> std::io::Result<HashSet<OsString>> {
    let mut by_package: HashMap<String, Vec<(semver::Version, OsString)>> = HashMap::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let file_name = entry.file_name();
        let Some((package, version)) = file_name.to_str().and_then(parse_bun_entry) else {
            continue;
        };
        by_package
            .entry(package.to_string())
            .or_default()
            .push((version, file_name));
    }
    Ok(by_package
        .into_values()
        .flat_map(|versions| {
            let newest = versions.iter().map(|(version, _)| version).max().cloned();
            versions
                .into_iter()
                .filter(move |(version, _)| Some(version) < newest.as_ref())
                .map(|(_, name)| name)
        })
        .collect())
}

/// The cache root and its `@scope` directories, which hold the scoped
/// packages' entries.
fn bun_entry_dirs(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut dirs = vec![root.to_path_buf()];
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let is_scope = name
            .to_str()
            .and_then(|name| name.strip_prefix('@'))
            .is_some_and(|scope| !scope.contains('@'));
        if is_scope && entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

pub(super) fn scan_superseded(
    ctx: &Ctx,
    tool: &'static Tool,
    paths: Option<Vec<PathBuf>>,
) -> Option<DevCache> {
    let Some(roots) = paths.and_then(|paths| ctx.validate(paths)) else {
        ctx.warn(tool.name);
        return None;
    };
    let snapshots = (|| {
        let mut snapshots = Vec::new();
        for dir in bun_entry_dirs(roots.first()?).ok()? {
            let superseded = superseded_bun_entries(&dir).ok()?;
            snapshots.push(
                MeasuredContents::scan_selected(&dir, |name, _| superseded.contains(name)).ok()?,
            );
        }
        Some(snapshots)
    })();
    let Some(snapshots) = snapshots else {
        ctx.warn(tool.name);
        return None;
    };
    let size: u64 = snapshots.iter().map(MeasuredContents::bytes).sum();
    (size > 0).then(|| DevCache::new(tool, size, roots.clone(), roots, Held::Measured(snapshots)))
}

/// Removes only entries that are still superseded when they are reached, so a
/// newer version that has since disappeared keeps its older sibling.
pub(super) fn clean_superseded(c: &mut DevCache, ctx: &Ctx) -> u64 {
    let mut superseded: HashMap<PathBuf, Option<HashSet<OsString>>> = HashMap::new();
    scope::clean_measured(c, ctx, |path, _| {
        let Some((dir, name)) = path.parent().zip(path.file_name()) else {
            return false;
        };
        superseded
            .entry(dir.to_path_buf())
            .or_insert_with(|| superseded_bun_entries(dir).ok())
            .as_ref()
            .is_some_and(|names| names.contains(name))
    })
}

pub(super) static COREPACK: Tool = Tool {
    name: "corepack",
    skip_name: "corepack",
    note: "re-download package managers",
    redownload: true,
    busy: None,
    kind: Kind::Owner(
        || {
            locate(
                Some("COREPACK_HOME"),
                None,
                roots::xdg_cache_join("node/corepack"),
            )
        },
        Owner {
            programs: &["corepack"],
            args: &["cache", "clean"],
            env: &[OwnerEnv::Root("COREPACK_HOME"), NO_PROMPT],
        },
    ),
};

/// The first working `pnpm` on `PATH` and every mise-installed one, each with
/// its own store.
fn pnpm_binaries() -> Vec<PathBuf> {
    let mut binaries: Vec<PathBuf> = exec::resolve_user("pnpm")
        .filter(|_| !exec::is_inactive_mise_shim("pnpm"))
        .into_iter()
        .collect();

    let mise_data = roots::env_path("MISE_DATA_DIR").or_else(|| roots::xdg_data_join("mise"));
    if let Some(installs) = mise_data.map(|path| path.join("installs/pnpm")) {
        if let Ok(entries) = std::fs::read_dir(installs) {
            let mut installed: Vec<_> = entries
                .flatten()
                .map(|entry| entry.path().join("bin/pnpm"))
                .filter(|path| exec::resolve_user(path).is_some())
                .collect();
            installed.sort();
            for binary in installed {
                if !binaries.contains(&binary) {
                    binaries.push(binary);
                }
            }
        }
    }
    binaries
}

/// One `(binary, store)` per distinct store: binaries that report the same
/// canonical store share it, preferring one whose reported path is already
/// canonical. A store that does not exist yet is skipped; any binary that
/// cannot say where its store is makes the whole set unknown.
fn pnpm_store_plans(binaries: &[PathBuf]) -> Option<Vec<(String, PathBuf)>> {
    let mut plans: Vec<(String, PathBuf)> = Vec::new();
    let mut canonical_stores = Vec::new();
    for binary in binaries {
        let command = binary.to_str()?;
        let store = exec::capture_user_env(
            command,
            &["store", "path"],
            exec::PROBE_TIMEOUT,
            &[corepack_no_prompt()],
        )
        .and_then(|output| exec::parse_single_path(&output))?;
        let canonical = match std::fs::canonicalize(&store) {
            Ok(canonical) => canonical,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if let Some(index) = canonical_stores
            .iter()
            .position(|known| known == &canonical)
        {
            if plans[index].1 != canonical && store == canonical {
                plans[index] = (command.to_owned(), store);
            }
        } else {
            canonical_stores.push(canonical);
            plans.push((command.to_owned(), store));
        }
    }
    Some(plans)
}

/// `None` when an installed pnpm cannot report its store.
pub(super) fn pnpm_stores() -> Option<Vec<PathBuf>> {
    let binaries = pnpm_binaries();
    if binaries.is_empty() {
        return Some(Vec::new());
    }
    pnpm_store_plans(&binaries).map(|plans| plans.into_iter().map(|(_, store)| store).collect())
}

pub(super) fn scan_pnpm(ctx: &Ctx, tool: &'static Tool) -> Option<DevCache> {
    let binaries = pnpm_binaries();
    if binaries.is_empty() {
        return None;
    }
    let stores = pnpm_store_plans(&binaries)
        .map(|plans| plans.into_iter().map(|(_, store)| store).collect());
    scope::scan_roots(ctx, tool, stores, Sizing::Walk)
}

/// Each pnpm prunes its own store: deleting a hard-linked store by hand would
/// break every `node_modules` that links into it.
pub(super) fn clean_pnpm(c: &DevCache, ctx: &Ctx) -> u64 {
    let Some(plans) = pnpm_store_plans(&pnpm_binaries()) else {
        ctx.warn(c.name);
        return 0;
    };
    let commands: Vec<Invocation<'_>> = plans
        .iter()
        .map(|(binary, _)| Invocation {
            program: binary,
            args: &["store", "prune"],
        })
        .collect();
    let stores = plans.iter().map(|(_, store)| store.clone()).collect();
    scope::run_owner(&[c], ctx, Some(stores), &commands, &[corepack_no_prompt()])
}

pub(super) static PNPM: Tool = Tool {
    name: "pnpm",
    skip_name: "pnpm",
    note: "store prune",
    redownload: false,
    busy: Some(Busy {
        names: &["pnpm", "pn", "pnpm.cjs", "pnpm.mjs"],
        argv: &[],
        under_roots: false,
    }),
    kind: Kind::Pnpm,
};

/// aube's own dry-run plan: every root `aube store prune` may modify and the
/// upper bound of bytes it would reclaim.
fn aube_plan() -> Option<Plan> {
    let output = exec::capture_user(
        "aube",
        &["store", "prune", "--dry-run", "--json"],
        exec::OWNER_TIMEOUT,
    )?;
    parse_aube_prune_plan(&output)
}

fn parse_aube_prune_plan(output: &str) -> Option<Plan> {
    let plan: serde_json::Value = serde_json::from_str(output).ok()?;
    if plan.get("schemaVersion")?.as_u64()? != 1 {
        return None;
    }
    let mut roots = Vec::new();
    for root in plan.get("mutationRoots")?.as_array()? {
        // The other kinds (lock files, the project registry, index and
        // content directories) live inside these two trees.
        if matches!(root.get("kind")?.as_str()?, "store" | "globalVirtualStore") {
            let path = PathBuf::from(root.get("path")?.as_str()?);
            if !path.is_absolute() {
                return None;
            }
            roots.push(path);
        }
    }
    Some(Plan {
        roots,
        reclaimable: Some(plan.get("reclaimableBytesUpperBound")?.as_u64()?),
        targets: Vec::new(),
    })
}

pub(super) static AUBE: Tool = Tool {
    name: "aube",
    skip_name: "aube",
    note: "store prune",
    redownload: false,
    busy: None,
    kind: Kind::Planned(Planned {
        plan: aube_plan,
        owner: Owner {
            programs: &["aube"],
            args: &["store", "prune"],
            env: &[],
        },
        cache: || roots::xdg_cache_join("aube"),
    }),
};

fn parse_deno_dir(output: &str) -> Option<Vec<PathBuf>> {
    serde_json::from_str::<serde_json::Value>(output)
        .ok()?
        .get("denoDir")?
        .as_str()
        .filter(|path| !path.is_empty())
        .map(|path| vec![PathBuf::from(path)])
}

/// What Deno downloads or builds, `deps` being Deno 1's `remote`. Everything
/// else stays, `location_data` above all: no download brings it back.
const DENO_CACHE_DIRS: &[&str] = &["deps", "remote", "gen", "npm", "registries", "dl"];

pub(super) static DENO: Tool = Tool {
    name: "deno",
    skip_name: "deno",
    note: "safe (KV and localStorage kept)",
    redownload: false,
    busy: None,
    kind: Kind::Subdirs(
        || {
            locate(
                Some("DENO_DIR"),
                Some(Probe {
                    program: "deno",
                    args: &["info", "--json"],
                    parse: parse_deno_dir,
                }),
                roots::xdg_cache_join("deno"),
            )
        },
        DENO_CACHE_DIRS,
    ),
};

#[cfg(test)]
mod tests {
    use super::super::scope::tests::{cache_in, ctx, idle};
    use super::*;
    use crate::test_support::{block, isolated, write_executable};
    use std::fs;

    #[test]
    fn yarn_version_probe_output_is_strict() {
        assert_eq!(yarn_major_version("1.22.22\n"), Some(1));
        assert_eq!(yarn_major_version("4.5.0"), Some(4));
        assert_eq!(yarn_major_version("1.22.22\nwarning"), None);
        assert_eq!(yarn_major_version("unknown"), None);
    }

    #[test]
    fn aube_plan_keeps_store_trees_and_reclaimable_bytes() {
        let plan = parse_aube_prune_plan(
            r#"{"schemaVersion":1,"dryRun":true,
                "mutationRoots":[
                    {"kind":"store","path":"/h/.local/share/aube/store/v1"},
                    {"kind":"contentStore","path":"/h/.local/share/aube/store/v1/files"},
                    {"kind":"globalVirtualStore","path":"/h/.cache/aube/virtual-store/v1"},
                    {"kind":"maintenanceLock","path":"/h/.local/share/aube/store/v1/.maintenance.lock"}],
                "reclaimableBytesUpperBound":75966592,"warnings":[]}"#,
        )
        .unwrap();
        assert_eq!(
            plan.roots,
            [
                PathBuf::from("/h/.local/share/aube/store/v1"),
                PathBuf::from("/h/.cache/aube/virtual-store/v1"),
            ]
        );
        assert_eq!(plan.reclaimable, Some(75_966_592));
        assert!(parse_aube_prune_plan(
            r#"{"schemaVersion":2,"mutationRoots":[],"reclaimableBytesUpperBound":0}"#
        )
        .is_none());
    }

    const PNPM_SCRIPT: &str = r###"#!/bin/sh
if [ "$*" = "store path" ]; then
  case "$PNPM_UNIT_MODE" in
    failed) exit 9 ;;
    malformed) printf '\n' ;;
    multiline) printf '%s\n%s\n' "$PNPM_UNIT_ROOT/home/store" warning ;;
    changed)
      if [ -e "$PNPM_UNIT_ROOT/probed" ]; then
        printf '%s\n' "$PNPM_UNIT_ROOT/home/changed-store"
      else
        : > "$PNPM_UNIT_ROOT/probed"
        printf '%s\n' "$PNPM_UNIT_ROOT/home/store"
      fi ;;
    *)
      case "$PNPM_UNIT_MODE:$0" in
        alias:*/10.0.0/*) printf '%s\n' "$PNPM_UNIT_ROOT/home/store-alias" ;;
        */10.0.0/*) printf '%s\n' "$PNPM_UNIT_ROOT/home/other-store" ;;
        *) printf '%s\n' "$PNPM_UNIT_ROOT/home/store" ;;
      esac ;;
  esac
elif [ "$*" = "store prune" ]; then
  printf '%s\n' prune >> "$PNPM_UNIT_ROOT/prune.log"
  case "$0" in
    */10.0.0/*) /bin/rm -f -- "$PNPM_UNIT_ROOT/home/other-store/files/orphan" ;;
    *) /bin/rm -f -- "$PNPM_UNIT_ROOT/home/store/files/orphan" ;;
  esac
else
  exit 8
fi
"###;

    const PNPM_MODES: [&str; 6] = [
        "success",
        "alias",
        "changed",
        "malformed",
        "multiline",
        "failed",
    ];

    /// Three fake pnpm binaries (one on PATH, two mise installs) over two
    /// hard-linked stores, behaving per mode.
    #[test]
    fn pnpm_owner_cleanup_is_deduplicated_and_fails_closed() {
        use std::os::unix::fs::symlink;

        for mode in PNPM_MODES {
            let Some(root) = isolated(
                concat!(
                    module_path!(),
                    "::pnpm_owner_cleanup_is_deduplicated_and_fails_closed"
                ),
                mode,
                |root| {
                    for binary in [
                        "bin/pnpm",
                        "mise/installs/pnpm/9.0.0/bin/pnpm",
                        "mise/installs/pnpm/10.0.0/bin/pnpm",
                    ] {
                        write_executable(&root.join(binary), PNPM_SCRIPT);
                    }
                    fs::create_dir_all(root.join("home")).unwrap();
                    vec![
                        ("HOME", root.join("home").into()),
                        ("PATH", root.join("bin").into()),
                        ("MISE_DATA_DIR", root.join("mise").into()),
                        ("PNPM_UNIT_ROOT", root.into()),
                        ("PNPM_UNIT_MODE", mode.into()),
                    ]
                },
            ) else {
                continue;
            };
            let store = root.join("home/store");
            let orphan = store.join("files/orphan");
            let other_store = root.join("home/other-store");
            let other_orphan = other_store.join("files/orphan");
            let project_link = root.join("project/node_modules/package");
            let other_project_link = root.join("other-project/node_modules/package");
            for (store, orphan, linked) in [
                (&store, &orphan, &project_link),
                (&other_store, &other_orphan, &other_project_link),
            ] {
                let referenced = store.join("files/referenced");
                fs::create_dir_all(orphan.parent().unwrap()).unwrap();
                fs::create_dir_all(linked.parent().unwrap()).unwrap();
                fs::write(orphan, b"orphan").unwrap();
                fs::write(&referenced, b"package").unwrap();
                fs::hard_link(&referenced, linked).unwrap();
            }
            symlink(&store, root.join("home/store-alias")).unwrap();

            let mut ctx = Ctx::new(false, |_| Some(false));
            if matches!(mode, "malformed" | "multiline" | "failed") {
                assert!(PNPM.kind.scan(&PNPM, &ctx).is_empty(), "{mode}");
                assert!(orphan.exists() && other_orphan.exists());
                continue;
            }

            let mut cache = PNPM
                .kind
                .scan(&PNPM, &ctx)
                .pop()
                .expect("pnpm store was scanned");
            let expected_roots = if matches!(mode, "changed" | "alias") {
                vec![fs::canonicalize(&store).unwrap()]
            } else {
                vec![
                    fs::canonicalize(&store).unwrap(),
                    fs::canonicalize(&other_store).unwrap(),
                ]
            };
            assert_eq!(cache.roots, expected_roots, "{mode}");

            ctx.running = |_| Some(true);
            assert_eq!(crate::dev::clean_row(&mut cache, &ctx), 0);
            assert!(orphan.exists(), "a busy pnpm still pruned");

            ctx.running = |_| Some(false);
            let freed = crate::dev::clean_row(&mut cache, &ctx);
            let prunes =
                fs::read_to_string(root.join("prune.log")).map_or(0, |log| log.lines().count());
            match mode {
                "changed" => {
                    assert_eq!(freed, 0);
                    assert!(
                        orphan.exists() && other_orphan.exists(),
                        "changed scope was pruned"
                    );
                }
                "alias" => {
                    assert_eq!(freed, block());
                    assert!(!orphan.exists() && other_orphan.exists());
                    assert_eq!(prunes, 1, "store aliases were pruned more than once");
                }
                _ => {
                    assert_eq!(freed, 2 * block());
                    assert!(!orphan.exists() && !other_orphan.exists());
                    assert_eq!(fs::read(&project_link).unwrap(), b"package");
                    assert_eq!(fs::read(&other_project_link).unwrap(), b"package");
                    assert_eq!(prunes, 2, "a store was pruned more than once");
                }
            }
        }
    }

    #[test]
    fn npm_rows_clean_by_mode_and_stop_for_running_npm() {
        let Some(root) = isolated(
            concat!(
                module_path!(),
                "::npm_rows_clean_by_mode_and_stop_for_running_npm"
            ),
            "",
            |root| {
                let script = "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$NPM_UNIT_ROOT/npm.log\"\ncase \"$*\" in\n  'config get cache') printf '%s\\n' \"$NPM_UNIT_ROOT/home/custom-cache\" ;;\n  'config get logs-dir') printf '%s\\n' \"$NPM_UNIT_ROOT/home/custom-logs\" ;;\n  'cache verify') /bin/rm -f -- \"$NPM_UNIT_ROOT/home/custom-cache/_cacache/content/orphan\" ;;\n  *) exit 8 ;;\nesac\n";
                write_executable(&root.join("bin/npm"), script);
                fs::create_dir_all(root.join("home")).unwrap();
                vec![
                    ("HOME", root.join("home").into()),
                    ("PATH", root.join("bin").into()),
                    ("NPM_UNIT_ROOT", root.into()),
                ]
            },
        ) else {
            return;
        };
        let home = root.join("home");
        let cache = home.join("custom-cache");
        let logs = home.join("custom-logs");
        let referenced = cache.join("_cacache/content/referenced");
        let orphan = cache.join("_cacache/content/orphan");
        let npx = cache.join("_npx/run/package");
        let log = logs.join("debug.log");
        let untouched = [
            cache.join("keep/sibling"),
            home.join(".npmrc"),
            home.join(".npm/_cacache/default"),
        ];
        let populate = |orphan_bytes: &[u8]| {
            for (path, contents) in [
                (&referenced, b"reference".as_slice()),
                (&orphan, orphan_bytes),
                (&npx, b"npx-data".as_slice()),
                (&log, b"log!".as_slice()),
            ]
            .into_iter()
            .chain(untouched.iter().map(|path| (path, b"keep".as_slice())))
            {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, contents).unwrap();
            }
        };
        let verifies = || {
            fs::read_to_string(root.join("npm.log"))
                .unwrap_or_default()
                .lines()
                .filter(|line| *line == "cache verify")
                .count()
        };
        let rows = |ctx: &Ctx| -> Vec<DevCache> {
            [&NPM, &NPM_VERIFY, &NPM_LOGS, &NPX]
                .into_iter()
                .flat_map(|tool| tool.kind.scan(tool, ctx))
                .collect()
        };
        let freed = |rows: &mut Vec<DevCache>, ctx: &Ctx| -> Vec<(&'static str, u64)> {
            rows.iter_mut()
                .map(|row| (row.name, crate::dev::clean_row(row, ctx)))
                .collect()
        };

        populate(b"orphan");
        let mut ctx = Ctx::new(false, |_| Some(false));
        let mut shallow = rows(&ctx);
        assert_eq!(
            freed(&mut shallow, &ctx),
            [
                ("npm", 0),
                ("npm cache verify", block()),
                ("npm logs", block()),
                ("npx", 0)
            ]
        );
        assert!(referenced.exists() && npx.exists());
        assert!(!orphan.exists() && !log.exists());
        assert_eq!(verifies(), 1);

        populate(b"orphan");
        ctx.deep = true;
        let mut deep = rows(&ctx);
        assert_eq!(
            freed(&mut deep, &ctx),
            [
                ("npm", 2 * block()),
                ("npm logs", block()),
                ("npx", block())
            ],
            "no verify row under --deep"
        );
        assert_eq!(fs::read_dir(cache.join("_cacache")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(cache.join("_npx")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&logs).unwrap().count(), 0);
        assert!(untouched.iter().all(|path| path.exists()));

        populate(b"x");
        fs::write(root.join("npm.log"), b"").unwrap();
        ctx.deep = false;
        let mut blocked = rows(&ctx);
        ctx.running = |_| Some(true);
        assert!(freed(&mut blocked, &ctx)
            .iter()
            .all(|(_, bytes)| *bytes == 0));
        ctx.running = |_| None;
        assert!(freed(&mut blocked, &ctx)
            .iter()
            .all(|(_, bytes)| *bytes == 0));
        assert!(referenced.exists() && orphan.exists() && npx.exists() && log.exists());
        assert_eq!(verifies(), 0, "npm ran while npm was running");
    }

    #[test]
    fn bun_superseded_keeps_newest_version_per_package() {
        let base = tempfile::tempdir().unwrap();
        let entries = [
            "codex@0.9.0-ecbb@@@1",
            "codex@0.10.0-ecbb@@@1",
            "codex@0.10.0@@@1",
            "left-pad@1.0.0@@@1",
            "left-pad@1.3.0@@@1",
            "left-pad@1.2.0@@@1",
            "@openai/codex@0.1.0@@@1",
            "@openai/codex@0.2.0@@@1",
            "@openai/codex-sdk@0.1.0@@@1",
            "dep@github:owner/repo@@@1",
            "dep@1.0.0@@@1",
            "odd@not-semver@@@1",
            "odd@1.0.0@@@1",
            "left-pad@0.1.0@@@1.npm",
        ];
        let files: Vec<(String, &[u8])> = entries
            .iter()
            .map(|entry| (format!("{entry}/package.json"), b"{}" as &[u8]))
            .collect();
        let files: Vec<(&str, &[u8])> = files.iter().map(|(p, c)| (p.as_str(), *c)).collect();
        let cache = cache_in(&base, "bun-cache", &files);
        fs::create_dir_all(cache.join(".tmp")).unwrap();
        let ctx = ctx(&base, idle);

        let mut row = scan_superseded(&ctx, &BUN_SUPERSEDED, Some(vec![cache.clone()])).unwrap();
        // codex 0.9.0-ecbb, 0.10.0-ecbb; left-pad 1.0.0, 1.2.0; scoped codex 0.1.0.
        assert_eq!(clean_superseded(&mut row, &ctx), 5 * block());

        for kept in [
            "codex@0.10.0@@@1",
            "left-pad@1.3.0@@@1",
            "@openai/codex@0.2.0@@@1",
            "@openai/codex-sdk@0.1.0@@@1",
            "dep@github:owner/repo@@@1",
            "dep@1.0.0@@@1",
            "odd@not-semver@@@1",
            "odd@1.0.0@@@1",
            "left-pad@0.1.0@@@1.npm",
        ] {
            assert!(cache.join(kept).exists(), "{kept}");
        }
        for gone in [
            "codex@0.9.0-ecbb@@@1",
            "codex@0.10.0-ecbb@@@1",
            "left-pad@1.0.0@@@1",
            "left-pad@1.2.0@@@1",
            "@openai/codex@0.1.0@@@1",
        ] {
            assert!(!cache.join(gone).exists(), "{gone}");
        }
        assert!(cache.join(".tmp").exists());
    }

    #[test]
    fn bun_superseded_keeps_older_version_when_the_newer_one_vanishes() {
        let base = tempfile::tempdir().unwrap();
        let cache = cache_in(
            &base,
            "bun-cache",
            &[("a@1.0.0@@@1/f", b"x"), ("a@2.0.0@@@1/f", b"x")],
        );
        let ctx = ctx(&base, idle);
        let mut row = scan_superseded(&ctx, &BUN_SUPERSEDED, Some(vec![cache.clone()])).unwrap();
        fs::remove_dir_all(cache.join("a@2.0.0@@@1")).unwrap();
        assert_eq!(clean_superseded(&mut row, &ctx), 0);
        assert!(cache.join("a@1.0.0@@@1").exists());
    }
}
