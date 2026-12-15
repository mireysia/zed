# Sourced by the scripts that build a multithreaded variant for wasm32-unknown-unknown, after
# script/lib/wasm-toolchain.sh and script/lib/wasm-patches.sh. Defines `threads_cargo`, which runs
# cargo with what such a build needs:
#
# - the nightly that GPUI's web example pins, since std must be rebuilt with atomics
#   (-Zbuild-std);
# - shared memory imported by the module, which wasm-bindgen creates and hands to each worker, up
#   to the 4 GiB of wasm32, and the TLS exports that wasm-bindgen's thread support needs;
# - all the patches of crates/zed_web/patches (script/lib/wasm-patches.sh): those of registry
#   crates, which only this build takes, and GPUI's, which every web build takes;
# - its own target directory: the same crates with other flags and another compiler would
#   otherwise replace the single-threaded build's artifacts at every switch.
#
# The settings go in a cargo config file passed with --config, which adds them to those of
# .cargo/config.toml: RUSTFLAGS would replace them.

threads_toolchain=nightly-2026-11-30
threads_max_memory=$((4 * 1024 * 1024 * 1024))
threads_target_dir="$(web_absolute_path "${CARGO_TARGET_DIR:-target}")/wasm-threads"

if ! rustup run "$threads_toolchain" rustc --version > /dev/null 2>&1; then
    echo "error: the multithreaded build needs $threads_toolchain:" >&2
    echo "  rustup toolchain install $threads_toolchain --profile minimal --component rust-src --target wasm32-unknown-unknown" >&2
    exit 1
fi

# C sources linked into a module with shared memory must use atomics too.
export CFLAGS_wasm32_unknown_unknown="${CFLAGS_wasm32_unknown_unknown:-} -matomics -mbulk-memory"

threads_cargo() {
    local state="$threads_target_dir/build"
    local config="$state/config.toml"
    web_patches_config "$state" 1

    local rustflags='"-C", "target-feature=+atomics,+bulk-memory,+mutable-globals"'
    local link_arg
    for link_arg in --shared-memory --import-memory "--max-memory=$threads_max_memory" \
        --export=__wasm_init_tls --export=__tls_size --export=__tls_align --export=__tls_base; do
        rustflags="$rustflags, \"-C\", \"link-arg=$link_arg\""
    done
    {
        echo "[target.wasm32-unknown-unknown]"
        echo "rustflags = [$rustflags]"
    } >> "$config"

    cargo "+$threads_toolchain" "$@" \
        --target wasm32-unknown-unknown \
        --target-dir "$threads_target_dir" \
        -Zbuild-std=std,panic_abort \
        --config "$config"
}
