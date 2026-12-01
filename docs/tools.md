# Toolchains

lode does not need Bun, uv, Node.js, PHP or any other tool to be installed.
When a project needs one, lode brings it, in the version the project asks
for, the way it brings packages: downloaded once from the tool's official
release channel, verified, kept in the store under
`$LODE_HOME/tools/<name>/<version>-<platform>/` and shared by every project
on the machine (or on the CI runner, when `LODE_HOME` is a shared volume).

```
$ lode install                     # a bun.lock project on a machine without bun
lode: fetching bun 1.4.5 for macos-aarch64 from registry.npmjs.org
lode: bun 1.4.5 ready (41.0 MB downloaded, sha512 integrity verified)
bun: installed, 233 files absorbed in 3.6s

$ lode tools
tool      version          platform                  size   last use  projects
bun       1.4.5            macos-aarch64          88.7 MB      today  ~/work/app
node      22.23.5          macos-aarch64         184.6 MB      today  ~/work/shop
python    3.14.10          macos-aarch64          68.9 MB      today  ~/work/tools
uv        0.13.10          macos-aarch64          28.9 MB      today  2 projects
```

## How a tool is chosen

Every place where lode runs an external tool (installs, npm install scripts,
`lode run`, `lode exec`) goes through one resolver:

1. Read the project's **pin** (below). `LODE_<TOOL>_VERSION`, e.g.
   `LODE_NODE_VERSION=22`, overrides it.
2. A tool **installed on the system** (PATH, `~/.bun/bin`, `~/.cargo/bin`, ...)
   is used if its version satisfies the pin, or if nothing is pinned.
3. Else a version **already in lode's store** that satisfies the pin: lode's
   default if that matches, else the newest matching one. No network needed.
4. Else lode **downloads**: the exact pinned version; for a range, lode's
   default if it satisfies the range, else the newest release that does;
   unpinned, lode's default (the latest stable release known to this lode
   version, so the same lode installs the same tool everywhere).

`LODE_TOOLS=lode` skips step 2 (always lode's own tools, e.g. for reproducible
CI); `LODE_TOOLS=system` never downloads and fails with a message that says
how to install the tool, as lode 0.1 did.

`lode tools which NAME` shows what a project gets and why:

```
$ lode tools which node
node 22.23.5 (lode, .nvmrc "22")  ~/.lode/tools/node/22.23.5-macos-aarch64/bin/node
```

## Pins

