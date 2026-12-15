fn main() {
    // tree-sitter's loader for the browser (`js-loader`) grows the module's function table to
    // link a grammar's functions into it, and wasm-ld makes the table fixed unless told
    // otherwise. Only the module itself is linked with this, so its dependencies keep the flags
    // of the other wasm builds.
    if std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|family| family == "wasm") {
        println!("cargo::rustc-link-arg-cdylib=--growable-table");
    }
}
