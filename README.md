# lode

**One store for all your projects: npm, Bun, pnpm, Yarn, Python, Rust, Composer, CocoaPods, Gradle, Go and .NET, and the toolchains they need.** Every file is kept
once, projects get copy-on-write clones or hard links, lode remembers which
project needs what and when it was last used, evicts what has gone cold, and
restores it on demand from the lockfile, byte for byte.

```
$ lode install                  # in any project with package-lock.json / uv.lock / Cargo.lock
npm: 513 packages (0 new, 0 B fetched, 48 other-platform skipped), 2 rebuilt in 1.5s

$ lode gc
  cold  514.4 MB  ~/work/old-shop (npm, 90d ago)
freed 514.4 MB from 1 cold project(s); dropped 482 package version(s) from the store

$ cd ~/work/old-shop && lode run build
lode: restoring ~/work/old-shop
npm: 513 packages (482 new, 124.4 MB fetched) in 11.4s
✓ Compiled successfully
```

## Why

On a typical developer machine, 104 npm projects held 30,021 package copies
of which only 6,332 were distinct: **79 % duplicates**. Package managers
dedupe inside their own ecosystem at best, and nobody removes the
`node_modules` of the project you last opened in spring.

## What it does

| | |
|---|---|
| **Content-addressed store** | Each file once under `~/.lode/files`, named by its BLAKE3 hash. On APFS (macOS) whole package directories are cloned with a single `clonefile` call; elsewhere files are hard-linked. |
| **Own npm installer** | Reads `package-lock.json` (v2/v3) and lays out exactly that `node_modules` without running npm's installer. Verifies every tarball's integrity, honours `os`/`cpu`/`libc`, drops optional packages only needed by skipped platforms, creates `.bin` links, then runs `npm rebuild` for packages with install scripts (on private copies, so the store stays pristine). Reuses npm's own cache, so migrating an existing machine downloads almost nothing. Private registries via `.npmrc` tokens. |
| **Bun, Yarn, Composer, CocoaPods** | installed by their own tool (`bun install --frozen-lockfile`, `yarn install --frozen-lockfile`/`--immutable`, `composer install`, `pod install`), then *absorbed*: every file becomes a copy-on-write clone of the shared store, so identical files share blocks across projects and across ecosystems. `node_modules` / `vendor` / `Pods` are the evictable part. |
| **Gradle** | `build/`, module `build/` dirs and `.gradle/` are evictable; `lode gc` drops wrapper distributions and per-version caches in `~/.gradle` that no registered project's wrapper uses (versions a running daemon uses are kept). |
| **Go** | `go mod download`; `lode gc` drops module versions from the module cache that appear in no registered project's `go.sum`. |
| **.NET** | `dotnet restore`; `bin/`/`obj/` are evictable; `lode gc` drops NuGet package versions no registered project's `obj/project.assets.json` lists (and does nothing if any project has no assets file). |
| **Python** | via [uv](https://docs.astral.sh/uv/): one shared cache in clone/hardlink mode; `uv sync --locked` (an out-of-sync uv.lock is refused like `npm ci` does; `LODE_ALLOW_STALE_LOCK=1` installs it as it is), `--omit-dev` = `--no-dev`; the venv (`.venv` or `UV_PROJECT_ENVIRONMENT`) is the evictable part. |
| **Rust** | via cargo: `cargo fetch --locked`; `target/` is the evictable part. |
| **Toolchains** | lode needs none of these tools installed. It brings bun, node, uv (and through it Python), pnpm, yarn, PHP + Composer, Go, a JDK, the .NET SDK, zig and rustup itself, in the version the project pins (`packageManager`, `engines`, `.nvmrc`, `.tool-versions`, `rust-toolchain.toml`, `go.mod`, composer.json, global.json, ...), from the official release channels, checksum-verified, once per machine under `~/.lode/tools`. An installed tool that matches the pin is used as it is. Details: [docs/tools.md](docs/tools.md). |
| **pnpm** | `pnpm install --frozen-lockfile`, pnpm's store kept in lode's cache; `node_modules` is the evictable part. |
| **Ledger** | SQLite: projects, package versions, who references what, last use. Use is recorded on `install`, `run`, `exec` and, with the shell hook, on `cd`. |
| **Eviction** | A project idle for `LODE_COLD_DAYS` (60) loses its `node_modules`/`.venv`/`target`; packages only cold projects need leave the store; packages nobody needs go after `LODE_UNREFERENCED_DAYS` (14); `LODE_MAX_STORE_GB` caps the store, least recently used first. |
| **Hugging Face models** | `lode model get org/name[@rev]` downloads into the standard Hugging Face cache layout (also the shared-blob layout of huggingface_hub 2.5+), so `from_pretrained`/`hf_hub_download` find it, offline too; checksums are verified. Projects declare models in `lode.toml` (`models = ["org/name@rev"]`, or `lode model use`); `lode install`/`lode run` fetch what is missing; `lode gc` drops models no active project declares once idle for `LODE_COLD_DAYS` (models first seen by lode get that much grace, since earlier reads are invisible). `lode model list` shows size, last use and who declares what. |
| **Cache overview** | `lode caches` knows the usual places of ~30 tools (Gradle, Maven, Android SDK and emulators, Xcode, CocoaPods, npm/npx, Yarn, pnpm, Bun, nvm, Playwright, pip, uv, conda, Hugging Face, cargo, rustup, Go, NuGet, Composer, Homebrew, JetBrains, Docker), splits multi-version directories into their versions, lists big unknown directories in `~/Library/Caches`, `~/.cache` and `~/.*`, and records every scan so growth shows up. Sizes are allocated blocks (sparse disk images count as what they really use). |
| **Restore** | `lode run`/`lode exec` restore an evicted project first; with `LODE_AUTO_RESTORE=1` the shell hook does it on `cd`. Integrity hashes in the lockfile guarantee the same bytes as before. |

## Commands

```
lode install [DIR] [--omit-dev] [--ignore-scripts] [-j N]
lode run SCRIPT [ARGS]     npm run / uv run / cargo run, restoring first
lode exec CMD [ARGS]       any command, with node_modules/.bin on PATH
lode scan DIR...           register existing projects (changes nothing)
lode adopt DIR... [--apply]  move existing projects onto the store (dry run by default;
                           projects with a running process inside are skipped)
lode caches [--all]        every tool's hidden cache on this machine: size, last write, growth
lode caches clean [--apply]  delete regenerable caches idle > 60 days; set Gradle's own cleanup policy
lode status [--all]        store size, projects, what is cold
lode gc [--dry-run]        evict cold projects and unused packages
lode touch [DIR]           mark a project used
lode forget [DIR]          remove a project from the ledger
lode model get|use|list|rm  Hugging Face models (see above)
lode tools [list]          toolchains lode provisioned: size, last use, projects
lode tools which NAME      the tool this project gets (version, origin, why)
lode tools install NAME[@VERSION]   provision now (e.g. to warm a CI image)
lode tools rm NAME[@VERSION]        remove provisioned versions
lode gradle                which project uses which Gradle version, what ~/.gradle holds
lode hook zsh|bash         eval "$(lode hook zsh)" in your shell rc
```

## Install

Prebuilt binaries (Linux musl, macOS) are on the
[releases page](https://github.com/nema-im/lode/releases), or:

```
cargo install --git https://github.com/nema-im/lode
```

Container images:

- `ghcr.io/nema-im/lode:0.2`: just the static binary, to copy into a build:
  `COPY --from=ghcr.io/nema-im/lode:0.2 /usr/local/bin/lode /usr/local/bin/lode`
- `ghcr.io/nema-im/lode-kaniko:0.2`: kaniko with lode, a job image for GitLab CI.
  Mount a runner volume at `/lode` (`LODE_HOME=/lode`) and every pipeline on that
  runner shares one store: `lode install app --omit-dev`, then build the image.

### Docker and CI

Full CI setups (GitLab runner volume, GitHub Actions cache, Docker builds): [docs/ci.md](docs/ci.md).

`lode install` detects where a project runs: a docker-compose service that
bind-mounts the directory decides the platform of the native packages (an
Alpine image means `linux-<arch>-musl`). Then the container can use the
`node_modules` lode wrote on the host. lode also writes
`node_modules/.lock-sha` (the `sha256sum` of `package-lock.json`), so a
container can skip its own install when the tree matches:

```sh
sha256sum -c node_modules/.lock-sha >/dev/null 2>&1 || npm ci
```

Install scripts that must run inside the container are listed in
`node_modules/.lode-rebuild`. `.npmrc` tokens written as `${VAR}` are resolved
from the environment or from `.env` / `.env.local` next to the project, like
docker compose does.

lode calls the ecosystem's own tool where it does not install itself
(`bun`, `pnpm`, `yarn`, `uv`, `cargo`, `composer`, `go`, `dotnet`, `gradlew`,
and `npm` for packages with install scripts), and brings that tool along
when the machine or image lacks it: a bare `node:20-alpine` or Debian job
can install a Bun, Python or PHP project. Tools land in `$LODE_HOME/tools`,
so a runner volume shares them across jobs like packages. Only CocoaPods
(a Ruby gem) must be installed by hand. See [docs/tools.md](docs/tools.md).

## Status

Version 0.2, an early release. Tested on macOS (APFS) with real Next.js projects, where
the result builds identically to `npm ci`. Not handled yet: git/folder
dependencies in npm lockfiles, npm lockfile v1, own installers for Yarn/Bun/pnpm/Composer (they are driven, not replaced), provisioning Ruby for CocoaPods, Windows.

Planned next: **`lode tide`**, a caching proxy for npmjs, PyPI and crates.io
that runs on a CI runner, keeps every version your projects ever needed (so
restores work even after upstream yanks), and is used first by laptops, CI
jobs and Docker builds (`LODE_MIRROR`).

## License

MIT
