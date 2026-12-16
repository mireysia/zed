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
# A patch is named after what it changes, `<package>.patch`, or `<package>.<subject>.patch` for one
# subject among several: the patches of one package apply to one copy, in the order of their
# names, so that each subject stays a small patch of its own; a number at the head of the subject
# orders them, as a patch's context may hold an earlier one's lines (gpui.01-message-channel). A
# patch says what it applies to on its first line, the same for every patch of a package:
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
# ZED_WEB_WITHOUT_PATCHES, a space-separated list of packages (all their patches) or of patches
# (`<package>.<subject>`), leaves them out: to reproduce what a patch prevents, such as the main
# thread's trap in a contended lock, or to measure the web client without one of GPUI's patches.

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

# Copies `source` to `copy` and applies the patches to it, in order, unless `copy` already holds
# that source with those patches.
web_patched_copy() {
    local source=$1 copy=$2
    shift 2
    local stamp patch
    stamp="$source $(cat "$@" | web_content_hash)"
    if [[ -f "$copy/.zed-web-patch" && "$(cat "$copy/.zed-web-patch")" == "$stamp" ]]; then
        return
    fi
    rm -rf "$copy"
    mkdir -p "$(dirname "$copy")"
    cp -R "$source" "$copy"
    for patch in "$@"; do
        patch --quiet --directory "$copy" --strip 1 < "$patch"
    done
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
# dependency, with those of a copy of the repository with the patches applied.
web_patch_git() {
    local config=$1 package=$2 revision=$3
    shift 3
    local patch=$1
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
    web_patched_copy "$checkout" "$copy" "$@"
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

# Applies the patches of one package (web_patches_config).
web_apply_patches() {
    local config=$1 state=$2 multithreaded=$3 package=$4
    shift 4
    local version scope patch
    version=$(awk 'NR == 1 { print $3 }' "$1")
    scope=$(awk 'NR == 1 { print $4 }' "$1")
    for patch in "$@"; do
        if [[ "$(awk 'NR == 1 { print $3 }' "$patch")" != "$version" ||
            "$(awk 'NR == 1 { print $4 }' "$patch")" != "$scope" ]]; then
            echo "error: $patch is not for $package $version $scope, as $1 is" >&2
            return 1
        fi
    done
    if [[ "$version" =~ ^[0-9a-f]{40}$ ]]; then
        if [[ "$scope" == multithreaded ]] && ((!multithreaded)); then
            return
        fi
        web_patch_git "$config" "$package" "$version" "$@"
    elif ((multithreaded)); then
        web_patched_copy "$(web_registry_source "$package" "$version")" \
            "$state/patched/$package" "$@"
        echo "[patch.crates-io.$package]" >> "$config"
        echo "path = \"$state/patched/$package\"" >> "$config"
    fi
}

web_patches_config() {
    local state=$1 multithreaded=$2
    local config="$state/config.toml"
    local patch name package group_package=""
    local group=()
    mkdir -p "$state"
    cp Cargo.lock "$state/Cargo.lock"
    {
        echo "[resolver]"
        echo "lockfile-path = \"$state/Cargo.lock\""
    } > "$config"
    # The patches of a package are consecutive in the order of their names: `<package>.`
    # starts them all, and a package's name has no dot.
    for patch in "$web_patches_directory"/*.patch; do
        [[ -f "$patch" ]] || continue
        name=$(basename "$patch" .patch)
        package=${name%%.*}
        if web_patch_skipped "$package" || web_patch_skipped "$name"; then
            echo "warning: building without the patch $name" >&2
            continue
        fi
        if [[ "$package" != "$group_package" && ${#group[@]} -gt 0 ]]; then
            web_apply_patches "$config" "$state" "$multithreaded" "$group_package" "${group[@]}"
            group=()
        fi
        group_package=$package
        group+=("$patch")
    done
    if [[ ${#group[@]} -gt 0 ]]; then
        web_apply_patches "$config" "$state" "$multithreaded" "$group_package" "${group[@]}"
    fi
}
