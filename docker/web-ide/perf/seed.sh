#!/bin/sh
# Seeds the performance workspace with buck2 at BUCK2_COMMIT and fetches its dependencies, as
# `dev`, before `serve` starts: the entrypoint would otherwise copy the demo project into the
# empty volume. Does nothing once the volume holds that commit with its dependencies.
set -eu

workspace=${ZED_WEB_WORKSPACE:-/workspace/buck2}
commit=${BUCK2_COMMIT:?BUCK2_COMMIT is required}
repository=${BUCK2_REPOSITORY:-https://github.com/facebook/buck2.git}
# Written last, so that an interrupted seed starts over.
marker="$workspace/.git/zed-perf-seeded"

if [ "$(cat "$marker" 2>/dev/null)" = "$commit" ]; then
    echo "buck2 already at $commit, with its dependencies"
    exit 0
fi

mkdir -p "$workspace"
cd "$workspace"
if [ ! -d .git ]; then
    git init --quiet
    git remote add origin "$repository"
fi
if [ "$(git rev-parse --verify --quiet HEAD)" != "$commit" ]; then
    echo "Fetching buck2 $commit"
    git fetch --quiet --depth 1 origin "$commit"
    git -c advice.detachedHead=false checkout --quiet --force "$commit"
fi
echo "buck2 at $(git rev-parse HEAD): $(git ls-files | wc -l) files"

# The toolchain comes from rust-toolchain.toml, already in the image. Fetching now keeps the
# downloads out of what rust-analyzer's first `cargo metadata` is measured on.
echo "Fetching the dependencies with $(cargo --version)"
cargo fetch
echo "$commit" > "$marker"
echo "Seeded: $(du -sh "$HOME/.cargo/registry" | cut -f1) of crates in the cargo registry"
