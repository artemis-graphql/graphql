#!/usr/bin/env bash
set -euo pipefail

# Run the pinned @0no-co/graphql-tla conformance kit against the Artemis
# adapter. Called both locally and by CI so the two cannot drift.
#
# Usage:
#   ./conformance/graphql-tla/run.sh [--no-build] [--report-dir DIR] [AREA ...]
#
# With no areas given, runs all six passing areas in strict mode:
#   execution validate parse schema introspect coerce

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/../.." && pwd)"

DEFAULT_AREAS=(execution validate parse schema introspect coerce)

NO_BUILD=0
REPORT_DIR=""
AREAS=()

usage() {
    cat <<'EOF'
Usage: ./conformance/graphql-tla/run.sh [OPTIONS] [AREA ...]

Options:
  --no-build         Skip `cargo build --release -p artemis-conformance-graphql-tla`
  --report-dir DIR   Write `<DIR>/<area>.json` reports via the kit's `--report` flag
  -h, --help         Show this help text

Default areas: execution validate parse schema introspect coerce
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-build)
            NO_BUILD=1
            shift
            ;;
        --report-dir)
            if [[ $# -lt 2 ]]; then
                echo "error: --report-dir requires a directory argument" >&2
                exit 2
            fi
            REPORT_DIR="$2"
            shift 2
            ;;
        --report-dir=*)
            REPORT_DIR="${1#*=}"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --)
            shift
            if [[ $# -gt 0 ]]; then
                AREAS+=("$@")
            fi
            break
            ;;
        -*)
            echo "error: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
        *)
            AREAS+=("$1")
            shift
            ;;
    esac
done

if [[ ${#AREAS[@]} -eq 0 ]]; then
    AREAS=("${DEFAULT_AREAS[@]}")
fi

if ! command -v node >/dev/null 2>&1; then
    echo "error: node (>=22) is required to run the graphql-tla conformance kit" >&2
    exit 1
fi

KIT_BIN="$SCRIPT_DIR/node_modules/.bin/graphql-tla"
INSTALLED_LOCK="$SCRIPT_DIR/node_modules/.package-lock.json"
if [[ ! -x "$KIT_BIN" || ! -f "$INSTALLED_LOCK" || "$SCRIPT_DIR/package-lock.json" -nt "$INSTALLED_LOCK" ]]; then
    echo "Installing pinned @0no-co/graphql-tla kit via npm ci..."
    npm ci --prefix "$SCRIPT_DIR"
fi

if [[ "$NO_BUILD" -eq 0 ]]; then
    "${CARGO:-cargo}" build --release --manifest-path "$REPO_ROOT/Cargo.toml" -p artemis-conformance-graphql-tla
fi

TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
ADAPTER="$TARGET_DIR/release/artemis-graphql-tla-adapter"
if [[ ! -x "$ADAPTER" && -x "${ADAPTER}.exe" ]]; then
    ADAPTER="${ADAPTER}.exe"
fi
if [[ ! -x "$ADAPTER" ]]; then
    echo "error: adapter binary not found at $ADAPTER" >&2
    exit 1
fi

# The execution report is always written: the incremental delivery checks
# are read from it below.
if [[ -z "$REPORT_DIR" ]]; then
    REPORT_DIR="$(mktemp -d)"
    trap 'rm -rf "$REPORT_DIR"' EXIT
fi
mkdir -p "$REPORT_DIR"

# The kit's checks for `@defer` and `@stream` (the incremental delivery
# proposal, graphql-spec#1110) are informational: the kit prints their
# failures and still exits 0, even with --strict. Artemis implements the
# proposal, so a failure of either fails this script.
incremental_checks_pass() {
    node -e '
        const report = JSON.parse(require("node:fs").readFileSync(process.argv[1], "utf8"));
        const failed = report.checks.filter(
            (check) => ["incrementalDefer", "incrementalStream"].includes(check.id) && check.status === "fail",
        );
        for (const check of failed) {
            console.error(`${check.id}: ${check.failing} of ${check.cases} cases fail`);
        }
        process.exit(failed.length > 0 ? 1 : 0);
    ' "$1"
}

FAILED_AREAS=()
for area in "${AREAS[@]}"; do
    echo "=== graphql-tla: $area ==="
    cmd=("$KIT_BIN" run "$area" --strict --adapter "$ADAPTER" --report "$REPORT_DIR/$area.json")
    if ! "${cmd[@]}"; then
        echo "FAILED: $area" >&2
        FAILED_AREAS+=("$area")
    elif [[ "$area" == "execution" ]] && ! incremental_checks_pass "$REPORT_DIR/$area.json"; then
        echo "FAILED: $area (incremental delivery)" >&2
        FAILED_AREAS+=("$area")
    fi
done

if [[ ${#FAILED_AREAS[@]} -gt 0 ]]; then
    echo "Conformance failed for area(s): ${FAILED_AREAS[*]}" >&2
    exit 1
fi
