//! NuGet. Its transient locals and its global packages are two rows but one
//! owner command sequence: clearing a local can remove its directory, which
//! would fail a scope re-check between the commands.

use std::path::PathBuf;

use super::scope::{self, Ctx, Invocation};
use super::{DevCache, Held, Kind, Tool};
use crate::exec;

const TRANSIENT: &str = "nuget";
const GLOBAL_PACKAGES: &str = "nuget global packages";

pub(super) static NUGET: Tool = Tool {
    name: TRANSIENT,
    skip_name: "nuget",
    note: "transient locals",
    redownload: false,
    busy: None,
    kind: Kind::Nuget,
};

const TRANSIENT_CLEAR: [&[&str]; 3] = [
    &["nuget", "locals", "http-cache", "--clear"],
    &["nuget", "locals", "temp", "--clear"],
    &["nuget", "locals", "plugins-cache", "--clear"],
];
const GLOBAL_CLEAR: [&[&str]; 1] = [&["nuget", "locals", "global-packages", "--clear"]];

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Locals {
    pub(super) roots: Vec<PathBuf>,
    transient_roots: Vec<PathBuf>,
    global_packages: PathBuf,
}

/// Parse the complete output of `dotnet nuget locals all --list`: each of the
/// four known locals exactly once, no repeated path, nothing else.
fn parse_locals(output: &str) -> Option<Locals> {
    const KINDS: [&str; 4] = ["http-cache", "temp", "plugins-cache", "global-packages"];
    let mut roots = Vec::new();
    let mut slots: [Option<PathBuf>; 4] = Default::default();
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let (kind, path) = line.split_once(':')?;
        let slot = KINDS.iter().position(|known| *known == kind.trim())?;
        let path = PathBuf::from(path.trim());
        if path.as_os_str().is_empty()
            || roots.contains(&path)
            || slots[slot].replace(path.clone()).is_some()
        {
            return None;
        }
        roots.push(path);
    }
    let [http_cache, temp, plugins_cache, global_packages] = slots;
    Some(Locals {
        roots,
        transient_roots: vec![http_cache?, temp?, plugins_cache?],
        global_packages: global_packages?,
    })
}

pub(super) fn locals() -> Option<Locals> {
    exec::capture_user(
        "dotnet",
        &["nuget", "locals", "all", "--list"],
        exec::PROBE_TIMEOUT,
    )
    .and_then(|output| parse_locals(&output))
}

