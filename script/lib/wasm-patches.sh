# Sourced by the scripts that build the web client or its benchmarks, after
# script/lib/wasm-toolchain.sh. Applies the patches of crates/zed_web/patches to copies of the
# sources they change, and writes the cargo config that points the build at those copies:
#
#   web_patches_config <state directory> <with registry patches: 0 or 1>
#
# writes <state directory>/config.toml, to pass with --config, and a copy of Cargo.lock next to
# it: the patched build resolves its own lock file, so that Cargo.lock stays untouched. Native
# builds and plain `cargo check` for wasm never see the patches.
#
# A patch says what it applies to on its first line:
#
# - "# <crate> <version>": a crate of the registry, replaced with [patch.crates-io]. Only the
#   multithreaded build takes those (wasm_thread, parking_lot_core);
# - "# gpui <revision>": GPUI at the revision Cargo.lock pins, replaced package by package with
#   [patch."<GPUI's repository>"]. Every build takes it.
#
# Each copy is made again only when its source or its patch changed. A copy's files get new
# modification times, and cargo rebuilds a path dependency, and everything that depends on it,
# when they change: copying GPUI at every build would rebuild the whole client.
#
# ZED_WEB_WITHOUT_PATCHES, a space-separated list of crates, leaves their patches out: to
# reproduce what a patch prevents, such as the main thread's trap in a contended lock, or to
# measure the web client without GPUI's patch.

web_patches_directory=crates/zed_web/patches
web_gpui_repository=https://github.com/zed-industries/gpui

web_patch_skipped() {
    [[ " ${ZED_WEB_WITHOUT_PATCHES:-} " == *" $1 "* ]]
}

web_content_hash() {
    if command -v sha256sum > /dev/null; then
        sha256sum
    else
        shasum -a 256
    fi | cut -c1-16
}

# Copies `source` to `copy` and applies `patch` to it, unless `copy` already holds that source
# with that patch.
web_patched_copy() {
    local source=$1 copy=$2 patch=$3
    local stamp
    stamp="$source $(web_content_hash < "$patch")"
    if [[ -f "$copy/.zed-web-patch" && "$(cat "$copy/.zed-web-patch")" == "$stamp" ]]; then
        return
    fi
    rm -rf "$copy"
    mkdir -p "$(dirname "$copy")"
    cp -R "$source" "$copy"
    patch --quiet --directory "$copy" --strip 1 < "$patch"
    echo "$stamp" > "$copy/.zed-web-patch"
}

# The sources of `crate` at `version` in cargo's registry.
web_registry_source() {
    local crate=$1 version=$2
    local registry="${CARGO_HOME:-$HOME/.cargo}/registry/src"
    local source
    source=$(find "$registry" -maxdepth 2 -type d -name "$crate-$version" | head -n 1)
    if [[ -z "$source" ]]; then
        cargo fetch --quiet --target wasm32-unknown-unknown
        source=$(find "$registry" -maxdepth 2 -type d -name "$crate-$version" | head -n 1)
    fi
    if [[ -z "$source" ]]; then
        echo "error: $crate $version is not in the cargo registry" >&2
        return 1
    fi
    echo "$source"
}

# Writes the [patch] section that replaces every GPUI package with a patched copy of GPUI.
web_patch_gpui() {
    local config=$1 patch=$2
    local revision patched_revision checkout copy manifest name
    revision=$(grep -m 1 -o "git+$web_gpui_repository?rev=[0-9a-f]*" Cargo.lock | sed 's/.*rev=//')
    patched_revision=$(awk 'NR == 1 { print $3 }' "$patch")
    if [[ "$revision" != "$patched_revision" ]]; then
        echo "error: $patch is for GPUI $patched_revision, Cargo.lock pins $revision:" \
            "update the patch" >&2
        return 1
    fi
    checkout=$(find "${CARGO_HOME:-$HOME/.cargo}/git/checkouts" -maxdepth 2 -type d \
        -path "*/gpui-*/${revision:0:7}" | head -n 1)
    if [[ -z "$checkout" ]]; then
        cargo fetch --quiet --target wasm32-unknown-unknown
        checkout=$(find "${CARGO_HOME:-$HOME/.cargo}/git/checkouts" -maxdepth 2 -type d \
            -path "*/gpui-*/${revision:0:7}" | head -n 1)
    fi
    if [[ -z "$checkout" ]]; then
        echo "error: GPUI $revision is not in cargo's git checkouts" >&2
        return 1
    fi
    # Outside the repository: under Zed's workspace, cargo would take GPUI's packages for members
    # of Zed's workspace and miss GPUI's own workspace settings. One copy per checkout, so that
    # two checkouts never rebuild each other's.
    copy="${TMPDIR:-/tmp}/zed-web-gpui-$(echo "$PWD" | web_content_hash)"
    web_patched_copy "$checkout" "$copy" "$patch"
    echo "[patch.\"$web_gpui_repository\"]" >> "$config"
    find "$copy/crates" -name Cargo.toml -not -path "*/examples/*" | sort | while read -r manifest; do
        name=$(awk -F'"' '/^name = / { print $2; exit }' "$manifest")
        echo "\"$name\" = { path = \"$(dirname "$manifest")\" }" >> "$config"
    done
}

web_patches_config() {
    local state=$1 registry_patches=$2
    local config="$state/config.toml"
    local patch crate version
    mkdir -p "$state"
    cp Cargo.lock "$state/Cargo.lock"
    {
        echo "[resolver]"
        echo "lockfile-path = \"$state/Cargo.lock\""
    } > "$config"
    for patch in "$web_patches_directory"/*.patch; do
        [[ -f "$patch" ]] || continue
        crate=$(basename "$patch" .patch)
        version=$(awk 'NR == 1 { print $3 }' "$patch")
        if web_patch_skipped "$crate"; then
            echo "warning: building without the patch of $crate" >&2
            continue
        fi
        if [[ "$crate" == gpui ]]; then
            web_patch_gpui "$config" "$patch"
        elif ((registry_patches)); then
            web_patched_copy "$(web_registry_source "$crate" "$version")" \
                "$state/patched/$crate" "$patch"
            echo "[patch.crates-io.$crate]" >> "$config"
            echo "path = \"$state/patched/$crate\"" >> "$config"
        fi
    done
}
