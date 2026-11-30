#!/bin/sh
# Integration test: lode brings the tools itself.
#
# Runs with a PATH that has no bun, uv or node and an empty HOME, so every
# tool must come from lode's store. Downloads ~0.5 GB on the first run; set
# LODE_TEST_HOME to a fixed directory to keep the store between runs.
#
#   tests/toolchains.sh [path/to/lode]
#
# Real projects (copied to a temp dir, never touched in place):
#   LODE_TEST_BUN_PROJECT  default ~/Entwicklung/Nema/Engines/raea/sdk/react/js
#   LODE_TEST_UV_PROJECT   default ~/Entwicklung/Private/d-hero (pyproject.toml + uv.lock)
set -eu

here=$(cd "$(dirname "$0")" && pwd)
lode=${1:-$here/../target/release/lode}
lode=$(cd "$(dirname "$lode")" && pwd)/$(basename "$lode")
bun_src=${LODE_TEST_BUN_PROJECT:-$HOME/Entwicklung/Nema/Engines/raea/sdk/react/js}
uv_src=${LODE_TEST_UV_PROJECT:-$HOME/Entwicklung/Private/d-hero}

work=$(mktemp -d "${TMPDIR:-/tmp}/lode-tools-test.XXXXXX")
store=${LODE_TEST_HOME:-$work/store}
mkdir -p "$work/home" "$store"

pass=0
fail=0
ok() { pass=$((pass + 1)); echo "  ok   $*"; }
bad() { fail=$((fail + 1)); echo "  FAIL $*"; }

# A clean environment: system directories only, empty HOME.
L() { env -i HOME="$work/home" PATH=/usr/bin:/bin:/usr/sbin:/sbin TMPDIR="${TMPDIR:-/tmp}" LODE_HOME="$store" "$@"; }

echo "lode: $lode"
echo "work: $work"
for t in bun uv node npm; do
    if L sh -c "command -v $t" >/dev/null 2>&1; then
        echo "  $t is on the stripped PATH; this test needs a machine where it is not" >&2
        exit 2
    fi
done
ok "no bun, uv, node or npm on PATH"

# --- 1. Bun project (bun.lock) ---------------------------------------------
echo "bun: $bun_src"
if [ -f "$bun_src/bun.lock" ] || [ -f "$bun_src/bun.lockb" ]; then
    mkdir -p "$work/bun"
    (cd "$bun_src" && tar cf - --exclude node_modules --exclude dist .) | (cd "$work/bun" && tar xf -)
    if (cd "$work/bun" && L "$lode" install); then ok "bun install"; else bad "bun install"; fi
    [ -d "$work/bun/node_modules/react" ] && ok "node_modules/react present" || bad "node_modules/react missing"
    if grep -q '"build"' "$work/bun/package.json"; then
        if (cd "$work/bun" && L "$lode" run build >/dev/null) && [ -f "$work/bun/dist/bundle.js" ]; then
            ok "lode run build (bun) wrote dist/bundle.js"
        else
            bad "lode run build"
        fi
    fi
else
    echo "  skip: no bun.lock in $bun_src"
fi

# --- 2. uv project (uv.lock): uv and Python come from lode -------------------
echo "uv: $uv_src"
if [ -f "$uv_src/uv.lock" ]; then
    mkdir -p "$work/uv"
    cp "$uv_src/pyproject.toml" "$uv_src/uv.lock" "$work/uv/"
    [ -f "$uv_src/.python-version" ] && cp "$uv_src/.python-version" "$work/uv/"
    if (cd "$work/uv" && L "$lode" install); then ok "uv sync"; else bad "uv sync"; fi
    py=$(L "$work/uv/.venv/bin/python" -c 'import sys; print(sys.prefix != sys.base_prefix, sys.base_prefix)' 2>/dev/null || true)
    case "$py" in
        True*"$store/tools/python"*) ok "venv uses a Python lode's uv fetched ($py)" ;;
        True*) ok "venv works (Python from the system: $py)" ;;
        *) bad "venv python does not run" ;;
    esac
else
    echo "  skip: no uv.lock in $uv_src"
fi

# --- 3. uv: --locked, --omit-dev, UV_PROJECT_ENVIRONMENT ----------------------
mkdir -p "$work/uvdev"
cp "$here/fixtures/uv-dev/pyproject.toml" "$here/fixtures/uv-dev/uv.lock" "$here/fixtures/uv-dev/.python-version" "$work/uvdev/"
if (cd "$work/uvdev" && L "$lode" install --omit-dev); then ok "uv install --omit-dev"; else bad "uv install --omit-dev"; fi
L "$work/uvdev/.venv/bin/python" -c 'import six' 2>/dev/null && ok "runtime dependency installed" || bad "six missing"
if L "$work/uvdev/.venv/bin/python" -c 'import iniconfig' 2>/dev/null; then bad "--omit-dev installed the dev group"; else ok "--omit-dev left out the dev group"; fi
(cd "$work/uvdev" && L "$lode" install >/dev/null) && L "$work/uvdev/.venv/bin/python" -c 'import iniconfig' 2>/dev/null \
    && ok "plain install brings the dev group" || bad "dev group missing after plain install"