fn roots_overlap(left: &std::path::Path, right: &std::path::Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

pub(super) fn scan(ctx: &Ctx, tool: &'static Tool) -> Vec<DevCache> {
    if !exec::which("dotnet") {
        return Vec::new();
    }
    let rows = (|| {
        let locals = locals()?;
        let roots = ctx.validate(locals.roots)?;
        let transient = ctx.validate(locals.transient_roots)?;
        let global = ctx.validate(vec![locals.global_packages])?;
        // The row cleans only these roots, so they must be known, distinct
        // and among everything the owner reports.
        let disjoint = transient
            .iter()
            .all(|t| global.iter().all(|g| !roots_overlap(t, g)));
        let listed = transient.iter().chain(&global).all(|r| roots.contains(r));
        if global.len() != 1 || !disjoint || !listed {
            return None;
        }

        let mut rows = Vec::new();
        let transient_size = scope::bytes_in(&transient);
        if transient_size > 0 {
            rows.push(DevCache::new(
                tool,
                transient_size,
                roots.clone(),
                transient,
                Held::Nothing,
            ));
        }
        let global_size = scope::bytes_in(&global);
        if global_size > 0 {
            rows.push(DevCache {
                name: GLOBAL_PACKAGES,
                note: "re-download on next build",
                needs_redownload: true,
                ..DevCache::new(tool, global_size, roots, global, Held::Nothing)
            });
        }
        Some(rows)
    })();
    rows.unwrap_or_else(|| {
        ctx.warn(tool.name);
        Vec::new()
    })
}

/// Clear every selected local after one scope check: transient locals always,
/// global packages only when `--deep` selects that row.
pub(super) fn clean(rows: &mut [DevCache], ctx: &Ctx) -> u64 {
    let selected: Vec<&DevCache> = rows.iter().filter(|row| row.will_clean(ctx.deep)).collect();
    let commands: Vec<Invocation<'_>> = selected
        .iter()
        .flat_map(|row| {
            if row.name == GLOBAL_PACKAGES {
                GLOBAL_CLEAR.as_slice()
            } else {
                TRANSIENT_CLEAR.as_slice()
            }
        })
        .map(|args| Invocation {
            program: "dotnet",
            args,
        })
        .collect();
    if selected.is_empty() {
        return 0;
    }
    scope::run_owner(&selected, ctx, locals().map(|l| l.roots), &commands, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::{block, isolated, write_executable};
    use std::fs;

    #[test]
    fn locals_must_be_complete_and_unambiguous() {
        let output = "http-cache: /home/u/.local/share/NuGet/v3-cache\nglobal-packages: /home/u/.nuget/packages\ntemp: /tmp/NuGetScratchroot\nplugins-cache: /home/u/.local/share/NuGet/plugins-cache";
        assert_eq!(
            parse_locals(output),
            Some(Locals {
                roots: vec![
                    PathBuf::from("/home/u/.local/share/NuGet/v3-cache"),
                    PathBuf::from("/home/u/.nuget/packages"),
                    PathBuf::from("/tmp/NuGetScratchroot"),
                    PathBuf::from("/home/u/.local/share/NuGet/plugins-cache"),
                ],
                transient_roots: vec![
                    PathBuf::from("/home/u/.local/share/NuGet/v3-cache"),
                    PathBuf::from("/tmp/NuGetScratchroot"),
                    PathBuf::from("/home/u/.local/share/NuGet/plugins-cache"),
                ],
                global_packages: PathBuf::from("/home/u/.nuget/packages"),
            })
        );
        assert_eq!(
            parse_locals("global-packages /home/u/.nuget/packages"),
            None
        );
        assert_eq!(
            parse_locals("global-packages: /a\nglobal-packages: /b"),
            None
        );
        assert_eq!(
            parse_locals(
                "http-cache: /a\nhttp-cache: /b\ntemp: /tmp/t\nplugins-cache: /tmp/p\nglobal-packages: /g"
            ),
            None
        );
        assert_eq!(
            parse_locals("http-cache: /a\ntemp: /a\nplugins-cache: /p\nglobal-packages: /g"),
            None,
            "a repeated path"
        );
        assert_eq!(parse_locals("warning: /a\nglobal-packages: /b"), None);
        assert_eq!(parse_locals("global-packages: /b\ntemp: /tmp/t"), None);
    }

    #[test]
    fn transient_and_global_roots_must_not_overlap() {
        let overlaps = |a: &str, b: &str| roots_overlap(a.as_ref(), b.as_ref());
        assert!(!overlaps(
            "/cache/nuget/http-cache",
            "/cache/nuget/packages"
        ));
        assert!(overlaps("/cache/nuget/packages", "/cache/nuget/packages"));
        assert!(overlaps("/cache/nuget", "/cache/nuget/packages"));
        assert!(overlaps(
            "/cache/nuget/packages/http-cache",
            "/cache/nuget/packages"
        ));
    }

    /// A fake `dotnet` over three transient locals and the global packages.
    #[test]
    fn clears_transient_locals_always_and_global_packages_under_deep() {
        for deep in [false, true] {
            let Some(root) = isolated(
                concat!(
                    module_path!(),
                    "::clears_transient_locals_always_and_global_packages_under_deep"
                ),
                if deep { "deep" } else { "shallow" },
                |root| {
                    fs::create_dir_all(root.join("home")).unwrap();
                    let script = r#"#!/bin/sh
if [ "$1 $2 $3" = "nuget locals all" ]; then
  for kind in http-cache temp plugins-cache global-packages; do
    printf '%s: %s\n' "$kind" "$NUGET_ROOT/$kind"
  done
elif [ "$1 $2" = "nuget locals" ]; then
  printf '%s\n' "$3" >> "$NUGET_ROOT/commands.log"
  /bin/rm -rf "$NUGET_ROOT/$3"
fi
"#;
                    write_executable(&root.join("bin/dotnet"), script);
                    for kind in ["http-cache", "temp", "plugins-cache", "global-packages"] {
                        fs::create_dir_all(root.join(kind)).unwrap();
                        fs::write(root.join(kind).join("entry"), b"1234").unwrap();
                    }
                    vec![
                        ("HOME", root.join("home").into()),
                        ("PATH", root.join("bin").into()),
                        ("NUGET_ROOT", root.into()),
                    ]
                },
            ) else {
                continue;
            };
            let ctx = Ctx::new(deep, |_| Some(false));
            let mut rows = scan(&ctx, &NUGET);
            assert_eq!(
                rows.iter().map(|r| r.name).collect::<Vec<_>>(),
                [TRANSIENT, GLOBAL_PACKAGES]
            );

            let freed = crate::dev::clean_group(&mut rows, &ctx);
            let log = fs::read_to_string(root.join("commands.log")).unwrap();
            if deep {
                assert_eq!(freed, 4 * block());
                assert_eq!(log, "http-cache\ntemp\nplugins-cache\nglobal-packages\n");
            } else {
                assert_eq!(freed, 3 * block());
                assert_eq!(log, "http-cache\ntemp\nplugins-cache\n");
                assert!(root.join("global-packages/entry").exists());
            }
        }
    }
}
