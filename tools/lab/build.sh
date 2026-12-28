#!/usr/bin/env bash
# Builds a git ref of XG into a runnable lab directory.
#
#   tools/lab/build.sh <git ref> <output dir>
#
# It needs cargo and a C compiler. The output has XG itself (xg) and the lab's program
# (xg-lab, rust/src/lab.rs), which run.sh and the checks start.
# With CARGO_BUILD_TARGET=x86_64-unknown-linux-musl it is the static binary of the image.
set -euo pipefail
REF="$1"
OUT="$(realpath -m "$2")"
REPO="$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
WORK="$(mktemp -d)"
trap 'cd /; git -C "$REPO" worktree remove --force "$WORK/src" >/dev/null 2>&1 || true; rm -rf "$WORK"' EXIT

git -C "$REPO" worktree add -q --detach "$WORK/src" "$REF"
cd "$WORK/src"
# the target folder of the repository, so that only what changed is built again
CARGO_TARGET_DIR="$REPO/rust/target" cargo build --release --locked --manifest-path rust/Cargo.toml
rm -rf "$OUT"
mkdir -p "$OUT"
built="$REPO/rust/target/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}release"
cp "$built/xg" "$built/xg-lab" "$OUT/"
git describe --always "$REF" >"$OUT/REVISION"
echo "built $REF ($(cat "$OUT/REVISION")) into $OUT"
