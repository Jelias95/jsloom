<p align="center"><img src="assets/jsloom.svg" width="96" height="96" alt="Interwoven J, S and L"></p>

# JSLoom

[![CI](https://github.com/Jelias95/jsloom/actions/workflows/ci.yml/badge.svg)](https://github.com/Jelias95/jsloom/actions/workflows/ci.yml) · [Releases](https://github.com/Jelias95/jsloom/releases) · [MIT license](LICENSE)

**Run Node, Bun and Deno projects with the tools each checkout expects.** `jsl` reads existing manifests, pins and lockfiles. It finds or installs the runtime, syncs dependencies if needed and runs the selected script or task. No shell hook, daemon or global Node installation required.

```sh
jsl info       # See the selected tools, install status and available scripts
jsl run dev    # Install if needed, then run the project's dev script
```

[Install](#install) · [First run](#first-run) · [Worktrees and agents](#worktrees-and-agents) · [Native mode](#native-mode) · [Storage](#storage) · [Troubleshooting](#troubleshooting) · [Development](#development)

## Install

**macOS and Linux** (Intel/AMD x64 or ARM64)

```sh
curl -fsSL https://raw.githubusercontent.com/Jelias95/jsloom/main/install.sh | sh
```

**Windows x64** (PowerShell)

```powershell
irm https://raw.githubusercontent.com/Jelias95/jsloom/main/install.ps1 | iex
```

Check with `jsl --version`. **Rerun the installer to upgrade.** No administrator privileges, Node, Rust or GitHub account required. The [shell](install.sh) and [PowerShell](install.ps1) installers select the latest release, check its SHA-256 and run the new binary before replacing `jsl`. They don't edit shell profiles.

<details>
<summary>PATH, version pins and manual installation</summary>

- **macOS/Linux:** installs to `~/.local/bin/jsl`. If needed, add `export PATH="$HOME/.local/bin:$PATH"` to your shell profile and reopen the terminal.
- **Windows:** installs to `%LOCALAPPDATA%\Programs\JSLoom\jsl.exe` and updates this session's `Path`. Add that directory to your user `Path` for future sessions.
- **CI or custom directory:** set `JSLOOM_VERSION` (e.g. `2.3.0`) or `JSLOOM_INSTALL_DIR` (absolute directory) in the installer's environment.
- **Manual:** download the matching binary and `SHA256SUMS` from [GitHub Releases](https://github.com/Jelias95/jsloom/releases/latest), verify the digest, and put it on `PATH` as `jsl` (`chmod +x jsl`) or `jsl.exe`. Don't use `npm install jsl`: that name is unrelated. If you already have a `jsl` linter, choose a different directory.
- **Minimal systems:** copy the verified `jsl` binary into a directory on `PATH`. `curl` is only needed for the shell installer. JSLoom handles HTTPS and Unix archive extraction internally. Windows uses the built-in `tar.exe` to unpack Node.

**From source:** in this repository, run `cargo install --locked --path .` with Rust 1.89+ and a C compiler for bundled SQLite. Put Cargo's bin directory on `PATH`.

</details>

## First run

In an existing checkout, start with **`jsl info`**. It shows the runtime, manager, install status and a short list of scripts or Deno tasks. Use `jsl run` for the full list or `jsl info --json` for automation. None of these commands install dependencies or run project code.

Not sure what the first run will do? `jsl run --dry-run test` previews setup and hook policy without provisioning tools, installing dependencies or executing the script. The same option works on `exec`. It checks local inputs, not whether a binary will exist after installation or what the launched program will do.

In a **trusted** project, pick a script and run it. You don't need a separate install step. In a workspace, JSLoom installs at the root and runs the script in the selected member.

```sh
jsl run test                  # Sync if needed, then run test
jsl run test -- --help        # Forward arguments to the script
jsl exec tsc --noEmit         # Run an installed project binary
jsl node -p process.execPath  # Run the selected Node; no dependency sync
jsl which node                # Print the absolute local Node path; no download
jsl doctor                    # Check the recorded install against current inputs
```

The first run can download tools and packages. Later runs check the installed tree and hash project inputs. **Installs and scripts can execute code, use credentials and change files.** JSLoom is not a sandbox.

Use `jsl sync` to force a dependency install. `jsl install node@22` installs a **tool**, not the project's dependencies. For examples and options, try `jsl help run` or `jsl --help`.

For version ranges, spaces mean **and**, `||` means **or**. Use `>=22 <25` for Node 22 through 24. `>24 <25` matches no stable release: `>24` excludes the entire 24.x line.

<details>
<summary>Optional: speed up repeated runs without migrating</summary>

```sh
jsl prepare --dry-run --json        # Check the lock locally; doesn't install or run anything
jsl run --prepare --direct test     # Prepare a supported checkout and run test
jsl run --direct --no-sync test     # Repeat without allowing another install
```

The flags solve different problems. **`--prepare`** on `run` or `exec` uses [the locked installer](#prepare-a-worktree-without-migrating) instead of your manager's installer. **`--direct`** on `run` or `isolate` avoids starting a manager for plain commands such as `node test.cjs` or `tsc --noEmit`. It doesn't change how dependencies are installed. Put flags before the script name.

Direct execution preserves the package directory, workspace binary search path, forwarded arguments, exit status, `INIT_CWD`, `npm_package_json` and `npm_lifecycle_event`/`npm_lifecycle_script`. It doesn't reproduce every manager-specific environment variable or plugin. Scripts with shell syntax, quotes, pre/post hooks, Plug'n'Play or a Bun-only runtime keep their usual runner. Use plain `jsl run test` for exact manager behavior.

</details>

### Which mode should I use?

| | Existing package manager | JSLoom native |
|---|---|---|
| Choose it for | Existing repositories, workspaces, private registries, custom manager features | Standalone projects using supported public npm packages and local libraries |
| Selection | Existing npm, pnpm, Yarn, Bun or Deno configuration | A `jsloom.lock` at the project root |
| Installation | Delegated to the project's manager | JSLoom resolves, verifies and stages dependencies |
| Install scripts | Manager policy | Blocked until explicitly approved |
| New files in an existing repo | No JSLoom configuration or lockfile | `jsloom.lock`; migration keeps the original lock |

There is **no automatic migration**. Existing checkouts without a manager signal still use npm.

### Start a new project

Run **one** of these in an empty directory:

| Command | Result |
|---|---|
| `jsl init` or `jsl init node` | Node with JSLoom's installer: `package.json` and `jsloom.lock` |
| `jsl init bun` | `bun init --minimal --yes`, including Bun's type definitions and lockfile |
| `jsl init deno` | `deno init --empty`, including `main.ts` and a `dev` task in `deno.json` |
| `jsl init --manager pnpm` | Node with a pinned pnpm manager. Also accepts `npm` or `yarn`. |
| `jsl init node --manager bun` | Node with Bun managing dependencies. Records Node in `engines.node`. |

**Upgrading from 2.x:** `jsl init` now defaults to native Node instead of pnpm. Use `jsl init --manager pnpm` for the old behavior. Existing `jsl init --native` scripts still work.

Teammates don't need JSLoom to use the Bun or Deno projects. For example, after `jsl init deno`, both `jsl run dev` and `deno task dev` start the same watcher. Use `jsl exec deno test` to run Deno's built-in test runner; `jsl run test` runs a task named `test` if defined. JSLoom doesn't add Deno permission grants. Use `jsl add is-odd` for npm packages or `jsl add jsr:@std/assert` for JSR; `-D` requires `package.json`.

### Deno workspaces

Point `jsl` at a member, or run it from anywhere inside one:

```sh
jsl -C packages/api info --json       # Workspace root, selected package and tasks
jsl -C packages/api add jsr:@std/path # Edit that member; share the root lock
jsl -C packages/api run test          # Prefer the member's task over the root's
jsl exec deno task -r check           # Ask Deno to run across the workspace
jsl sync --offline                    # Require a lock and cached dependencies
```

JSLoom reads `workspace` in `deno.json` or `deno.jsonc`, including explicit members, `*`, `**` and `!` exclusions. Members can use Deno configuration, `package.json`, or both. Deno tasks take precedence over package scripts in the same directory. A member inherits missing tasks from the root. `jsl pin deno@2` pins the entire workspace, even from a member.

`scan` reports one project per workspace and keeps separate Git checkouts independent. Changing a sibling manifest invalidates `run --no-sync` across that workspace. `sync --locked` requires the configured lockfile (default `deno.lock`); `sync --offline` also requires an installed runtime and a populated Deno cache. These modes and `isolate` reject `lock: false`. Keep local lock and import-map paths within the project.

### Everyday commands

| Task | Command |
|---|---|
| Browse projects, branches and installed tools | `jsl` or `jsl dashboard` |
| Work in a different directory | `jsl -C packages/ui run build` |
| Add a runtime or development dependency | `jsl add zod` · `jsl add -D typescript` |
| Remove a dependency | `jsl remove zod` |
| Check for updates | `jsl outdated` · `jsl outdated --all` |
| Explain locked dependencies without installing | `jsl tree` · `jsl why is-number` |
| Export an offline CycloneDX 1.6 inventory | `jsl sbom --production > bom.json` |
| Check locked packages against npm advisories | `jsl audit --online` (shares package names and versions) |
| Install a managed runtime or manager | `jsl install node@22` · `jsl install pnpm@10` |
| Resolve a local Node executable without downloads or shims | `jsl which node` · `jsl which node@22 --json` |
| Pin the current project | `jsl pin node@24`, `jsl pin bun@1` or `jsl pin deno@2` writes the corresponding exact version file |
| Run a standalone package through npm, possibly downloading it | `jsl x prettier@3 --version` |
| Install a persistent CLI in an isolated npm prefix | `jsl tool install prettier@3` |
| Inspect command-specific flags | `jsl sync --help` |

`exec` searches project `.bin` directories up to the workspace root or uses modern Yarn's binary-only runner. Unlike `x`, it won't request a standalone package. Tool launchers live in `$JSLOOM_HOME/bin`; installing a tool with the same executable name replaces that launcher.

## Worktrees and agents

Use `-C` to target a checkout explicitly. Use `--json` rather than parsing the dashboard. The following example assumes a sibling worktree named `feature` with a `test` script:

```sh
jsl -C ../feature info --json
jsl -C ../feature worktrees --json
jsl -C ../feature doctor --json && jsl -C ../feature run --no-sync test
```

```sh
jsl run --dry-run --json test               # Inspect setup, downloads and hook policy
jsl run --no-sync --report ../run.json test # Write a new file; preserve child output
```

A preview returns `state: "planned"` or a nonzero `state: "blocked"` with a reason. `setup.expected` describes the likely installer given current inputs. The `may_*` fields describe permissions, not a guarantee that a download or write will occur. `--no-sync` prevents an install even if inputs change after inspection. `--prepare` prevents install hooks, not execution of the requested script.

Use `--report FILE` on `run` or `exec` to distinguish a child failure (`{"phase":"child","exit_code":1}`) from a JSLoom setup or launch error (`{"phase":"jsloom","error":"…"}`). Pick a new file outside the checkout; relative paths resolve after `-C`. With reports `jsl` waits for the launched command instead of replacing itself. The child keeps its stdout, stderr and exit status. Missing or incomplete reports are errors, not success. Pass literal script flags after `--`, for example `jsl run test -- --json`.

**Agent decision path**

1. Inspect `info --json`. Confirm `root`, `package`, `checkout.branch`, `runtime`, `manager` and `scripts`. `selected_node` and `selected_manager` describe verified local Node and Bun/Deno installations; `installed_*` describes the last sync. An unverified tool can be null. A detached HEAD has a null branch. Outside Git, `checkout` can be null.
2. If `doctor --json` exits zero with `status: "ready"`, **skip sync** and go to step 4. For `not synced`, `missing dependencies` or `inputs changed`, continue to step 3. For `interrupted`, see [recovery](#troubleshooting). Stop on unexpected errors or missing JSON.
3. Only install if authorized. Use `jsl sync --locked` for native or Deno locks. For standalone Node or Bun checkouts, `jsl prepare --dry-run --json` checks local compatibility. If compatible, `jsl prepare --json` installs without running install hooks or migrating. Otherwise use `jsl sync` for the original manager **only** if lifecycle scripts and possible lockfile edits are authorized. Stop on new build permissions or unexpected errors. Rerun `doctor` before continuing.
4. Use `run --no-sync` or `exec --no-sync` for the actual task. They refuse provisioning or a stale install. They **do not** prevent the launched code from writing files or accessing the network. The launched program's exit status is returned.

`jsl worktrees --json` lists projects from the same Git repository, including linked worktrees outside the current directory. It doesn't list empty checkouts. `jsl scan ~/repos --depth 6 --json` discovers projects across repositories. Both return arrays. `jsl list --cached --json` is inventory only, not proof of readiness. Use `jsl doctor --all --json` for recorded installations.

Concurrent launches serialize preparation, then run together. Dependency edits, installs and sleep need exclusive access. Use separate worktrees for agents writing to the same build outputs. Programs started outside JSLoom or closing inherited lock descriptors aren't protected. On Windows `jsl` holds the lease until the child exits; detached descendants can outlive it.

### Prepare a worktree without migrating

```sh
jsl -C ../feature prepare --json
jsl -C ../feature run --no-sync test
jsl -C ../second prepare --offline   # Same store, no downloads
```

`prepare --dry-run --json` reports `state: "compatible"` and the active package count, or `"blocked"` with a `reason` and nonzero exit status. This checks the local manifest, lock, known build requirements and tree ownership, not tool availability, archive contents or cache completeness. A later install can still refuse an archive. Treat missing JSON as an error.

`prepare` uses JSLoom's installer for a full development install from an existing [supported lock](#migrate-an-existing-project). It leaves the original manifest and lock alone, adds no tracked files and keeps the project's script runner. Unlike `sync`, this builds a Node-compatible layout, not necessarily your manager's exact layout. Use `sync` for workspaces, local links, custom configuration, production installs or dependencies requiring install hooks. `prepare` refuses unsupported inputs instead of silently switching installers.

`state: "prepared"` means JSLoom published a tree; `"current"` means it reused one. The `key` identifies the normalized locked graph, platform, selected tools and sharing mode. Run `prepare` again after changing branches. Script-only changes can reuse a managed tree. A current tree is **not** a file-by-file audit of local edits. For a clean run use `isolate`.

Packages are expanded once per integrity digest across projects and lock formats. Fresh installs verify the expanded files while copying or cloning them. Use `prepare --hardlink` **only for trusted worktrees** on the same filesystem. Changing shared files can damage other installs. Plain `prepare` switches back to private files. `--offline` requires installed tools and cached packages.

### Test a commit without creating a worktree

```sh
jsl isolate test                         # HEAD, excluding uncommitted edits
jsl isolate --ref main --offline test    # Local revision; no fetch
jsl isolate --ref HEAD~1 test -- --watch
```

`isolate` uses `git archive`, prepares private dependencies under `$JSLOOM_HOME/sessions`, sets `JSLOOM_COMMIT`, runs the script and removes the snapshot even on failure. It uses the same lock restrictions as `prepare` for Node and Bun. Deno requires the configured workspace lock and uses `deno install --frozen` with `--cached-only` when offline. Git archive attributes apply; Git metadata and submodule contents are unavailable. Symlinks and tracked `node_modules` are rejected.

**Not a sandbox:** only run trusted commits. Scripts inherit your user permissions, environment and network access even with `--offline`. After a forced termination, preview `jsl gc` and use `jsl gc --apply` when idle to remove leftover snapshots.

## Tool selection

**Node**, in priority order: `devEngines.runtime` or `engines.runtime` for Node, `.node-version`, `.nvmrc`, `volta.node`, ancestor version files up to the Git boundary, `engines.node`, then `lts/*`. An exact pin is the reproducible choice.

JSLoom chooses the highest compatible **local** Node across managed, fnm, nvm and system installations. Managed wins a version tie. Installing an older Node for another checkout won't downgrade an unpinned project. A newer matching local release can change selection; `doctor` flags a mismatch with the last sync. Pin an exact release to prevent drift. `JSLOOM_MANAGED_ONLY=1` disables borrowing. Downloads are verified against the official SHA-256 manifest over HTTPS.

`jsl which node` resolves the same project, inherited ancestor or explicit `node@SPEC` selection without downloading, running project code or activating shims. It works without a project and prints an absolute executable path suitable for subprocesses. With `--json`, it returns `spec`, `selected_node` (`version`, `source` and the same bin-directory `path` as `info`) and `executable`. If no matching local Node is installed, `selected_node` and `executable` are null and the command exits 1 with an actionable error; install the runtime or run in a trusted project to provision it.

**Manager:** `jsloom.lock` selects native mode. Otherwise JSLoom reads `packageManager` and the manager lockfile. Conflicting signals stop the command. `--manager` is for unpinned projects. Unpinned pnpm uses 10, Bun uses 1, Deno uses 2 and Yarn uses 1 or 4 based on configuration. Manager pins must be numeric, not URLs.

If the selected Node already bundles the exact pinned npm version, JSLoom uses it directly. A checksum pin still requires separate verification.

**Bun and Deno:** JSLoom downloads official platform binaries and verifies SHA-512 without invoking Node or npm. It can also reuse compatible tools under `$BUN_INSTALL/bin` or `~/.bun/bin` and `$DENO_INSTALL/bin` or `~/.deno/bin`. Bun honors `.bun-version` and explicit Node requirements. Deno reads `.deno-version` before `.dvmrc`. Inspection uses cached binary identities rather than executing tools. This also applies to borrowed Node on Windows.

**Alpine and minimal Linux:** use the same `jsl init`, `jsl init bun` and `jsl init deno` commands. Native Node initialization creates the project immediately; the first command that needs Node provisions it. A compatible local tool can be reused. To preinstall a private version, run e.g. `jsl install deno@2.9.9`. No `apk`, `sudo` or shell activation needed.

On musl, or if the upstream binary won't start with the system libraries, JSLoom downloads a shared private loader and libraries from [Distroless](https://github.com/GoogleContainerTools/distroless) and [patchelf](https://github.com/NixOS/patchelf). It verifies [pinned SHA-256 digests](src/linux.rs) and adjusts only the staged executable. Managed Linux runtimes use the glibc ABI for native addons. System runtimes and libraries are untouched.

You can mount a warmed Linux runtime cache at different absolute `JSLOOM_HOME` paths on the same architecture, even offline. Linux embeds an absolute loader path. On first use at a new path, JSLoom needs write access and space for one copy of each affected executable. The original executable and shared libraries stay in place. This doesn't relocate registered checkouts or shell activation; rerun `jsl env` for the new path.

`deno.json` and `deno.jsonc` work without `package.json`. A Node manager pin or lock keeps the Node/Bun workflow. Otherwise an explicit Deno workspace selects Deno, including its package-only members. In standalone mixed projects, package scripts take precedence over automatic Deno detection. Use `--manager deno` to select Deno explicitly where no manager is pinned. Use `sync` and `run`, not native migration or `prepare`. `jsl node`, `jsl x` and `jsl tool` explicitly request Node even in a Deno or Bun project.

**Lockfile writes:** a fresh locked npm checkout uses `npm ci`. An existing npm install uses `npm install`, which can update its lockfile. Other locked managers use frozen or immutable mode. `--locked` applies to native and Deno projects, not npm.

### Optional shell activation

```sh
eval "$(jsl env)"        # Enable for this Bash or Zsh session
node -v                  # Follows project selection at invocation time
eval "$(jsl env --off)"  # Remove JSLoom's shims from PATH
```

On Windows use `jsl env | Invoke-Expression` in PowerShell and `jsl env --off | Invoke-Expression` to deactivate.

Activation adds shims for `node`, `npm`, `npx`, `pnpm`, `yarn`, `bun` and `deno`. Changing directories doesn't execute code. Invoking a shim can install a tool but doesn't automatically sync dependencies. Keep one `PATH` manager in charge: avoid competing fnm/nvm auto-switch hooks. JSLoom never edits your shell profile.

## Inspect and audit dependencies

`jsl tree` shows the locked graph; `jsl why NAME` explains a dependency. Neither runs project code, installs packages or queries a registry. Use `--production` to exclude dependencies reachable only from development dependencies and `--json` for automation.

`jsl sbom` writes a deterministic CycloneDX 1.6 JSON bill of materials to stdout. It identifies each locked installation by location, includes npm package URLs and archive hashes, and preserves dependency edges even for aliases and nested copies. Omit `--production` to include development dependencies. This describes the lock, not the files currently on disk. Treat the output as private if it includes internal package names.

```sh
jsl why is-number --json
jsl sbom --production > bom.json
jsl audit --online --production --severity high
jsl audit --online --save ../advisories.json
jsl audit --offline ../advisories.json --max-age 86400 --json
```

`--online` explicitly sends the deduplicated package names and versions to the configured [npm registry](#proxies-and-mirrors) bulk advisory endpoint. **This can include private package names.** JSLoom doesn't read npm credentials, follow audit redirects or fall back to the public registry if a mirror fails. `--all` checks all registered installations, not just the current directory. It needs permission to send their combined inventory if used online.

For offline CI, `--max-age 86400` accepts a snapshot up to 24 hours old, measured in seconds from its recorded `checked_at` time, not the file's modification time. Older snapshots fail with exit `2` instead of silently passing or contacting a registry. Omit the limit to replay historical data. Offline JSON includes `snapshot_age_seconds`; future timestamps and missing versions are always rejected.

Keep snapshots private. Only load a snapshot you trust: it records the queried versions, response and time, not an independently signed or continuously updated database. An older snapshot cannot find newly published advisories. Neither mode edits dependencies or runs `audit fix`.

Exit `0` means no findings at or above the threshold, `1` means findings meet it, and `2` means the audit couldn't complete. Lower-severity findings remain visible. Review the dependency path and affected range, update the direct dependency that brings it in, then rerun the audit. This checks known advisories, not malware or whether vulnerable code is reachable.

These commands use native locks and the [supported lock import formats](#migrate-an-existing-project). Unsupported graphs are errors, not clean scans. Keep using your manager's audit command for unsupported projects and manager-specific policies.

## Native mode

Try a new project without a separate package manager:

```sh
mkdir loom-demo && cd loom-demo
jsl init
jsl add is-odd
jsl node -p 'require("is-odd")(3)'   # true
jsl sync --offline
```

Commit `package.json` and `jsloom.lock`. A bare add saves a caret range. Resolution prefers compatible locked versions and otherwise chooses stable public npm releases. Required peers can be installed without making them direct dependencies. Optional peers constrain an existing host but don't create one. Conflicts or unsupported nested contexts stop installation rather than silently ignoring peer requirements.

`jsl run` uses `/bin/sh` on Unix and bundled `npm run` on Windows. It exposes local binaries and runs the corresponding `pre` and `post` scripts. `jsl x` and `jsl tool` still use npm.

### Migrate an existing project

Start in a clean, disposable worktree. Keep the original manifest and lock in version control.

```sh
jsl migrate --dry-run --json            # Local graph checks; no downloads
jsl migrate --dry-run --verify --json   # Also inspect actual archives outside the checkout
```

Review `from`, `active_packages`, `requires_build` and `move_node_modules`. Verification can populate the cache but never runs hooks. Without `--verify`, script detection relies on lock metadata. If `move_node_modules` is true, use a fresh worktree or move the unmanaged tree aside yourself. JSLoom won't replace it.

```sh
jsl migrate --verify       # Create jsloom.lock; retain the source lock
jsl sync --locked         # Install the imported graph
jsl doctor
```

Import supports npm package-lock and shrinkwrap v2/v3, single-importer pnpm v9 with exact snapshots, Yarn Classic v1 registry locks with strong integrity hashes, and Bun text locks v1/v2 including nested registry packages. Registry aliases such as `legacy@npm:is-number@5.0.0` retain the real package identity. Keep modern Yarn, binary Bun locks, workspace graphs, private registries, patches, Git dependencies, local tarballs, `prepare` and implicit `binding.gyp` builds on their original manager.

For pnpm, plain and peer-qualified snapshots are supported when each package version has one unambiguous context and the same peer hosts are visible from Node. This includes optional peers and locked, automatically installed root hosts. Conflicting versions, missing hosts and multiple contexts for one package version are rejected. Keep those projects on pnpm. Export to pnpm still refuses peer graphs.

### Approve install scripts

If a sync stops with `install scripts blocked`, review the listed code before approving it:

```sh
jsl sync --locked --allow-build esbuild@0.25.11
```

Use the **exact real package name and version** reported for your graph, not an alias. Repeat `--allow-build` for other trusted packages or use `--allow-build root` for project scripts. Approval applies only to this invocation of `sync`, `add` or `remove`. Hooks cannot run with `--offline` or `--hardlink`.

Dependency `preinstall`, `install` and `postinstall` hooks run dependency-first in staging. Root hooks run after file exchanges and before registry commit. Hooks run as your user. Failure rolls back managed exchanges, **not** arbitrary changes to source files, linked libraries or external systems.

### Link a local library

```sh
jsl add ../shared
jsl add -D tools@file:./tools
```

Direct relative `file:` directories are live links. Source edits are visible immediately. A changed linked manifest requires `jsl sync` without `--locked`. Install the library's dependencies and build it in its own directory. JSLoom doesn't install through links or run linked-project hooks. Absolute paths, symlink redirects and links to ancestors are rejected.

### Roll back or export

```sh
jsl migrate --rollback --dry-run
jsl migrate --rollback
jsl sync
```

Rollback removes only an unchanged imported lock after checking the original lock digest and reconstructed graph. It won't discard later dependency edits. To keep an edited graph, export a new lock into an existing directory:

```sh
jsl export --manager pnpm --output-dir ../target --dry-run
jsl export --manager pnpm --output-dir ../target
```

Export writes a lockfile, not the manifest or dependencies. It never overwrites a file or switches the current backend. Supported targets are npm, pnpm and Yarn Classic. Local links and `npm:package@range` aliases require npm export. Preserve the relative layout for local libraries.

## Proxies and mirrors

No project files required. Set only what you need in your shell or CI environment:

```sh
export HTTPS_PROXY=http://proxy.example.org:8080
export NO_PROXY=mirror.example.org,.internal.example.org
export JSLOOM_NODE_MIRROR=https://mirror.example.org/node/dist
export JSLOOM_REGISTRY=https://mirror.example.org/npm/
```

| Setting | JSLoom downloads |
|---|---|
| `JSLOOM_PROXY` | Overrides `HTTPS_PROXY`, `ALL_PROXY`, then `HTTP_PROXY` (lowercase variants first). Supports HTTP CONNECT, HTTPS and SOCKS proxies. |
| `JSLOOM_NO_PROXY` | Overrides `no_proxy` / `NO_PROXY`. Comma-separated exact hosts, `.example.org` for subdomains, or `*` for all hosts. |
| `JSLOOM_CA_BUNDLE` | Absolute path to a PEM bundle, otherwise `SSL_CERT_FILE`. Replaces the built-in roots; include all required CAs. |
| `JSLOOM_NODE_MIRROR` | Node distribution directory containing `index.json` and `v*/`. Also recognizes `NVM_NODEJS_ORG_MIRROR` and `FNM_NODE_DIST_MIRROR`. |
| `JSLOOM_REGISTRY` | npm-compatible mirror for native packages and managed Bun and Deno archives. Also recognizes `npm_config_registry` and `NPM_CONFIG_REGISTRY`. |
| `JSLOOM_MIRROR` | One gateway for all JSLoom downloads, including private Linux libraries. `https://cache.example.org/public` maps `https://nodejs.org/dist/index.json` to `https://cache.example.org/public/nodejs.org/dist/index.json`. |

Service-specific `JSLOOM_*` URLs win over the gateway, then inherited settings. Use trusted HTTPS bases without credentials, query strings or fragments. JSLoom doesn't retry a failed mirror at the original host. Checksums and lock integrity still apply, but a mirror serving both metadata and archives is a trust source. Native locks keep canonical npm URLs; this isn't private registry authentication.

JSLoom passes explicit proxy, CA and registry settings to delegated tools through their environment. Their own lock URLs, credentials and network policies still apply. Both release installers accept `JSLOOM_MIRROR` and `JSLOOM_PROXY` once the script is running. The shell installer uses curl and also accepts `JSLOOM_NO_PROXY` and `JSLOOM_CA_BUNDLE`; PowerShell uses system certificate trust.

## Storage

By default, data lives in `$XDG_DATA_HOME/jsloom` or `~/.local/share/jsloom` on Unix and `%LOCALAPPDATA%\jsloom` on Windows. Override it with an absolute `JSLOOM_HOME`. Runtimes, managers, caches, registry and leases are shared by commands using that home. Each checkout has its own installed tree.

Native installs and `prepare` look for tarballs in JSLoom's store, its npm cache, your npm cache and Yarn Classic's v6 cache. Set an absolute `npm_config_cache` or `YARN_CACHE_FOLDER` to override the default cache roots. JSLoom reads external archives without modifying them, verifies each against the lock's SHA-512 or SHA-256 digest and never collects them. A digest mismatch stops installation. `JSLOOM_MANAGED_ONLY=1` disables external cache and runtime borrowing. Expanded pnpm and Bun stores aren't a substitute for verifiable archive bytes.

Missing tarballs download in bounded parallel batches over HTTPS. Native resolution fetches each name's metadata once per command, even for aliases and different version ranges. Up to eight staging workers create private files using copy-on-write where supported. These optimizations don't replace a package manager's own installer when `sync` runs in compatibility mode.

The SQLite registry keeps its write-ahead log between commands so every short-lived client doesn't need to checkpoint it. Don't delete `registry.db-wal` or copy only `registry.db` for a backup. Use SQLite's `.backup` command for a consistent registry snapshot.

Some npm tarballs contain both `package/./dist/index.js` and `package/dist/index.js`. Native extraction keeps one regular file when the bytes and executable status agree. A conflicting entry stops staging instead of overwriting the first file. Both entries count toward archive limits.

| Command | Effect |
|---|---|
| `jsl sync --locked` | Require an existing native or Deno lock and reject dependency drift |
| `jsl sync --offline` | Also require the installed runtime and cached dependencies |
| `jsl sync --hardlink` | Explicitly share read-only files across trusted native checkouts on one filesystem |
| `jsl storage` | Count allocated blocks (logical file sizes on Windows), counting hardlinks once; reflink sharing isn't measurable here |
| `jsl sleep ./old-app` | Preview removal of a managed root `node_modules` |
| `jsl clean --inactive 90d` | Preview sleeping installs inactive through JSLoom |
| `jsl clean --unused` | Preview forgetting missing projects |
| `jsl gc` | Preview eligible runtime and cache cleanup and missing checkouts |

**Hardlinks:** changing permissions and writing to a shared file can damage every linked checkout. Use ordinary `jsl sync` to return to isolated files.

**Cleanup:** review the preview before adding `--apply`. Sleep removes everything inside the registered root `node_modules`, including manual edits. It requires a matching directory identity, marker and lockfile. It skips PnP and leaves nested workspace installs alone. The next normal run restores dependencies, subject to build approval. Activity outside JSLoom isn't tracked.

GC gives runtimes and caches a 30-day grace period. It protects selected and explicitly kept runtimes, doesn't prune the native store or external manager stores, and never removes Git metadata or live worktrees. Abandoned disposable snapshots have no grace period. Collection requires exclusive access.

### Dashboard keys

`jsl` opens the inventory in a terminal; piping prints a live table. Use **j/k** or arrows to move, **/** to filter, **s** to sort, **w**, **b** or **v** to scope by repository, branch or Node selection, **Enter** to measure the selected tree, **Esc** to clear filters, **r** to rescan, **c** to print a quoted `cd` command and **q** to quit. Discovery doesn't adopt existing installations.

## Troubleshooting

| Symptom | Next step |
|---|---|
| Wrong version or manager | Check `jsl info --json` from the exact package. Resolve conflicting pins or lockfiles rather than forcing a manager. |
| `not synced`, `inputs changed` or missing dependencies | Run `jsl sync` in a trusted checkout. For native locks, use `--locked` to reject drift. |
| `project busy` | Wait for active scripts or use another worktree. Don't remove lease files. |
| `interrupted` | Keep the same data home and `.jsloom-stage-*` directory. Run `jsl sync` to restore uncommitted exchanges, then retry any interrupted edit. |
| Recovery detects a changed file | Preserve both copies and reconcile the edits. Never discard staging blindly. Recovery covers process interruption, not power loss or arbitrary external writes. |
| `jsl` resolves to the wrong program | Check `type -a jsl` and use the installed binary's absolute path. |

**Upgrading from nv 1.x:** the executable, environment variables, data directory and lockfile have changed. Finish pending installs in the old tool first. Disable old shell activation, use `JSLOOM_HOME` for the new home and rename the native `nv.lock` to `jsloom.lock` before running JSLoom. The lock format is unchanged. For a fresh registry, use a clean checkout or preserve the old `node_modules` elsewhere before syncing. Never rename `~/.nv` wholesale: it may belong to NVIDIA.

## Development

Submit changes by pull request. The **JSLoom checks** gate requires formatting, lint, unit, model, integration, solver, mutation, real-manager and desktop release jobs to pass on an up-to-date branch. Resolve review conversations before merging.

The [dependency security workflow](.github/workflows/security.yml) checks `Cargo.lock` against RustSec on pull requests, pushes to `main` and daily. Known vulnerabilities and unmaintained crates fail the check. Run `cargo audit --deny unmaintained` locally with `cargo-audit` installed. This checks JSLoom itself, not the JavaScript projects it manages.

**CLI simplicity is a review requirement.** Keep the everyday path `jsl info` → `jsl run <script>` without new flags, configuration files or shell setup. Prefer existing commands and safe automatic detection. Never infer permission to run hooks, migrate a project or delete data just to save a step.

For any new command or flag, the PR must show the user task, explain why existing behavior can't handle it safely, and include a before/after example. Keep advanced options in command-specific help. Test the user-visible behavior and preserve existing script arguments, exit codes and JSON contracts.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
uvx ruff@0.17.7 format --check tests bench
uvx ruff@0.17.7 check tests bench
cargo test --locked
cargo build --locked --release
export JSLOOM_BIN="$PWD/target/release/jsl"
python3 -B tests/agents.py
python3 -B tests/network.py
python3 -B tests/insight.py
python3 -B tests/preview.py
python3 -B tests/native.py
python3 -B tests/node_selection.py  # `which`, LTS borrowing and a managed Node 22 download
python3 -B tests/runtimes.py        # Real Bun and Deno, including a Git snapshot
python3 tests/model.py
uv run --no-project --with z3-solver==4.15.4.0 python tests/proofs.py
for pm in npm pnpm yarn bun; do python3 -B tests/managers.py "$pm" || exit 1; done
python3 bench/launch.py --binary "$JSLOOM_BIN" --projects 100 --runs 21 --check
python3 -B bench/resolve.py --binary "$JSLOOM_BIN" --baseline /path/to/older/jsl express@4.21.2
```

Integration tests need Git, Python 3 and a real Node distribution with npm. The [migration matrix](tests/managers.py) additionally needs network access and the selected tools on `PATH`; see the [CI workflow](.github/workflows/ci.yml) for versions.

`python tests/desktop.py /path/to/jsl` exercises managed Node, shims, npm, migration, offline installs, hardlink cleanup, script arguments, package executables, sleep and rollback in a temporary project. It also launches Bun, pnpm and Deno and checks local and inherited Deno tasks from a workspace member. Alpine jobs cover both system runtime reuse and [rootless startup](tests/rootless.sh) on a read-only image with no runtimes, followed by a disconnected run at a different mount path. [Network tests](tests/network.py) use local HTTPS and CONNECT servers and require OpenSSL on Linux x64.

For the same targeted mutation check as CI, install [cargo-mutants](https://github.com/sourcefrog/cargo-mutants) 27.1.0 and run `bash tests/mutations.sh` on Linux. It mutates initialization choices, Node version selection, dependency lookup, platform selection, name validation and Bun lock import, then runs the Rust tests. Inspect surviving changes in `mutants.out/` and add a behavioral assertion or simplify redundant code. The gate covers these decisions, not every branch in the CLI.

`bench/launch.py` reports warm launch median and p95. Linux x64 release CI checks the median direct runner against Node and npm on the same runner. `bench/resolve.py` measures a native `add` in fresh homes with empty caches and rejects comparisons if the lock bytes differ. Use exact package versions; network latency is included.

The [lock reader experiment](bench/lockread) is separate from production. Run `bash bench/lockread/run.sh` on Linux x86-64-v3 with Blood 0.0.19, Clang 18, Rust 1.100.1, Python 3 and GNU time. It compares Blood's JSON document reader with Rust `serde_json` DOM, typed and streaming readers on a pinned npm CLI lockfile. Each sample reads the file once and parses it 64 times. A Python reference checks the aggregate of path and version lengths. This measures parsing and field access, not installation, dependency resolution or full semantic equivalence. Blood is not required to build or run JSLoom.

The [dispatch experiment](bench/dispatch) tests the cost of delegating real commands. On x86-64-v3 Linux with `musl-dev` (or `BLOOD_MUSL_SYSROOT`), the Rust `x86_64-unknown-linux-musl` target, Blood 0.0.19, Clang 18, Python 3, JSLoom and the chosen managers on `PATH`, run `bash bench/dispatch/run.sh --runs 31 --managers npm bun deno`. It uses disposable, pre-synced projects and checks forwarded arguments, child exit codes and stale installations. Results are median milliseconds, not installation timings.

Both experimental binaries read only the current directory's simple JSON script or task definition. `plan` prints the selected command, `delegate` replaces the process with the manager, and `guarded` replaces it with the real `jsl run --no-sync`. Only the guarded path retains JSLoom's runtime selection, state checks and leases. These POSIX experiments are not replacements for `jsl`: no workspace discovery, JSONC, runtime provisioning or native installation is implemented in the benchmark front ends.

For installation comparisons, run `python3 -B bench/prepare.py /path/to/bun-project --binary "$JSLOOM_BIN" --runs 11` with Bun and GNU time installed. It copies only `package.json` and `bun.lock` into temporary directories, warms isolated caches, then reports median fresh and already-prepared times and peak RSS from separate fresh runs. Use a standalone supported graph. These benchmarks accept `--baseline /path/to/older/jsl` for interleaved comparisons.

For first-install timings, run `python3 -B bench/first.py /path/to/npm-project --binary "$JSLOOM_BIN" --baseline /path/to/older/jsl`. Use a supported standalone `package-lock.json` and an installed Node with npm. It runs `npm ci --ignore-scripts` in a temporary copy, then compares native `sync --locked` and adaptive `prepare` with an empty or populated npm cache. Each sample gets a new checkout and JSLoom home; results are median milliseconds including network time.

**Code map:** [CLI options](src/cli.rs) · [dispatch](src/main.rs) · [setup](src/cli/setup.rs) · [reports](src/cli/report.rs) · [project selection](src/project.rs) · [launch and sync policy](src/backend.rs) · [compatibility](src/manager.rs) · [native installer](src/native/install.rs) · [hook policy](src/native/hooks.rs) · [recovery](src/native/publication.rs) · [registry](src/registry.rs) · [inventory and health](src/registry/inventory.rs)

The [lease model](tests/model.py) explores 419 reachable states with concurrent launchers, an editor, a disposable process tree and garbage collection. Removing the preparation gate or lease inheritance must produce counterexamples. [Z3 checks](tests/proofs.py) cover file exchange and recovery invariants, compare the CLI against 144 peer graphs, 360 migration cases and 125 manager selections, and detect the removal of each of six migration guards. Separate exhaustive checks exercise 64 combinations of Node pins and Git boundaries and 32 combinations of Deno membership, task inheritance and checkout boundaries.

These are bounded models and differential tests, not a proof of the entire implementation. They assume atomic filesystem operations, SQLite transactions and kernel locks. The [native integration suite](tests/native.py) also kills a live installer after publication and checks recovery of the previous files and dependency tree.

Regression fixtures draw on [npm ci](https://github.com/npm/cli/blob/latest/test/lib/commands/ci.js), [pnpm lock import](https://github.com/pnpm/pnpm/blob/main/pnpm/crates/lockfile-import/src/npm/tests.rs), [removed optional dependencies](https://github.com/npm/cli/issues/10442), [platform packages](https://github.com/npm/cli/issues/10043) and [alias ambiguity](https://github.com/pnpm/pnpm/issues/18903).

## License

JSLoom is available under the [MIT License](LICENSE).
