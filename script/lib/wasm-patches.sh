# Sourced by the scripts that build the web client or its benchmarks, after
# script/lib/wasm-toolchain.sh. Applies the patches of crates/zed_web/patches to copies of the
# sources they change, and writes the cargo config that points the build at those copies:
#
#   web_patches_config <state directory> <multithreaded build: 0 or 1>
#
# writes <state directory>/config.toml, to pass with --config, and a copy of Cargo.lock next to
# it: the patched build resolves its own lock file, so that Cargo.lock stays untouched. Native
# builds and plain `cargo check` for wasm never see the patches.
#
# A patch says what it applies to on its first line:
#
# - "# <crate> <version>": a crate of the registry, replaced with [patch.crates-io]. Only the
#   multithreaded build takes those (wasm_thread, parking_lot_core);
# - "# <package> <revision>": a git dependency at the revision Cargo.lock pins, whose repository
#   is replaced package by package with [patch."<repository>"]. Every web build takes those
#   (GPUI, lsp-types), plain checks for wasm included: script/cargo-web. With "multithreaded" after
#   the revision, only the multithreaded build does (tree-sitter), so that the single-threaded
#   module stays the same.
#
# Each copy is made again only when its source or its patch changed. A copy's files get new
# modification times, and cargo rebuilds a path dependency, and everything that depends on it,
# when they change: copying GPUI at every build would rebuild the whole client.
#
# ZED_WEB_WITHOUT_PATCHES, a space-separated list of crates, leaves their patches out: to
# reproduce what a patch prevents, such as the main thread's trap in a contended lock, or to
# measure the web client without GPUI's patch.

web_patches_directory=crates/zed_web/patches

# `path`, made absolute: CARGO_TARGET_DIR may be either.
web_absolute_path() {
    case "$1" in
        /*) echo "$1" ;;
        *) echo "$PWD/$1" ;;
    esac
}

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

# The name of the package a manifest describes, if it describes one.
web_manifest_package() {
    awk '/^\[package\]/ { in_package = 1; next } /^\[/ { in_package = 0 }
        in_package && /^name *=/ { gsub(/^name *= *"|".*$/, ""); print; exit }' "$1"
}

# Writes the [patch] section that replaces every package of the repository of `package`, a git
# dependency, with those of a patched copy of the repository.
web_patch_git() {
    local config=$1 patch=$2 package=$3 revision=$4
    local source repository checkout copy used manifest name
    source=$(awk -v name="$package" '$0 == "name = \"" name "\"" { found = 1; next }
        found && /^source = / { print; exit }' Cargo.lock)
    repository=$(echo "$source" | sed -n 's/^source = "git+\([^?]*\)?rev=\([0-9a-f]*\)#.*/\1/p')
    if [[ -z "$repository" ]]; then
        echo "error: $package is not a git dependency in Cargo.lock" >&2
        return 1
    fi
    if [[ "$source" != *"rev=$revision#"* ]]; then
        echo "error: $patch is for $package $revision, Cargo.lock pins $source: update the" \
            "patch" >&2
        return 1
    fi
    checkout=$(find "${CARGO_HOME:-$HOME/.cargo}/git/checkouts" -maxdepth 2 -type d \
        -path "*/$(basename "$repository")-*/${revision:0:7}" | head -n 1)
    if [[ -z "$checkout" ]]; then
        cargo fetch --quiet --target wasm32-unknown-unknown
        checkout=$(find "${CARGO_HOME:-$HOME/.cargo}/git/checkouts" -maxdepth 2 -type d \
            -path "*/$(basename "$repository")-*/${revision:0:7}" | head -n 1)
    fi
    if [[ -z "$checkout" ]]; then
        echo "error: $package $revision is not in cargo's git checkouts" >&2
        return 1
    fi
    # Outside the repository: under Zed's workspace, cargo would take the copy's packages for
    # members of Zed's workspace, and miss the copy's own workspace settings. One copy per
    # checkout, so that two checkouts never rebuild each other's.
    copy="${TMPDIR:-/tmp}"
    copy="${copy%/}/zed-web-$package-$(echo "$PWD" | web_content_hash)"
    web_patched_copy "$checkout" "$copy" "$patch"
    # Only the packages that Cargo.lock takes from this repository: cargo warns about the others.
    used=$(awk -v source="${source#source = }" '/^name = / { name = $3 }
        $0 == "source = " source { gsub(/"/, "", name); print name }' Cargo.lock)
    echo "[patch.\"$repository\"]" >> "$config"
    find "$copy" -name Cargo.toml -not -path "*/target/*" | sort | while read -r manifest; do
        name=$(web_manifest_package "$manifest")
        if [[ -n "$name" ]] && grep -qx "$name" <<< "$used"; then
            echo "\"$name\" = { path = \"$(dirname "$manifest")\" }" >> "$config"
        fi
    done
    # A crate of the registry that Zed's manifest already takes from this repository, such as
    # tree-sitter-language, must take the copy too: cargo doesn't patch what another patch put in
    # place, and would link both. A patch of the configuration overrides the manifest's.
    awk -v repository="$repository" '/^\[patch\.crates-io\]/ { in_patch = 1; next } /^\[/ { in_patch = 0 }
        in_patch && index($0, "git = \"" repository "\"") { print $1 }' Cargo.toml |
        while read -r name; do
            find "$copy" -name Cargo.toml -not -path "*/target/*" | sort | while read -r manifest; do
                if [[ "$(web_manifest_package "$manifest")" == "$name" ]]; then
                    echo "[patch.crates-io.$name]" >> "$config"
                    echo "path = \"$(dirname "$manifest")\"" >> "$config"
                fi
            done
        done
}

web_patches_config() {
    local state=$1 multithreaded=$2
    local config="$state/config.toml"
    local patch crate version scope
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
        scope=$(awk 'NR == 1 { print $4 }' "$patch")
        if web_patch_skipped "$crate"; then
            echo "warning: building without the patch of $crate" >&2
            continue
        fi
        if [[ "$version" =~ ^[0-9a-f]{40}$ ]]; then
            if [[ "$scope" == multithreaded ]] && ((!multithreaded)); then
                continue
            fi
            web_patch_git "$config" "$patch" "$crate" "$version"
        elif ((multithreaded)); then
            web_patched_copy "$(web_registry_source "$crate" "$version")" \
                "$state/patched/$crate" "$patch"
            echo "[patch.crates-io.$crate]" >> "$config"
            echo "path = \"$state/patched/$crate\"" >> "$config"
        fi
    done
}
