#!/bin/bash
# Build each crate on the rust-version it declares so the floor stays true.
#
# Usage: ./check-msrv.sh
#
# The stable resolver ignores dependency rust-version floors, so a dependency
# bump can silently raise the real MSRV above the declared one. Installs the
# toolchain through rustup when missing. Run before a release, and in CI.
#
# The floor covers what a consumer compiles, so dev-dependencies stay out of it:
# the C oracle's parser needs a newer toolchain than the library promises.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
CRATE_DIR="$(dirname "$SCRIPT_DIR")"
cd "$CRATE_DIR"

# The pin below is for this check alone: whatever lockfile was here comes back.
SAVED_LOCK="msrv-saved-$$.lock"
if [ -e Cargo.lock ]; then
	cp Cargo.lock "$SAVED_LOCK"
	trap 'mv "$SAVED_LOCK" Cargo.lock' EXIT
else
	trap 'rm -f Cargo.lock' EXIT
fi

# uuid 1.27 needs rustc 1.89. Pinned here and not in Cargo.toml, where it would
# keep every application using this crate from building with a later uuid 1.x.
cargo update -p uuid --precise 1.26.1

for manifest in Cargo.toml freeswitch-types/Cargo.toml; do
	crate="$(sed -n '0,/^name = /s/^name = "\(.*\)"$/\1/p' "$manifest")"
	msrv="$(sed -n 's/^rust-version = "\(.*\)"$/\1/p' "$manifest")"
	echo "checking $crate on rust $msrv"
	rustup toolchain install "$msrv" --profile minimal --no-self-update
	cargo "+$msrv" check -p "$crate" --all-features --message-format=short
	cargo "+$msrv" check -p "$crate" --all-features --examples --message-format=short
done

echo "msrv ok"
