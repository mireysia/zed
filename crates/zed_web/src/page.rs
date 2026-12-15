//! What the views show the page: marks on its performance timeline, and hidden lists that
//! reflect what the canvas draws, for tests, which can't read the canvas. Natively, where the
//! views are tested, there is no page: these do nothing.

/// One item of a reflected list: the data attributes of an `<li>`, without their `data-` prefix.
pub type ReflectedItem = Vec<(&'static str, String)>;

/// Marks a moment on the browser's performance timeline, where the bench reads it.
pub fn mark(name: &str) {
    #[cfg(target_family = "wasm")]
    crate::mark_startup(name);
    #[cfg(not(target_family = "wasm"))]
    let _ = name;
}

/// The page's clock, `performance.now()`, in milliseconds. Natively, where there is no page,
/// zero.
pub fn now_ms() -> f64 {
    #[cfg(target_family = "wasm")]
    return web_sys::window()
        .and_then(|window| window.performance())
        .map(|performance| performance.now())
        .unwrap_or_default();
    #[cfg(not(target_family = "wasm"))]
    0.0
}

/// Replaces the items of the hidden list `id`, created at the end of the page's body the first
/// time.
pub fn reflect_list(id: &str, attributes: &[(&'static str, String)], items: &[ReflectedItem]) {
    #[cfg(target_family = "wasm")]
    if let Err(error) = web::reflect_list(id, attributes, items) {
        log::warn!("cannot reflect #{id} in the page: {error:?}");
    }
    #[cfg(not(target_family = "wasm"))]
    let _ = (id, attributes, items);
}

#[cfg(target_family = "wasm")]
mod web {
    use super::ReflectedItem;
    use wasm_bindgen::JsValue;

    pub(super) fn reflect_list(
        id: &str,
        attributes: &[(&'static str, String)],
        items: &[ReflectedItem],
    ) -> Result<(), JsValue> {
        let document = web_sys::window()
            .and_then(|window| window.document())
            .ok_or_else(|| JsValue::from_str("no document"))?;
        let list = match document.get_element_by_id(id) {
            Some(list) => list,
            None => {
                let list = document.create_element("ol")?;
                list.set_id(id);
                list.set_attribute("hidden", "")?;
                document
                    .body()
                    .ok_or_else(|| JsValue::from_str("no body"))?
                    .append_child(&list)?;
                list
            }
        };
        for (name, value) in attributes {
            list.set_attribute(&format!("data-{name}"), value)?;
        }
        // Not `innerHTML`, which the page's Trusted Types policy refuses: an exception thrown
        // there would unwind through Rust frames without running their destructors.
        list.set_text_content(None);
        for item in items {
            let element = document.create_element("li")?;
            for (name, value) in item {
                element.set_attribute(&format!("data-{name}"), value)?;
            }
            list.append_child(&element)?;
        }
        Ok(())
    }
}

/// The text that the page asks to be told about, in `data-zed-terminal-watch` of its root
/// element: the terminal marks `zed:terminal-watch` once it shows it, and clears it. Natively,
/// none.
pub fn watched_terminal_text() -> Option<String> {
    #[cfg(target_family = "wasm")]
    return web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.document_element())
        .and_then(|root| root.get_attribute("data-zed-terminal-watch"))
        .filter(|text| !text.is_empty());
    #[cfg(not(target_family = "wasm"))]
    None
}

pub fn clear_watched_terminal_text() {
    #[cfg(target_family = "wasm")]
    if let Some(root) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.document_element())
        && let Err(error) = root.remove_attribute("data-zed-terminal-watch")
    {
        log::warn!("cannot clear the watched terminal text: {error:?}");
    }
}
