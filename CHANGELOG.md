# Changelog

## [1.9.0](https://github.com/auron-labs/oxiclean/compare/v1.8.0...v1.9.0) (2026-12-31)


### Features

* add --doctor to show what oxiclean finds on this machine ([553741d](https://github.com/auron-labs/oxiclean/commit/553741d3e883e0a923a2641ed42a7cb8fd32963e))
* add --full to run every operation in deep mode ([04ab6b2](https://github.com/auron-labs/oxiclean/commit/04ab6b216dcbc18aedbcd617912c81fbfd02896f))
* add measured deletion primitives ([b76afd9](https://github.com/auron-labs/oxiclean/commit/b76afd9ec75dc95695ac55ee9afbc84fe6d2b075))
* add native stale tmp file and empty directory cleanup ([222b19c](https://github.com/auron-labs/oxiclean/commit/222b19c969622ab127c82097a8d15f4c0d718748))
* add opt-in Docker image and build-cache cleanup ([684a831](https://github.com/auron-labs/oxiclean/commit/684a83139f4ba8e4b709ceaae5141c63d199a3de))
* **cache:** keep named entries with --keep and OXICLEAN_KEEP ([f941bea](https://github.com/auron-labs/oxiclean/commit/f941bea3a2ec49cd0d82673f936d3b0a98a56027))
* **cache:** name the biggest entries in a dry run ([bd7b686](https://github.com/auron-labs/oxiclean/commit/bd7b6865800afa3ece1c2944df2a46b6911326f1))
* clean Composer Gradle and Terragrunt artifacts ([07a8c1a](https://github.com/auron-labs/oxiclean/commit/07a8c1a78f1cd974c85068588a56166f5a474fce))
* clean Dart Zig and Swift artifacts ([ba9aa61](https://github.com/auron-labs/oxiclean/commit/ba9aa61c591283f353ea5a09f5c749481abacf72))
* clean guarded .NET artifacts ([7da396d](https://github.com/auron-labs/oxiclean/commit/7da396d7f2fa3c85186d25db134fc857930978da))
* clean guarded CMake and Meson artifacts ([893c346](https://github.com/auron-labs/oxiclean/commit/893c3468de9cd94faccd9c8f6f226791ca1b19f9))
* clean Node and Python project artifacts ([5ea2789](https://github.com/auron-labs/oxiclean/commit/5ea2789078f48bfb9669d3086ed588d8d72617e1))
* clean stale Cargo project artifacts ([9796605](https://github.com/auron-labs/oxiclean/commit/97966052b61f5000306902a95d0b3851b5eedd6d))
* **dev:** add deep-only Corepack cache cleanup ([541e29c](https://github.com/auron-labs/oxiclean/commit/541e29cda240d35000058c78aafe1223f3efd7df))
* **dev:** clean abandoned Codex marketplace upgrade staging ([7ab23bd](https://github.com/auron-labs/oxiclean/commit/7ab23bdad2385ac93ad3f76d2bcbcb857407ccaf))
* **dev:** clean Go build cache and recognize project artifacts ([7ffec76](https://github.com/auron-labs/oxiclean/commit/7ffec76e948f16bd025e2126e973a4f95880306b))
* **dev:** clean mise cache while idle ([ea43877](https://github.com/auron-labs/oxiclean/commit/ea438775a1719cb9de944be86c66d00c69ddd8a0))
* **dev:** clean OpenCode provider cache behind deep gate ([06871b6](https://github.com/auron-labs/oxiclean/commit/06871b6a88b402ae3ce6dc9974ba62df174d7b5d))
* **dev:** conservatively clean stale Codex logs ([872d93f](https://github.com/auron-labs/oxiclean/commit/872d93fb617bc08ed294dc37b14cb2994db68135))
* **dev:** hint when multiple Rust toolchains are installed ([d55741a](https://github.com/auron-labs/oxiclean/commit/d55741a9d8437cc8526ba32619b4ea0c0928019a))
* **dev:** honor npm cache roots and guard npm/npx cleanup ([6e5ced1](https://github.com/auron-labs/oxiclean/commit/6e5ced101c5c9eb5b58fb15e3d9988f19711dfa9))
* **dev:** prune superseded agent releases, opencode snapshots, mise and aube ([2b0e2b5](https://github.com/auron-labs/oxiclean/commit/2b0e2b5017dc6940c62d6a72e1ea003e88541ebd))
* **dev:** prune superseded local T3 builds ([fb513bf](https://github.com/auron-labs/oxiclean/commit/fb513bf5a9dba17bfc856d65cdfce474ef3fddea))
* **dev:** prune superseded package versions from the bun install cache ([0c021f9](https://github.com/auron-labs/oxiclean/commit/0c021f9b24b264d82560993cba3ad279d7253d8e))
* **dev:** safely clear local GitHub CLI cache ([3c03dc9](https://github.com/auron-labs/oxiclean/commit/3c03dc9f8bcfcaed065cc0522b5ee481b32f6b24))
* **dev:** safely prune superseded Codex daemon releases ([5da9f94](https://github.com/auron-labs/oxiclean/commit/5da9f94188270dae7bccb3066e6c3e8257bb80d2))
* **dev:** uninstall unused pinned Rust toolchains under --deep ([fc47e81](https://github.com/auron-labs/oxiclean/commit/fc47e811f81b08f3cb74074743a57ac2843c4477))
* **docker:** prune every unused image in deep mode ([7d2753f](https://github.com/auron-labs/oxiclean/commit/7d2753f6b0c28ea6ed702cb6c97adb99d5183b6c))
* **docker:** prune unused images older than 30 days without --deep ([aa33b6e](https://github.com/auron-labs/oxiclean/commit/aa33b6e71eb7a7b0bb7456e9efc28403c267e3db))
* Harden installer command resolution ([7791837](https://github.com/auron-labs/oxiclean/commit/77918372727d419078968f9e486e3211acf1e3a1))
* improve docker clean ([ba6512a](https://github.com/auron-labs/oxiclean/commit/ba6512ad14ee03c056aeb09d5d65227c6b68c59f))
* **projects:** clean merged worktrees and sweep active Cargo targets ([3b52ebc](https://github.com/auron-labs/oxiclean/commit/3b52ebc96bb98548bcfbef87ce749c2671d13f9a))
* **projects:** remove merged, clean, idle linked worktrees whole ([9935b92](https://github.com/auron-labs/oxiclean/commit/9935b921db245dd52e13aee89b9aae02337b23e3))
* **projects:** remove stale Laravel log files from storage/logs ([530f3b5](https://github.com/auron-labs/oxiclean/commit/530f3b5e152e66eeda0f26a6f139b1c7edc33d31))
* **projects:** remove stale Terraform/OpenTofu provider downloads ([9d3d6b0](https://github.com/auron-labs/oxiclean/commit/9d3d6b0cf2016fe05b2af7b00a61a9cd52242437))
* **projects:** summarize cleanup actions and safety skips ([518aefd](https://github.com/auron-labs/oxiclean/commit/518aefd194796b63d9c1b302dedebcaba8df9227))
* repo pipeline setup ([57a54bf](https://github.com/auron-labs/oxiclean/commit/57a54bf10f1c0902e2a4be2b5e7031f439d6e314))
* **skip:** leave dev tools out with --skip and keep a list in OXICLEAN_SKIP ([87a2900](https://github.com/auron-labs/oxiclean/commit/87a290027ae282db3952004b310fdc923bc0accb))
* switch cli crate ([87be528](https://github.com/auron-labs/oxiclean/commit/87be528898cc826dd8ddb081c7b19b0a6618690b))
* **tmp:** remove orphaned tempfile files from the home directory ([6f0c970](https://github.com/auron-labs/oxiclean/commit/6f0c970cac40209a0f8592167c2a101525a0d744))


### Bug Fixes

* accurate freed space reporting for pkg_cache, aur_cache, journal ([ea74b41](https://github.com/auron-labs/oxiclean/commit/ea74b41be17bc1b0f2d27d7b99d7a76d503d7bd0))
* add bounded user commands and shared cache safety guards ([34d2190](https://github.com/auron-labs/oxiclean/commit/34d2190d159e90d2c69bef1050cb99e676c443a3))
* **cache:** guard browser caches against active processes ([df3f30e](https://github.com/auron-labs/oxiclean/commit/df3f30e42864120caacc537ce7bcda2073e1d9b8))
* **clean:** restrict Apport cleanup to report files ([48dd303](https://github.com/auron-labs/oxiclean/commit/48dd30347339929d4ccc330d3fcdd4a562796d6e))
* correct corrupted Unicode character in closing banner separator ([fafc16a](https://github.com/auron-labs/oxiclean/commit/fafc16a380cb01fb4b8dfa8e1b5396c60906e28f))
* **dev:** honor CARGO_HOME and deep-gate Cargo caches ([78ad290](https://github.com/auron-labs/oxiclean/commit/78ad2904dbf612960b0daadb2d23d0a212367085))
* **dev:** keep what Deno stores, and leave ccache and old gems to --deep ([1d31839](https://github.com/auron-labs/oxiclean/commit/1d31839b7e5140036af1f18510035dba9bc1d21d))
* **dev:** protect dynamic cache roots ([0007633](https://github.com/auron-labs/oxiclean/commit/0007633d68413348ddc12d61261ca36e56a2290f))
* **dev:** report each cleanup command and say nothing was freed only when true ([767562b](https://github.com/auron-labs/oxiclean/commit/767562bc5f95f66681cd99a2511c95288b263b98))
* **dev:** require deep cleanup for pip cache and support pip3 ([3ed878c](https://github.com/auron-labs/oxiclean/commit/3ed878c055957a9230f8775815160110cc511656))
* **dev:** scope Bun cache cleanup and require deep mode ([95927f4](https://github.com/auron-labs/oxiclean/commit/95927f44228f4dafcc9b7bd00a4b43594534ea49))
* **dev:** scope Gradle caches and gate dependencies behind deep ([b9ff1e6](https://github.com/auron-labs/oxiclean/commit/b9ff1e651bc06c58758430f255753b17995c5818))
* do not empty what is mounted inside a cache or temporary directory ([b357286](https://github.com/auron-labs/oxiclean/commit/b3572862835bd7a87b3c96d75e06176e20d6e69b))
* do not let a root run load tools or code from places others control ([8f39eff](https://github.com/auron-labs/oxiclean/commit/8f39eff8d7354648431a417e1c81d139a6fe4fc3))
* do not work in a home directory that is not root's when run as root ([fb333ef](https://github.com/auron-labs/oxiclean/commit/fb333eff49e6e921fbe5960d576eefb9407b220f))
* drop the system description under --quiet ([47a9d3b](https://github.com/auron-labs/oxiclean/commit/47a9d3b9a7c34e9057d7a0d47f250d4f3b1568f4))
* edit PKGBUILD according to Arch guidelines ([caef72c](https://github.com/auron-labs/oxiclean/commit/caef72c59d7e01c8b6fbeab69741384e3435ae00))
* edit PKGBUILD according to Arch guidelines ([dfe5586](https://github.com/auron-labs/oxiclean/commit/dfe5586295266b09db24305e48b522b2ef28138f))
* empty caches and the trash when they hold read-only directories ([f0ef66e](https://github.com/auron-labs/oxiclean/commit/f0ef66e0f6c3423d49153c8222b2fc1de4ab405f))
* enforce JSON stdout ownership across cleanup paths ([1801a1d](https://github.com/auron-labs/oxiclean/commit/1801a1df42ed5fd68a6936b037714ae55465a24a))
* execute the inspected local release artifact ([a749c49](https://github.com/auron-labs/oxiclean/commit/a749c494cbeebac67c9896412211cbc424f9ef51))
* exit with a failure when a step fails and list the errors in JSON ([cc74778](https://github.com/auron-labs/oxiclean/commit/cc747783daa5e9e8edc1e7fcadece2e868652633))
* expose measured manifest root for caller validation ([9f8eac2](https://github.com/auron-labs/oxiclean/commit/9f8eac2f246f8f48279457e36f84816e747f704a))
* find sudo and the system tools on NixOS, and keep caches of AUR helpers outside system directories ([f5bd760](https://github.com/auron-labs/oxiclean/commit/f5bd760017374d825b4742dae3e85d007b5765be))
* gate global Yarn cache cleanup behind deep mode ([e1208cf](https://github.com/auron-labs/oxiclean/commit/e1208cfbfb79c21d4ad249da1a9acd5e3d3f7e6f))
* **gentoo:** ask root whether emerge is running before clearing build leftovers ([95c2aa1](https://github.com/auron-labs/oxiclean/commit/95c2aa1a015159ec07e0ae673748c712fd43500d))
* **gentoo:** do not remove all distfiles unasked and check DISTDIR first ([5d83a9b](https://github.com/auron-labs/oxiclean/commit/5d83a9b21821ae67c0d9f0af352d2ec5370c2814))
* guard and deduplicate pnpm store pruning ([6eb9df0](https://github.com/auron-labs/oxiclean/commit/6eb9df05f6c0ccd221af21903e84afe41681f28a))
* handle single-quoted os-release values; tidy install docs ([c0a6003](https://github.com/auron-labs/oxiclean/commit/c0a600371d512215c7fcfa921f7c0bc880f3da9e))
* honor XDG data home for trash cleanup ([57745a2](https://github.com/auron-labs/oxiclean/commit/57745a2fb9068fbd840d953ae495757467e7d347))
* ignore empty and relative PATH entries when looking up tools ([724d28c](https://github.com/auron-labs/oxiclean/commit/724d28c450282daee9f800c3a19364e5c01f195b))
* improve project resolution ([bc2f1f7](https://github.com/auron-labs/oxiclean/commit/bc2f1f7e24f0755f6581821d7b323694a75364f2))
* keep IDE local history, Vim swap files and whisper models under --cache ([3fd15a8](https://github.com/auron-labs/oxiclean/commit/3fd15a8dcc965b0ed60a1b605f869dd1fcfdf166))
* keep running when stdout is closed or full ([52226b2](https://github.com/auron-labs/oxiclean/commit/52226b24af5538a57586c770e9de3af187cc94e4))
* keep the Maven artifacts installed on this machine under --deep ([fedfce6](https://github.com/auron-labs/oxiclean/commit/fedfce60485f063c65661f268bdc7d5f051c771b))
* leave what another user owns in the cache alone ([28fc5e2](https://github.com/auron-labs/oxiclean/commit/28fc5e26ccffcb0bacc78f6487b3250231f9914d))
* make install.sh refuse a download that is sent on over plain http ([1b3ee73](https://github.com/auron-labs/oxiclean/commit/1b3ee738ddc15dea8fc64701764b178e199bf89b))
* **nix:** read the freed total from nix-collect-garbage instead of walking ([72b857f](https://github.com/auron-labs/oxiclean/commit/72b857f34ee9e07126d75e632895fe7434d0aa64))
* openSUSE package-cache size was measured on a subdirectory ([f51c0ba](https://github.com/auron-labs/oxiclean/commit/f51c0ba410bc3952f358acaef53e041f30bee427))
* pin durable Rust toolchain action revision ([57d1d92](https://github.com/auron-labs/oxiclean/commit/57d1d9251b83404f44f160f9db31233090fb7966))
* **projects:** reduce discovery and output noise ([c849faa](https://github.com/auron-labs/oxiclean/commit/c849faa2c491a24bd2b13e0318d1204dcc805fc0))
* protect user cache cleanup roots ([92ec0dc](https://github.com/auron-labs/oxiclean/commit/92ec0dc7a447d8ea125484b619ed53ec66bf6a0c))
* refuse cache roots that are not plainly a cache and ask before cleaning a moved one ([f53bf05](https://github.com/auron-labs/oxiclean/commit/f53bf059fc35f3617e3f528f40d304387c0a61d2))
* reject static GNU artifacts mislabeled as musl ([cb6061f](https://github.com/auron-labs/oxiclean/commit/cb6061f743860ed6f506f70c52ca39986e748197))
* remove cargo-sweep ([fa4494a](https://github.com/auron-labs/oxiclean/commit/fa4494a8ffd17d87a48d5682cfe70c1353512d08))
* remove only unneeded packages with --orphans on openSUSE ([9f1f163](https://github.com/auron-labs/oxiclean/commit/9f1f1638035fd0db24f72de71c0fcf3d9579fb79))
* report what a cleanup frees as space on disk, not as file length ([905f65f](https://github.com/auron-labs/oxiclean/commit/905f65f9440006279a9793967d06adf39d481bf1))
* resolve clippy warnings ([07fb5ca](https://github.com/auron-labs/oxiclean/commit/07fb5caaa6a12cf548d04fff8d0e7dfc53ee7028))
* resolve LICENSE conflict markers ([2ce1119](https://github.com/auron-labs/oxiclean/commit/2ce111967dfb139b2b3fdb37f3df4cb290f136ee))
* revalidate writable update parent policy ([bda22e8](https://github.com/auron-labs/oxiclean/commit/bda22e846b284de313f705c557188b28af40ecf2))
* say a system cleanup step worked only when it did ([aa253d1](https://github.com/auron-labs/oxiclean/commit/aa253d1516bca5018cd86d463327b56d81d7f164))
* secure self-update staging and atomic replacement ([8c5da34](https://github.com/auron-labs/oxiclean/commit/8c5da345e8a521946142d15bcc9122a95f8a16ba))
* **security:** resolve privileged commands from trusted paths only (CWE-426) ([16a6e55](https://github.com/auron-labs/oxiclean/commit/16a6e55bac820ca21be34d883a5f5dcab60cc243))
* show control characters from outside text instead of acting on them ([ed51756](https://github.com/auron-labs/oxiclean/commit/ed51756b828298fc63334e816209efceb6413efb))
* sweep only flatpak-cache directories from /var/tmp ([daf2166](https://github.com/auron-labs/oxiclean/commit/daf2166b1a8aa5ebf0d9d310fa241ee6d4e59728))
* take a disabled snap revision only from the Notes column ([7ef7c5a](https://github.com/auron-labs/oxiclean/commit/7ef7c5af7820666bfe47800b554445c4ae4ff80e))
* tolerate non-dumpable processes in path-scoped busy checks ([4a0e7c2](https://github.com/auron-labs/oxiclean/commit/4a0e7c28b9edbbb74077dd4b7781b7be705d8299))
* update Cargo.lock to match Cargo.toml v1.0.1 ([7f6f86d](https://github.com/auron-labs/oxiclean/commit/7f6f86dea050e2d47a6155baafc1d0313dc5fc5f))
* update Cargo.lock to version 1.0.3 ([e4a737e](https://github.com/auron-labs/oxiclean/commit/e4a737e487bdb6db12f2175dddd3063d3796c521))
* **update:** download over HTTPS only and give up on a stalled transfer ([a27c17f](https://github.com/auron-labs/oxiclean/commit/a27c17fc6c6c08c662cbfa81924b181b0063f468))
* use literal Git pathspecs for project cleanup safety ([ed9ae3c](https://github.com/auron-labs/oxiclean/commit/ed9ae3ca3e382d1bb27ad8553211ea0b237d45bc))
* Void package-cache clean freed nothing on a normal run ([85d4e36](https://github.com/auron-labs/oxiclean/commit/85d4e36b26eb0ad292b678b6c4810e48b852dcee))


### Performance Improvements

* **dev:** drop the subprocesses and reuse the sizes the scan measured ([558725e](https://github.com/auron-labs/oxiclean/commit/558725e25aecaa068833079fc2db680fd431266e))
* reuse validated dev cache scan measurements ([b54a749](https://github.com/auron-labs/oxiclean/commit/b54a7490e931cf401427b3cd9ae51e17c72e4411))
* reuse validated trash scan measurements ([02b5b4f](https://github.com/auron-labs/oxiclean/commit/02b5b4f76bd5b46c2da7206d835b70f94ce70638))
* stop re-resolving paths while scanning and deleting caches ([6503de0](https://github.com/auron-labs/oxiclean/commit/6503de0617099f286c66c6e03030af9d4519ff8b))

## Changelog

For earlier release history and the comparison baseline, see [croaky-fx/oxiclean](https://github.com/croaky-fx/oxiclean).

## Unreleased

- Add opt-in stale project-artifact cleanup across supported build ecosystems.
- Add native stale temporary-file cleanup and explicit Docker cache cleanup.
- Extend development-cache coverage and tighten root, process, and deep-mode guards.
- Honor XDG trash roots and reuse validated deletion measurements.
- Harden installer resolution, self-update staging and replacement, and JSON output ownership.
- Add installer, release artifact, and guarded distro smoke regression checks.
- Rewrite repository documentation and CI/release configuration.
- Point installation, self-update, and packaging at auron-labs/oxiclean.
- Decline every destructive confirmation in `--json` mode unless `--yes` is given, as documented; orphan removal and `--dev --deep` re-download prompts no longer auto-approve.
- Limit the Flatpak `/var/tmp` sweep to top-level `flatpak-cache-*` entries, count the bytes it frees, and report when it fails.
- Detect AUR helpers, Flatpak and Snap only in the trusted directories commands run from; a tool that is only in `~/.local/bin` is no longer reported as detected.
- Report failures of `apk cache clean`, Flatpak unused-runtime removal and `eclean packages` instead of printing success.
- Print "Package cache freed" and "Nix store freed" in `--quiet` runs.
- Resolve Flatpak's user data under `XDG_DATA_HOME`, ignoring relative values as the XDG specification requires.
- Fix `--tmp` on aarch64, where directory opens used x86 flag values.
- Count Docker reclaimed space of 1 TB or more instead of reporting 0.
- Run the full Nix garbage collection (multi-user check, HDD guard, profile history) on NixOS too.
- Credit Snap, Portage, core-dump and Apport bytes only when their privileged delete succeeds.
- Show `--dev` rows for owner-cleaned tools only when the tool is installed, so "Will clean now" matches what is cleaned.
- Keep every cache `--dev` manages, including relocated uv, pip, Deno, ccache, Go and Composer caches, out of the `--cache` wipe.
- Match mount points containing spaces when detecting read-only roots and disk type.
- Reject `/usr/share`, `/usr/include`, `/usr/lib64`, `/usr/libexec` and `/lib32` as `--projects-root`.
- Require the exact version when self-update verifies a downloaded binary, and time out a hung self-check.