# A lock that no longer matches pyproject.toml is refused, not re-resolved.
sed 's/"six==1.17.0"/"six==1.17.0", "idna==3.10"/' "$work/uvdev/pyproject.toml" > "$work/uvdev/p.tmp" && mv "$work/uvdev/p.tmp" "$work/uvdev/pyproject.toml"
cp "$work/uvdev/uv.lock" "$work/uvdev/uv.lock.orig"
if out=$(cd "$work/uvdev" && L "$lode" install 2>&1); then
    bad "stale uv.lock was accepted"
else
    echo "$out" | grep -q "out of sync" && ok "stale uv.lock refused: $(echo "$out" | grep -m1 'out of sync')" || bad "stale lock failed without the expected message: $out"
fi
cmp -s "$work/uvdev/uv.lock" "$work/uvdev/uv.lock.orig" && ok "uv.lock left untouched" || bad "uv.lock was rewritten"
if (cd "$work/uvdev" && L LODE_ALLOW_STALE_LOCK=1 "$lode" install >/dev/null 2>&1); then ok "LODE_ALLOW_STALE_LOCK=1 installs the lock as it is"; else bad "LODE_ALLOW_STALE_LOCK=1"; fi
cmp -s "$work/uvdev/uv.lock" "$work/uvdev/uv.lock.orig" && ok "uv.lock still untouched (--frozen)" || bad "uv.lock was rewritten under LODE_ALLOW_STALE_LOCK"
cp "$here/fixtures/uv-dev/pyproject.toml" "$work/uvdev/"

# UV_PROJECT_ENVIRONMENT: the venv lives outside the project.
mkdir -p "$work/uvenv"
cp "$here/fixtures/uv-dev/pyproject.toml" "$here/fixtures/uv-dev/uv.lock" "$here/fixtures/uv-dev/.python-version" "$work/uvenv/"
if (cd "$work/uvenv" && L UV_PROJECT_ENVIRONMENT="$work/outside-venv" "$lode" install --omit-dev >/dev/null); then ok "install with UV_PROJECT_ENVIRONMENT"; else bad "install with UV_PROJECT_ENVIRONMENT"; fi
[ -f "$work/outside-venv/pyvenv.cfg" ] && ok "venv created at UV_PROJECT_ENVIRONMENT" || bad "no venv at UV_PROJECT_ENVIRONMENT"
[ -e "$work/uvenv/.venv" ] && bad "a .venv appeared in the project" || ok "no .venv in the project"

# --- 4. npm project with an install script that needs node -------------------
mkdir -p "$work/npm"
cp -R "$here/fixtures/npm-scripts/." "$work/npm/"
if (cd "$work/npm" && L "$lode" install); then ok "npm install"; else bad "npm install"; fi
built=$(cat "$work/npm/node_modules/lode-install-script-probe/built.txt" 2>/dev/null || true)
case "$built" in
    v22.*) ok "install script ran with node $built (pinned by .nvmrc 22)" ;;
    "") bad "install script did not run" ;;
    *) bad "install script ran with node $built, .nvmrc asks for 22" ;;
esac
out=$(cd "$work/npm" && L "$lode" exec node -p process.version)
case "$out" in v22.*) ok "lode exec node -> $out" ;; *) bad "lode exec node -> $out" ;; esac

# --- 5. ledger: lode tools / status / gc --------------------------------------
L "$lode" tools
L "$lode" tools | grep -q '^node ' && ok "lode tools lists node" || bad "lode tools misses node"
L "$lode" tools | grep -q '^uv ' && ok "lode tools lists uv" || bad "lode tools misses uv"
L "$lode" status | grep -q '^tools ' && ok "lode status shows the tools area" || bad "lode status lacks tools"

if [ -z "${LODE_TEST_HOME:-}" ]; then
    # Everything is cold after 0 days: the external venv (recorded in the
    # ledger, UV_PROJECT_ENVIRONMENT is not set now) and the tools go.
    sleep 1
    L LODE_COLD_DAYS=0 "$lode" gc
    [ -e "$work/outside-venv" ] && bad "gc kept the UV_PROJECT_ENVIRONMENT venv" || ok "gc evicted the UV_PROJECT_ENVIRONMENT venv"
    [ -n "$(ls "$store/tools/node" 2>/dev/null)" ] && bad "gc kept unused node versions" || ok "gc dropped unused tool versions"
fi

echo
echo "$pass passed, $fail failed"
[ "$fail" -eq 0 ] && rm -rf "$work"
[ "$fail" -eq 0 ]
