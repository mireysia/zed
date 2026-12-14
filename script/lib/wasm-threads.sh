# Sourced by the scripts that build a multithreaded variant for wasm32-unknown-unknown, after
# script/lib/wasm-toolchain.sh. Defines `threads_cargo`, which runs cargo with what such a build
# needs:
#
# - the nightly that GPUI's web example pins, since std must be rebuilt with atomics
#   (-Zbuild-std);
# - shared memory imported by the module, which wasm-bindgen creates and hands to each worker, up
#   to the 4 GiB of wasm32, and the TLS exports that wasm-bindgen's thread support needs;
# - the patches of crates/zed_web/patches, applied to copies of the registry sources, so that
#   neither native builds nor the single-threaded web client compile them, with a lock file of
#   their own to keep Cargo.lock untouched;
# - its own target directory: the same crates with other flags and another compiler would
#   otherwise replace the single-threaded build's artifacts at every switch.
#
# The settings go in a cargo config file passed with --config, which adds them to those of
# .cargo/config.toml: RUSTFLAGS would replace them.
#
# ZED_WEB_THREADS_WITHOUT_PATCHES, a space-separated list of crates, leaves their patches out: to
# reproduce what a patch prevents, such as the main thread's trap in a contended lock.

threads_toolchain=nightly-2026-11-30
threads_max_memory=$((4 * 1024 * 1024 * 1024))
threads_target_dir="${CARGO_TARGET_DIR:-target}/wasm-threads"

if ! rustup run "$threads_toolchain" rustc --version > /dev/null 2>&1; then
    echo "error: the multithreaded build needs $threads_toolchain:" >&2
    echo "  rustup toolchain install $threads_toolchain --profile minimal --component rust-src --target wasm32-unknown-unknown" >&2
    exit 1
fi

# C sources linked into a module with shared memory must use atomics too.
export CFLAGS_wasm32_unknown_unknown="${CFLAGS_wasm32_unknown_unknown:-} -matomics -mbulk-memory"

# Copies `crate` at `version` from the registry into `directory` and applies
# crates/zed_web/patches/<crate>.patch to the copy.
threads_patch_crate() {
    local crate=$1 version=$2 directory=$3
    local registry="${CARGO_HOME:-$HOME/.cargo}/registry/src"
    local source
    source=$(find "$registry" -maxdepth 2 -type d -name "$crate-$version" | head -n 1)
    if [[ -z "$source" ]]; then
        cargo fetch --quiet --target wasm32-unknown-unknown
        source=$(find "$registry" -maxdepth 2 -type d -name "$crate-$version" | head -n 1)
    fi
    if [[ -z "$source" ]]; then
        echo "error: $crate $version is not in the cargo registry" >&2
        exit 1
    fi
    rm -rf "$directory"
    mkdir -p "$(dirname "$directory")"
    cp -R "$source" "$directory"
    patch --quiet --directory "$directory" --strip 1 < "crates/zed_web/patches/$crate.patch"
}

threads_cargo() {
    local state="$PWD/$threads_target_dir/build"
    local config="$state/config.toml"
    mkdir -p "$state"
    cp Cargo.lock "$state/Cargo.lock"

    local rustflags='"-C", "target-feature=+atomics,+bulk-memory,+mutable-globals"'
    local link_arg
    for link_arg in --shared-memory --import-memory "--max-memory=$threads_max_memory" \
        --export=__wasm_init_tls --export=__tls_size --export=__tls_align --export=__tls_base; do
        rustflags="$rustflags, \"-C\", \"link-arg=$link_arg\""
    done
    {
        echo "[target.wasm32-unknown-unknown]"
        echo "rustflags = [$rustflags]"
        echo "[resolver]"
        echo "lockfile-path = \"$state/Cargo.lock\""
    } > "$config"

    local patch crate version
    for patch in crates/zed_web/patches/*.patch; do
        [[ -f "$patch" ]] || continue
        crate=$(basename "$patch" .patch)
        if [[ " ${ZED_WEB_THREADS_WITHOUT_PATCHES:-} " == *" $crate "* ]]; then
            echo "warning: building without the patch of $crate" >&2
            continue
        fi
        # The version a patch applies to is on its first line: "# <crate> <version>".
        version=$(awk 'NR == 1 { print $3 }' "$patch")
        threads_patch_crate "$crate" "$version" "$state/patched/$crate"
        echo "[patch.crates-io.$crate]" >> "$config"
        echo "path = \"$state/patched/$crate\"" >> "$config"
    done

    cargo "+$threads_toolchain" "$@" \
        --target wasm32-unknown-unknown \
        --target-dir "$threads_target_dir" \
        -Zbuild-std=std,panic_abort \
        --config "$config"
}
