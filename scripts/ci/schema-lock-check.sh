#!/usr/bin/env bash
# Compares the wire shape, revision and content type of every nitinol event of
# the workspace, and the bodies of the functions `kernel/niti.toml` names, with
# the lock in `.nitinol/lock/`, through `niti lock check`.
#
# niti brings its own nightly toolchain and is provided by the development
# shell of `flake.nix`. Without it the check cannot run, so the script fails
# rather than passing unchecked. niti's exit code is returned as it is: 1 for a
# mismatch, 2 for a failure of the toolchain, cargo or the compiler.
set -Eeuo pipefail

cd "$(git rev-parse --show-toplevel)"

if ! command -v niti >/dev/null 2>&1; then
  printf 'schema lock check: niti is not on PATH; it is provided by the development shell of flake.nix\n' >&2
  exit 1
fi

exec niti lock check
