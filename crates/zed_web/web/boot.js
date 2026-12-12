// Starts the web client. script/build-web replaces the @...@ names with the hashed file names.
// The page's content security policy forbids inline scripts, hence this module.
import init from "./@SCRIPT@";

const status = document.getElementById("status");

try {
    // Runs the module's start function, which hands over to GPUI: it creates its own canvas and
    // reports graphics failures on the page itself.
    await init({ module_or_path: new URL("./@WASM@", import.meta.url) });
    status.hidden = true;
} catch (error) {
    console.error(error);
    status.textContent = `Zed could not start: ${error?.message ?? error}`;
    status.setAttribute("role", "alert");
}
