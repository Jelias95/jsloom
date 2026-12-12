# nv

Run an existing JavaScript project with its own Node version and package manager. One Rust executable; no shell hooks, daemon, global Node installation or new project file required.

```sh
cd ~/repos
nv                       # read-only browser of projects in this directory and your inventory
cd path/to/trusted-checkout
nv info                  # inspect selection; no downloads
nv run                   # list this package's scripts without installing anything
nv run dev               # provision Node + manager, sync if needed, run package script
nv run test -- --help    # pass flags through to the script
nv exec tsc --noEmit     # use the project's installed CLI, not a global or npm exec
```

Existing projects stay in **compatibility mode**: no nv manifest, extra lockfile or migration. An optional **native backend** uses `package.json` and `nv.lock` instead of delegating installs. **Run commands only in trusted projects.** Installation and scripts can execute code, use registry credentials and change files. Discovery never installs packages. nv doesn't sandbox commands or change your shell unless you opt in.

## Install

Linux/WSL2 with glibc, `curl`, `tar`, gzip and CA certificates. The release binary is for x86-64, built on Ubuntu 24.04. Linux arm64 is supported in source but untested.

```sh
gh release download v1.1.0 -R Jelias95/nv -p nv-linux-x86_64
install -Dm755 nv-linux-x86_64 ~/.local/bin/nv
nv --version
```

Alternatively, with Rust 1.89+ and a C compiler for bundled SQLite, run `cargo install --locked --path .`. Keep the installation directory on PATH. On WSL, keep your repositories and caches on the Linux filesystem.

## Native mode (opt-in)

```sh
mkdir demo && cd demo
nv init --native
nv add is-odd
nv add -D typescript@5.9.3
nv exec tsc --version
nv node -p 'require("is-odd")(3)'
```

`nv.lock` selects native mode. Native `add`, `remove`, `sync`, `run` and `exec` don't invoke a package manager. The resolver prefers matching locked versions and selects stable public npm releases for new ranges. A bare add saves a caret range. `nv run` uses `/bin/sh` with local binaries on PATH and runs `pre` and `post` scripts around the named script. `nv x` and `nv tool` still use npm.

### Try migration in a clean worktree

```sh
nv migrate --dry-run --json     # local graph checks only; no downloads or checkout writes
nv migrate --dry-run --verify   # also fetch and check active archives outside the checkout
nv migrate --verify             # check archives before creating nv.lock
nv sync                         # verify archives and install the selected graph
nv run --no-sync test
nv migrate --rollback --dry-run
nv migrate --rollback           # remove only the unmodified imported lock
nv sync                         # prepare the original manager's installation
```

Preview validates versions, edges, platform constraints, registry locations and integrity metadata. With `--verify` it also populates the cache, extracts active packages in a temporary directory and checks bin links, hooks and dependencies without running project code. If `move_node_modules` is true, move the unmanaged tree aside before native sync; nv will not replace it. A new worktree avoids that step.

Rollback checks the original lock digest and reconstructed graph. It refuses to discard a changed graph, restore a different source lock, or undo native dependency edits. Use version control to retain both inputs before making changes. `nv export --manager pnpm --output-dir ../target` creates a lockfile in an existing directory. Export supports npm, pnpm and Yarn Classic, never overwrites a file and never switches backends. Omit `--output-dir` to use the project root. Preview with `--dry-run`.

Supported import formats: npm package-lock and shrinkwrap v2/v3, single-importer pnpm v9 with exact snapshots, Yarn Classic v1 registry locks with strong integrity hashes, and flat text Bun v1/v2 including `optionalPeers`. Use compatibility mode for modern Yarn, binary Bun locks, workspace graphs, private registries, custom manager configuration, patches, Git dependencies, local tarballs, `prepare` and implicit `binding.gyp` builds.

### Local libraries and install scripts

```sh
nv add ../shared                 # read the package name, save a relative file: spec
nv add -D tools@file:./tools     # explicitly named directory
nv migrate --dry-run --verify --json  # existing project: inspect requires_build
nv sync --locked --allow-build esbuild@0.25.11
```

Direct `file:` directories are live links. Changes to source files are visible immediately; changes to the linked manifest require `nv sync` without `--locked`. Prepare each linked library's own dependencies and build outputs in that library. nv never installs through the link or runs the linked project's hooks. Use relative paths without symlink redirects. npm link records and `npm:package@range` aliases export to npm only; keep the same relative directory layout.