| tool | read from (first match wins) | default |
|---|---|---|
| node | package.json `volta.node`, `.nvmrc`, `.node-version` (also in parent dirs up to the repository root), `.tool-versions` `nodejs`, package.json `engines.node`. `lts/*`, `lts/<codename>`, `22`, `22.1`, ranges. | 26.13.1 (LTS) |
| bun | package.json `packageManager: bun@x`, `.bun-version`, `.tool-versions`, `engines.bun` | 1.4.5 |
| pnpm | `packageManager: pnpm@x[+sha512.…]`, `.tool-versions`, `engines.pnpm`, else the major that writes the lockfile's `lockfileVersion` | 10.34.9 |
| yarn | `yarnPath` in `.yarnrc.yml` (the project's own release, run with node), `packageManager: yarn@x[+hash]`, `.tool-versions`, `engines.yarn`; unpinned: Yarn 1 for classic projects, else Yarn 4 | 4.19.0 / 1.22.22 |
| uv | `uv.toml` / `[tool.uv]` `required-version`, `.tool-versions` | 0.13.10 |
| python | uv itself: `.python-version`, `requires-python`. lode adds `.tool-versions` `python` and, for a new venv without a pin, the lowest Python `requires-python` allows (uv would take the newest, for which the lock's wheels may not exist yet) | uv's choice |
| php | `.tool-versions`, `.php-version`, composer.json `config.platform.php` (same minor, newest patch), `require.php` | 8.5.8 |
| composer | `.tool-versions`, else the major of composer.lock's `plugin-api-version` | 2.11.3 |
| java | `.java-version`, `.tool-versions`, `.sdkmanrc`, Gradle `jvmToolchain(N)` / `JavaLanguageVersion.of(N)`, else the newest LTS the project's Gradle wrapper supports (< 7.3: 11, < 8.5: 17, < 9.1: 21) | 25 |
| go | `.tool-versions` `golang`, `.go-version`, go.mod `toolchain`, go.mod `go` (both minimums) | 1.27.4 |
| dotnet | `.tool-versions`, global.json `sdk.version` with its `rollForward` policy | newest LTS SDK |
| rust | `rust-toolchain.toml`, `rust-toolchain`, `.tool-versions`, Cargo.toml `rust-version` (minimum) | stable |

Ranges are read in the ecosystem's own syntax: npm semver for package.json,
Composer constraints (`^8.1 || ^8.2`, `~8.1`, `8.2.*`), PEP 440 for uv
(`>=0.5`, `~=0.5.1`, `==0.4.*`).

A `packageManager` hash (`pnpm@9.15.0+sha512.…`, as corepack writes it) is
checked against the download.

## Sources and verification

| tool | downloaded from | verified by |
|---|---|---|
| node | nodejs.org/dist; on musl (Alpine) unofficial-builds.nodejs.org | SHASUMS256.txt |
| bun | npm registry, `@oven/bun-<platform>` | registry sha512 integrity |
| pnpm, yarn | npm registry (`pnpm`, `yarn`, `@yarnpkg/cli-dist`), run with node | registry integrity, packageManager hash |
| uv | github.com/astral-sh/uv releases (static musl build on Linux) | the release's `.sha256` |
| python | uv's own managed downloads, into `tools/python` (`UV_PYTHON_INSTALL_DIR`) | uv |
| php | dl.static-php.dev (static-php-cli "common" builds, cli SAPI) | **none published**: HTTPS only, the sha256 is recorded in the tool's `.lode-tool.json`; `LODE_TOOLS_STRICT=1` refuses it |
| composer | getcomposer.org/download | `composer.phar.sha256sum` |
| go | go.dev/dl | sha256 from go.dev's JSON index |
| java | api.adoptium.net (Eclipse Temurin JDK; Alpine builds on musl) | sha256 from the Adoptium API |
| dotnet | builds.dotnet.microsoft.com (SDK) | sha512 from releases.json |
| rust | static.rust-lang.org (`rustup-init`), then rustup installs the toolchain | `rustup-init.sha256`, then rustup's own checks |
| zig | ziglang.org/download (`.tar.xz`), e.g. as C compiler/linker for Rust musl cross builds | sha256 from ziglang.org's index.json |

Downloads go to a temp directory and are moved into place only after the
check passed and the executable was found, so a store shared by parallel CI
jobs never sees a half-written tool.

## Platforms

macOS arm64 and x86_64 (an x86_64 lode under Rosetta fetches arm64 tools),
Linux x86_64 and aarch64 with glibc or musl, detected at runtime (the static
lode binary runs on both). Tested in `node:20-alpine` and `debian:bookworm-slim`
containers (aarch64): node, bun, uv + Python, php, composer, go, java, dotnet,
pnpm and rustup + cargo.

## Per ecosystem

- **Bun** (`bun.lock`, `bun.lockb`): bun is provisioned; `bun install --frozen-lockfile`.
- **Python** (`uv.lock`, `pyproject.toml`, `requirements.txt`): uv is
  provisioned and fetches Python itself. `uv sync --locked`: a uv.lock that
  no longer satisfies pyproject.toml is refused (checked first with
  `uv lock --check`), never re-resolved; `LODE_ALLOW_STALE_LOCK=1` installs it
  as it is (`--frozen`). `--omit-dev` means `--no-dev`. `UV_PROJECT_ENVIRONMENT`
  is honoured; the ledger records where the venv went, so `lode gc` evicts
  that directory later even without the variable.
- **npm** (`package-lock.json`): lode's own installer needs no tool; node (with
  its npm) is provisioned for packages with install scripts, `lode run`
  (`npm run`) and `lode exec`.
- **Yarn, pnpm**: corepack-like: the pinned release from the npm registry,
  run with the project's node.
- **Composer**: composer.phar plus a static PHP. The static build has the
  common extensions: bcmath, bz2, calendar, ctype, curl, dom, exif, fileinfo,
  ftp, gd, gmp, iconv, mbstring, mysqlnd, openssl, pcntl, pdo_mysql,
  pdo_pgsql, pdo_sqlite, phar, posix, redis, soap, sockets, sqlite3, xml,
  zip, zlib (no intl, sodium, imagick, xdebug). A project whose composer.lock
  requires another extension fails in `composer install`'s
  platform check; install PHP with that extension and lode uses it (step 2)
  or set `LODE_TOOLS=system`.
- **Rust**: a system rustup is used as it is (it follows rust-toolchain files
  itself), else a system cargo that satisfies the pin, else lode installs its
  own rustup (minimal profile) under `tools/rustup/<platform>` and the pinned
  toolchain. cargo's registry cache is then under that directory too
  (`CARGO_HOME`). A C linker for crates with build scripts still has to come
  from the system.
- **Go**: the go.dev toolchain; Go's own `GOTOOLCHAIN` switching keeps working.
- **Gradle**: the wrapper downloads Gradle; lode provides the JDK (`JAVA_HOME`).
- **.NET**: the SDK from Microsoft's release metadata. On Linux without
  libicu (slim and Alpine images) lode sets
  `DOTNET_SYSTEM_GLOBALIZATION_INVARIANT=1`.
- **CocoaPods**: not provisioned. It is a Ruby gem and lode does not bring
  Ruby; lode stops with: install it with `brew install cocoapods` or
  `gem install cocoapods`.

## Housekeeping

- `lode tools` lists provisioned versions with size, last use and projects.
- `lode tools rm node@22.23.5` (or `lode tools rm node` for all versions).
- `lode tools install NAME[@VERSION]` provisions now, e.g. to warm a CI image.
- `lode status` shows the size of the tools area.
- `lode gc` drops a tool version that no project in use references and that
  was not used for `LODE_COLD_DAYS`.

## Not handled

- Windows.
- Signature checks beyond checksums (Node's and Bun's GPG-signed SHASUMS,
  Composer's `.asc`): the checksum files come over HTTPS from the same origin.
- PHP builds with extensions outside static-php-cli's common set; PHP
  versions static-php.dev does not publish (only recent patch releases of
  each minor are there).
- Bun's `-baseline` builds for x86_64 CPUs without AVX2 (not on the npm
  registry).
- pnpm 11+ ships a native binary its launcher fetches on first run; lode
  verifies the npm package, not that binary. lode's default is pnpm 10.
- A mirror for tool downloads (`LODE_MIRROR` covers the npm registry only;
  `LODE_NPM_REGISTRY` changes where bun/pnpm/yarn come from).

## zig

Not tied to a lockfile: `lode tools install zig[@VERSION]` provisions it (pin:
`.tool-versions` `zig`, or `.zig-version`; default 0.17.1), `lode tools which zig`
prints its path. Typical use is a CI job that cross-compiles Rust to musl with zig
as C compiler and linker, instead of `pip install ziglang`.
