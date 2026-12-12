# Sourced by the scripts that build for wasm32-unknown-unknown.
#
# Crates with C sources (zstd-sys, ring...) compile them with the `cc` crate, which needs a clang
# that has a WebAssembly backend. Apple's clang has none, so on macOS this points `cc` at
# Homebrew's LLVM (`brew install llvm`). Debian's clang already targets wasm.

if [[ "$(uname -s)" == Darwin && -z "${CC_wasm32_unknown_unknown:-}" ]]; then
    llvm_prefix=$(brew --prefix llvm 2>/dev/null || true)
    if [[ -n "$llvm_prefix" && -x "$llvm_prefix/bin/clang" ]]; then
        export CC_wasm32_unknown_unknown="$llvm_prefix/bin/clang"
        export AR_wasm32_unknown_unknown="$llvm_prefix/bin/llvm-ar"
    else
        echo "warning: Apple's clang cannot compile C for wasm; run \`brew install llvm\`" >&2
    fi
    unset llvm_prefix
fi
