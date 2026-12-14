// The script each web worker of a multithreaded build starts from. GPUI's dispatcher spawns its
// workers with wasm_thread, which sends each one the compiled module, the shared memory and the
// closure to run. The build replaces @SCRIPT@ with the hashed name of the wasm-bindgen glue.
//
// Served from the page's own origin, unlike wasm_thread's default `blob:` script, which the
// page's content security policy refuses.
import init, { wasm_thread_entry_point } from "./@SCRIPT@";

self.onmessage = async (event) => {
    const [module, memory, work] = event.data;
    try {
        await init({ module_or_path: module, memory });
    } catch (error) {
        console.error(error);
        // Rethrown outside the promise, so that the page's `onerror` of the worker sees it.
        setTimeout(() => {
            throw error;
        });
        return;
    }
    // Runs the thread's closure, then lets the worker end.
    wasm_thread_entry_point(work);
    close();
};