Native installs block `preinstall`, `install` and `postinstall` unless explicitly approved for that invocation. Repeat `--allow-build` on `sync`, `add` or `remove` for each trusted **real** `name@version`, or `root` for project scripts. `migrate --verify` reads actual archives without executing hooks; without verification the list is based on lock metadata. Approvals aren't saved. Automatic launches that need a rebuild stop and report the required flags. Neither `--offline` nor `--hardlink` allows running install scripts.

**Hooks run as your user, without a sandbox.** Dependency hooks run dependency-first in the staging tree. Root hooks run after the file exchanges and before registry commit. Failures roll back managed exchanges, not arbitrary changes that scripts make in the checkout, linked libraries or elsewhere.

Native resolution intersects peer ranges, reuses compatible locked versions, otherwise chooses the highest common stable host. Required peers can be added to the graph without rewriting your direct dependencies. Optional peers constrain an installed host but do not create one. Private child packages cannot supply a peer. Conflicts, incompatible nested contexts or a nonconverging graph stop installation; this is not full npm backtracking.

`nv sync --locked` refuses native dependency drift. `nv sync --offline` also refuses to download Node or packages. Both require `nv.lock`. nv checks `$NV_HOME/store` and then its npm content cache, verifying SHA-512/SHA-256 before use. Cache hits avoid a second download and store copy. GC can evict npm cache entries but does not prune the native store. For graphs of eight or more active packages, up to eight workers stage archives concurrently. On filesystems supporting reflinks, nv clones verified expanded files copy-on-write. Elsewhere (including typical WSL ext4) it extracts isolated writable copies. `nv storage` counts hardlinks once but cannot account for shared reflink extents.

`nv sync --hardlink` explicitly shares read-only files across trusted checkouts on one filesystem. **Changing permissions and then writing to these files can damage every linked checkout.** Do not use it with tools that modify dependencies. A plain `nv sync --offline` returns to isolated files. Expanded files are checked against their saved digests before reuse.

### Recovering an interrupted native install

`nv doctor` reports `interrupted` if publication stopped between file exchanges and registry commit. Use the same `NV_HOME` and run `nv sync` (or `nv sync --offline` if already cached). nv restores the uncommitted exchanges in reverse order, then syncs the original inputs. A killed `add` or `remove` may need to be issued again. Until recovery, nv refuses project launches, edits, migration and sleep.

Keep the `.nv-stage-*` directory and registry intact. Recovery checks checkout and directory identities and the contents of the exchanged manifest and lock. If they diverge, nv stops before restoring anything. Preserve both copies before reconciling edits. Files *inside* `node_modules` are disposable, not individually protected. The journal covers process interruption during publication, not power loss, external writers, or compatibility-manager installs. A kill during extraction or after commit can leave an unreferenced staging directory.

## Discovery and dashboard

Run `nv` or `nv dashboard` in your projects directory. It draws the cached inventory first, then discovers projects and checks their state in the background. Piping prints a live table instead. `nv scan ~/code --depth 6` prints only the results of that scan and remembers them for `nv list`. Discovery skips symlinked directories, dependency trees, common build outputs and hidden directories except `.worktrees`. Validated Git worktrees are also searched, including those outside the starting directory or in hidden directories. The default depth is four.

