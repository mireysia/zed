//! The languages that Zed ships, for the web client. Their configurations and queries come with
//! the module (crate `grammars`); their grammars are modules of their own, downloaded when a
//! file of their language opens (`grammar_loader`).
//!
//! Desktop Zed registers them with `languages::init`, which adds their language servers, task
//! contexts and toolchains: in a remote project, those run on the server.

use std::sync::Arc;

use futures::FutureExt as _;
use gpui::SharedString;
use language::{LanguageRegistry, LoadedLanguage, ManifestName};

/// The languages of `languages::init`, by the name of their directory in `grammars`.
const LANGUAGES: &[&str] = &[
    "bash",
    "c",
    "cpp",
    "css",
    "diff",
    "env",
    "gitcommit",
    "go",
    "gomod",
    "gowork",
    "javascript",
    "jsdoc",
    "json",
    "jsonc",
    "markdown",
    "markdown-inline",
    "python",
    "regex",
    "rust",
    "tsx",
    "typescript",
    "yaml",
    "zed-keybind-context",
];

/// Registers the languages that Zed ships. Each loads when a file needs it, and its grammar
/// with it.
pub fn register(languages: &LanguageRegistry) {
    for &name in LANGUAGES {
        let config = grammars::load_config(name);
        // The manifests of `languages::init`.
        let manifest_name = match name {
            "rust" => Some("Cargo.toml"),
            "python" => Some("pyproject.toml"),
            _ => None,
        }
        .map(|manifest| ManifestName::from(SharedString::new_static(manifest)));
        languages.register_language(
            config.name.clone(),
            config.grammar.clone(),
            config.matcher.clone(),
            config.hidden,
            manifest_name.clone(),
            Arc::new(move || {
                let config = config.clone();
                let manifest_name = manifest_name.clone();
                async move {
                    Ok(LoadedLanguage {
                        config,
                        queries: grammars::load_queries(name),
                        context_provider: None,
                        toolchain_provider: None,
                        manifest_name,
                    })
                }
                .boxed()
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use language::LanguageRegistry;

    /// Each language loads with its grammar, and its queries compile against it: natively, with
    /// the grammars linked into the tests, which are the sources of the client's.
    #[gpui::test]
    async fn the_shipped_languages_load_with_their_grammar(cx: &mut gpui::TestAppContext) {
        let languages = Arc::new(LanguageRegistry::new(cx.executor()));
        languages.register_native_grammars(grammars::native_grammars());
        super::register(&languages);
        for &name in super::LANGUAGES {
            let config = grammars::load_config(name);
            let language = languages
                .language_for_name(&config.name.0)
                .await
                .unwrap_or_else(|error| panic!("{name} does not load: {error:#}"));
            assert!(language.grammar().is_some(), "{name} has no grammar");
        }
    }
}
