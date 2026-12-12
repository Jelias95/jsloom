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

No `nv` manifest, extra project lockfile or migration. `nv` delegates installation to the project's package manager. **Run commands only in trusted projects.** Installation and scripts can execute code, use registry credentials and change files just as they would when run directly. Discovery never installs packages. nv doesn't sandbox commands or change your shell unless you opt in.

## Install

Linux/WSL2 with glibc, `curl`, `tar`, gzip and CA certificates. The release binary is for x86-64, built on Ubuntu 24.04. Linux arm64 is supported in source but untested.

```sh
gh release download v0.3.0 -R Jelias95/nv -p nv-linux-x86_64
install -Dm755 nv-linux-x86_64 ~/.local/bin/nv
nv --version
```

Alternatively, with Rust 1.89+ and a C compiler for bundled SQLite, run `cargo install --locked --path .`. Keep the installation directory on PATH. On WSL, keep your repositories and caches on the Linux filesystem.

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
python3 bench/launch.py --binary target/release/nv --projects 100 --runs 21
```

The integration suite uses Python 3, Git and a real Node distribution with npm. The benchmark times warm CLI launches in disposable directories, reporting medians and p95. Add `--baseline /path/to/older/nv` to interleave versions with direct Node and npm. Initial setup may download a runtime. These measurements include process startup and the probe, not cold installation time.

For manual checks, set `NV_HOME` to an isolated absolute directory and use a disposable checkout. Check first run, warm run, `nv sleep --apply`, and restoration; confirm the lockfile and script exit status for the manager under test.
