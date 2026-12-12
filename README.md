# nv

Run an existing JavaScript project with its own Node version and package manager. One Rust executable; no shell hooks, daemon, global Node installation or new project file required.

```sh
cd path/to/trusted-checkout
nv info                  # inspect selection; no downloads
nv run dev               # provision Node + manager, sync if needed, run package script
nv run test -- --help    # pass flags through to the script
```

`nv` delegates installation to the project's package manager. **Use trusted projects and packages only.** Installation and scripts can execute code, use registry credentials and change files just as they would when run directly. `nv` doesn't sandbox them or replace your shell's `node`, fnm or nvm.

## Install

Linux/WSL2 with glibc, `curl`, `tar`, gzip and CA certificates. The release binary is for x86-64, built on Ubuntu 24.04. Linux arm64 is supported in source but untested.

```sh
gh release download v0.1.0 -R Jelias95/nv -p nv-linux-x86_64
install -Dm755 nv-linux-x86_64 ~/.local/bin/nv
nv --version
```

Alternatively, with Rust 1.89+ and a C compiler for bundled SQLite, run `cargo install --locked --path .`. Keep the installation directory on PATH. On WSL, keep your repositories and caches on the Linux filesystem.

## Everyday use

```sh
nv init                       # create a private package.json, pin pnpm by default
nv --manager npm init         # choose npm in a different, empty directory
nv pin node@24                # resolve and write an exact .node-version
nv install node@22            # prefetch without changing a project
nv node -p process.version    # managed Node, without dependency sync
nv sync                       # explicitly ask the manager to install
nv add zod
nv add -D typescript
nv remove zod
nv -C packages/ui run build   # sync at workspace root, run the member script
nv outdated                   # native report; --all checks registered projects
nv x prettier@3 --version     # npm exec --yes (may download and execute code)
nv tool install prettier@3    # isolated npm prefix; launcher in $NV_HOME/bin
```

Add `${NV_HOME:-$HOME/.nv}/bin` to PATH if you want installed tool commands available outside nv. Installing a tool that exposes the same command replaces the previous nv launcher. `nv install bun@1`, `nv install deno@2` and `nv install pnpm@12` provision executables and print their bin directories. Deno is install-only; project commands target package.json projects, not deno.json.

## Selection and synchronization

- Node: package.json `devEngines.runtime` or `engines.runtime` for Node, `.node-version`, `.nvmrc`, `volta.node`, then ancestor version files up to the Git boundary, `engines.node`, or `lts/*`. The highest matching installed stable version wins. Otherwise nv fetches the official Node index, verifies the archive against its SHA-256 manifest over HTTPS, and publishes the install atomically. Use an exact pin for reproducible selection.
- Manager: `packageManager` or an unambiguous npm, pnpm, Yarn or Bun lockfile. Multiple managers conflict rather than silently migrating a checkout. `--manager` selects an unpinned project. Without a signal existing projects use bundled npm. Unpinned pnpm uses 10, Bun uses 1, Yarn uses 1 or 4 based on the lock/config. Manager pins must be numeric; URL pins are not supported. Bootstrap uses npm with lifecycle scripts disabled. Project installs use the manager's own script policy.
- `nv run` hashes manifests, lockfiles, selected configuration, runtime and manager versions. A missing or changed installation triggers synchronization. `nv sync` forces an install if you suspect partial damage. A project lock covers the command, so concurrent mutations, sleep and other nv runs in the same checkout fail as busy. Separate worktrees have independent locks.
- A fresh locked npm checkout uses `npm ci`; an existing install uses `npm install` to avoid deleting the whole tree. This may update the lockfile. Other locked installs use frozen/immutable mode. Manager-specific constraints still apply: CI may reject creating a new Yarn lockfile, and modern Yarn has no native `outdated`. For tools incompatible with Yarn PnP, set `nodeLinker: node-modules` in the project's `.yarnrc.yml` if the team agrees.

## Local inventory and cleanup

```sh
nv list                       # projects seen by this nv home, not a disk scan
nv doctor --all               # compare recorded installs and inputs
nv storage                    # disk blocks, deduplicated by device + inode
nv sleep ./old-app            # preview only
nv sleep ./old-app --apply    # remove the registered root node_modules
nv clean --inactive 90d       # preview by last use through nv
nv clean --unused --apply     # forget missing roots; never deletes runtime caches
```

**Check the preview before using `--apply`.** Sleep deletes everything under the registered root `node_modules`, including manual edits. It requires a matching directory identity, nv marker and a lockfile; it skips PnP installs. It leaves source, locks and nested workspace installs alone. The next `nv run` restores dependencies. Activity outside nv isn't tracked; stop external processes first. `clean --inactive` uses the same guards, and `--unused` only removes database entries.

`NV_HOME` defaults to `~/.nv` and must be absolute. It contains `registry.db`, locks, runtimes, managers, tools, launchers, npm and Bun caches. pnpm and Yarn keep their own store locations. `storage` measures nv's managed categories and registered root node_modules; it excludes external stores, symlinks and nested project installs outside those trees. Shared files count against the first tree visited. Reported tree allocation isn't guaranteed reclaimable space. pnpm and Bun can share package contents; nv does not turn npm installs into hardlinks.

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
```

For manual checks, set `NV_HOME` to an isolated absolute directory and use a disposable checkout. Check first run, warm run, `nv sleep --apply`, and restoration; confirm the lockfile and script exit status for the manager under test.
