// @ts-check
// Whether V8 compiled the module or took it from its code cache, from a Chromium trace of the
// page load: the WebAssembly events of V8 and Blink, by name, with their count and duration.

// Blink reports the code cache (`v8.wasm.cachedModule`, `v8.wasm.moduleCacheHit`...) in the
// disabled-by-default timeline category. V8 reports its compilation in the others, an event per
// function: they slow the startup down, so they are only traced on demand
// (ZED_WEB_PERF_WASM_DETAIL=1).
const CATEGORIES = ["disabled-by-default-devtools.timeline"];
const DETAILED_CATEGORIES = [
    "v8.wasm",
    "disabled-by-default-v8.wasm.detailed",
    "disabled-by-default-v8.wasm.turbofan",
];

/** Starts tracing the WebAssembly events of `page`. Returns the function that stops it. */
async function startWasmTrace(context, page) {
    const session = await context.newCDPSession(page);
    const events = [];
    session.on("Tracing.dataCollected", ({ value }) => events.push(...value));
    const complete = new Promise((resolve) => session.once("Tracing.tracingComplete", resolve));
    await session.send("Tracing.start", {
        traceConfig: {
            includedCategories:
                process.env.ZED_WEB_PERF_WASM_DETAIL === "1"
                    ? [...CATEGORIES, ...DETAILED_CATEGORIES]
                    : CATEGORIES,
            recordMode: "recordAsMuchAsPossible",
        },
        transferMode: "ReportEvents",
    });
    return async () => {
        await session.send("Tracing.end");
        await complete;
        await session.detach();
        return summarize(events);
    };
}

/** Events about WebAssembly, by name: how many, and their total duration in milliseconds. */
function summarize(events) {
    const byName = {};
    for (const event of events) {
        const name = event.name ?? "";
        const category = event.cat ?? "";
        if (!/wasm/i.test(name) && !/wasm/i.test(category)) {
            continue;
        }
        const summary = (byName[name] ??= { count: 0, ms: 0 });
        summary.count += 1;
        if (typeof event.dur === "number") {
            summary.ms += event.dur / 1000;
        }
    }
    for (const summary of Object.values(byName)) {
        summary.ms = Math.round(summary.ms * 10) / 10;
    }
    return byName;
}

/** Whether the trace shows the module coming from V8's code cache. */
function usedCodeCache(summary) {
    return "v8.wasm.moduleCacheHit" in summary;
}

/** Whether the trace shows V8 writing the module to its code cache. */
function wroteCodeCache(summary) {
    return "v8.wasm.cachedModule" in summary;
}

module.exports = { startWasmTrace, usedCodeCache, wroteCodeCache };