Use **j/k** or arrows to move, **/** to filter by path, branch, status or version, **s** to sort, and **w**, **b** or **v** to narrow to the selected repository, branch or Node selection. **Enter** finishes a filter or measures the selected `node_modules`. **Esc** clears filters, **r** rescans, **c** exits and prints a quoted `cd` command, **q** quits. A malformed project appears as `invalid` with an explanation. Existing installs remain `unmanaged` until nv synchronizes them. Scanning never authorizes deletion or adds projects to `nv outdated --all`.

## Worktrees and automation

```sh
nv worktrees --json                      # this Git repository, from any checkout
nv -C ../feature/packages/ui info --json # root, package, pins, scripts, status, checkout
nv -C ../feature run test                # provision and sync on demand
nv -C ../feature exec --no-sync tsc -v   # fail instead of provisioning or syncing
nv -C ../feature run --no-sync build
nv doctor --all --json                   # nonzero if a managed environment needs attention
nv list --cached --json                  # registry only; not a readiness check
```

`scan`, `worktrees` and `list` emit arrays with `--json`. Live rows include `checkout` (root, common Git directory, branch or null for detached HEAD, and `linked`) when known. `worktrees --depth N` lists **projects**, not empty checkouts. Cached rows have status `cached`, no live checkout data and the last installed versions where available. Last-use timestamps are Unix seconds or null; updates are coalesced for five minutes, with a matching grace period on positive inactivity thresholds.

Concurrent `run` and `exec` launches in a shared checkout serialize preparation, then run together. An install, edit or sleep needs exclusive access and fails if scripts are active. Use separate worktrees for tasks that write to the same build outputs. nv replaces itself with the launched program, passing its locks through execution. External commands and programs that close inherited file descriptors are not protected. `--no-sync` requires installed tools and an up-to-date nv stamp; it doesn't prevent a script or manager from accessing the network. `exec` searches local `.bin` directories up to the workspace root, or delegates to Yarn's binary-only runner for modern PnP. Unlike `nv x`, it never requests a standalone package.

## Optional shell activation

```sh
eval "$(nv env)"          # current Bash or Zsh session
cd ~/code/app
node -v                   # follows existing pins, even in a subdirectory
eval "$(nv env --off)"    # remove nv's shims from PATH
```

Activation puts six symlinks under nv's data directory on PATH: `node`, `npm`, `npx`, `pnpm`, `yarn`, and `bun`. Selection happens at invocation, including for `#!/usr/bin/env node`; changing directories never executes project code. The first invocation may download a runtime or manager, but doesn't automatically sync dependencies. Only the selected manager uses its project pin. Keep one PATH manager in charge: if you enable nv in your shell profile, avoid a competing fnm/nvm auto-switch hook. nv never edits that profile.

## Everyday use

```sh
nv init                       # create a private package.json, pin pnpm by default
nv --manager npm init         # choose npm in a different, empty directory
nv pin node@24                # resolve and write an exact .node-version
nv install node@22            # prefetch without changing a project
nv node -p process.execPath   # see the selected runtime without syncing
nv sync                       # explicitly ask the manager to install
nv add zod
nv add -D typescript
nv remove zod
nv -C packages/ui run build   # sync at workspace root, run the member script
nv outdated                   # native report; --all checks registered projects
nv x prettier@3 --version     # npm exec --yes (may download and execute code)
nv tool install prettier@3    # isolated npm prefix; launcher in $NV_HOME/bin
```

Add the nv data directory's `bin` subdirectory to PATH if you want installed tool commands available outside nv. Installing a tool that exposes the same command replaces the previous nv launcher. `nv install bun@1`, `nv install deno@2` and `nv install pnpm@12` provision executables and print their bin directories. Deno is install-only; project commands target package.json projects, not deno.json.

## Selection and synchronization

- Node selection: package.json `devEngines.runtime` or `engines.runtime` for Node, `.node-version`, `.nvmrc`, `volta.node`, then ancestor version files up to the Git boundary, `engines.node`, or `lts/*`. Use an exact pin for reproducible selection.
- nv prefers a matching managed Node, then the highest compatible official distribution under fnm, nvm, `/usr/local` or `/usr`. This requires the release header and bundled npm layout. nv doesn't run PATH shims to identify Node, copy external installations or collect them. Set `NV_MANAGED_ONLY=1` to opt out. `nv install node@…` and isolated tool launchers always use managed Node. If needed, nv fetches the official Node index, verifies the archive against its SHA-256 manifest over HTTPS, and publishes the install atomically.
- Manager: `packageManager` or an unambiguous npm, pnpm, Yarn or Bun lockfile. Multiple managers conflict rather than silently migrating a checkout. `--manager` selects an unpinned project. Without a signal existing projects use bundled npm. Unpinned pnpm uses 10, Bun uses 1, Yarn uses 1 or 4 based on the lock/config. Manager pins must be numeric; URL pins are not supported. Bootstrap uses npm with lifecycle scripts disabled. Project installs use the manager's own script policy.
- `nv run` and `nv exec` hash manifests, lockfiles, selected configuration, runtime and manager versions. Common workspace patterns like `packages/*` visit member directories directly. Complex globs use conservative recursive discovery and can include extra nested packages. A missing or changed installation triggers synchronization. `nv sync` forces an install if you suspect partial damage.
- A fresh locked npm checkout uses `npm ci`; an existing install uses `npm install` to avoid deleting the whole tree. This may update the lockfile. Other locked installs use frozen/immutable mode. Manager-specific constraints still apply: CI may reject creating a new Yarn lockfile, and modern Yarn has no native `outdated`. For tools incompatible with Yarn PnP, set `nodeLinker: node-modules` in the project's `.yarnrc.yml` if the team agrees.

## Local inventory and cleanup

```sh
nv list                       # inventory; scans current directory if empty
nv doctor --all               # compare recorded installs and inputs
nv storage                    # disk blocks, deduplicated by device + inode
nv sleep ./old-app            # preview only
nv sleep ./old-app --apply    # remove the registered root node_modules
nv clean --inactive 90d       # preview by last use through nv
nv clean --unused --apply     # forget missing roots; never deletes runtime caches
nv gc                         # preview idle runtime/cache and missing checkout cleanup
nv gc --apply                 # collect only eligible nv data, never Git worktree metadata
```

**Check the preview before using `--apply`.** Sleep deletes everything under the registered root `node_modules`, including manual edits. It requires a matching directory identity, nv marker and a lockfile; it skips PnP installs. It leaves source, locks and nested workspace installs alone. The next `nv run` restores dependencies. Activity outside nv isn't tracked; stop external processes first. `clean --inactive` uses the same guards, and `--unused` only removes database entries.

`nv gc` has a 30-day grace period. It checks nv-owned Node, Bun and Deno installs, npm content and npx caches, and the Bun cache when not needed. It protects project selections and last-synced runtimes, the default Node release, tool launchers and explicitly installed or pinned runtimes. It forgets missing roots and reports abandoned Git worktrees without pruning Git metadata, branches or live checkouts. `--apply` requires exclusive access; stop active nv commands first. A cold cache may require another download.

Data lives in `$XDG_DATA_HOME/nv` (normally `~/.local/share/nv`), or the existing `~/.nv` when upgrading a v0.1 registry. Set `NV_HOME` to an absolute path to override. It contains `registry.db`, locks, runtimes, managers, tools, optional shell shims, npm and Bun caches. pnpm and Yarn keep their own store locations. `storage` measures nv's managed categories and inventoried root node_modules; it excludes external stores, symlinks and nested project installs outside those trees. Shared files count against the first tree visited. Reported tree allocation isn't guaranteed reclaimable space. pnpm and Bun can share package contents; nv does not turn npm installs into hardlinks.

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
NV_BIN=target/release/nv python3 tests/agents.py
NV_BIN=target/release/nv python3 -B tests/native.py
python3 tests/model.py
NV_BIN=target/release/nv uv run --no-project --with z3-solver==4.15.4.0 python tests/proofs.py
python3 bench/launch.py --binary target/release/nv --projects 100 --runs 21
```

The integration suite uses Python 3, Git and a real Node distribution with npm. The benchmark times warm CLI launches in disposable directories, reporting medians and p95. Add `--baseline /path/to/older/nv` to interleave versions with direct Node and npm. Initial setup may download a runtime. These measurements include process startup and the probe, not cold installation time.

`src/cli.rs` parses commands. `src/backend.rs` coordinates checkout leases, runtime selection, freshness checks and handoff. `src/manager.rs` owns compatibility operations. `src/native/` separates lock translation (`migrate`, `pnpm`, `yarn`), local directories (`local`), registry resolution (`resolve`), graph checks (`graph`), archive verification and extraction (`store`), lifecycle approval and ordering (`hooks`), staging (`install`) and journaled exchanges (`publication`).

`tests/model.py` exhaustively explores two launchers, one editor and GC, including non-atomic lock downgrade and early exit. Negative controls drop the gate or inherited leases and must find counterexamples. `tests/proofs.py` uses Z3 to check forward and reverse exchanges for arbitrary file counts, recovery after partial rollback, and joint commit of the install record and journal deletion. It compares the real migration CLI with an independent solver on 144 small peer graphs. Rust tests reopen the registry after every exchange and partial rollback, with and without a previous install. These checks assume atomic filesystem operations, SQLite transactions and kernel lock semantics; they don't prove the Rust implementation, fairness or power-loss recovery.

Regression sources: [npm ci](https://github.com/npm/cli/blob/latest/test/lib/commands/ci.js) (dry-run, out-of-sync installs, build hooks discovered after extraction), [pnpm lockfile import](https://github.com/pnpm/pnpm/blob/main/pnpm/crates/lockfile-import/src/npm/tests.rs) (nested scoped versions), [npm #10442](https://github.com/npm/cli/issues/10442) (removed optional dependencies), [npm #10043](https://github.com/npm/cli/issues/10043) (platform-specific packages), and [pnpm #18903](https://github.com/pnpm/pnpm/issues/18903) (alias/override ambiguity). Tests use independent local fixtures, not live upstream checkouts.

For manual checks, set `NV_HOME` to an isolated absolute directory and use a disposable checkout. Check first run, warm run, `nv sleep --apply`, and restoration; confirm the lockfile and script exit status for the manager under test.
