// The benchmarks page: loads buck2's data and the module, runs the benchmarks, and measures what
// the main thread goes through meanwhile. script/build-web-benchmarks replaces the @...@ names.
//
// URL parameters: `runs` (30) and `warmup` (3), `only` (a substring of the benchmarks' names),
// `timers=0` to skip the JavaScript timer chains. `stress=mutex` or `stress=text` (with
// `seconds`, 10 by default) runs a stress of the locks that the main thread shares with workers
// instead: see crates/web_benchmarks/src/stress.rs.
//
// The page ends with data-state="done" on #state and the results, as JSON, in #results: the
// browser's capabilities, the JavaScript timer chains, then each benchmark with its runs and
// statistics.
import init, { run, stress } from "./@SCRIPT@";

// The script web workers start from, in the multithreaded build only.
const WORKER_SCRIPT = "@WORKER@";
const MULTITHREADED = WORKER_SCRIPT !== "";

const parameters = new URLSearchParams(location.search);
const runs = Number(parameters.get("runs") ?? 30);
const warmup = Number(parameters.get("warmup") ?? 3);
const only = parameters.get("only");
const state = document.getElementById("state");
const tableBody = document.querySelector("#table tbody");
const results = {
    build: MULTITHREADED ? "multithreaded" : "single-threaded",
    runs,
    warmup,
    startedAt: new Date().toISOString(),
    capabilities: null,
    timerChains: [],
    benchmarks: [],
    summary: null,
};
document.getElementById("build").textContent = `(${results.build})`;

function setState(value, message) {
    state.dataset.state = value;
    state.textContent = message;
}

// Every frame's start, to find the longest gap during each run.
const frames = [];
function onFrame(time) {
    frames.push(time);
    requestAnimationFrame(onFrame);
}
requestAnimationFrame(onFrame);

// Long animation frames: frames that took more than 50 ms, with what blocked them (Chrome).
const longAnimationFrames = [];
if (PerformanceObserver.supportedEntryTypes?.includes("long-animation-frame")) {
    new PerformanceObserver((list) => longAnimationFrames.push(...list.getEntries())).observe({
        type: "long-animation-frame",
    });
}

function percentile(values, fraction) {
    if (values.length === 0) {
        return null;
    }
    const sorted = [...values].sort((a, b) => a - b);
    return sorted[Math.min(sorted.length - 1, Math.floor(fraction * sorted.length))];
}

/** The longest interval between two frames that overlaps [start, end]. */
function longestFrameGap(start, end) {
    let longest = 0;
    for (let index = 1; index < frames.length; index++) {
        const previous = frames[index - 1];
        const next = frames[index];
        if (next >= start && previous <= end) {
            longest = Math.max(longest, next - previous);
        }
    }
    return longest;
}

function longestAnimationFrame(start, end) {
    let longest = 0;
    for (const entry of longAnimationFrames) {
        if (entry.startTime <= end && entry.startTime + entry.duration >= start) {
            longest = Math.max(longest, entry.duration);
        }
    }
    return longest;
}

function round(value) {
    return value === null || value === undefined ? null : Math.round(value * 1000) / 1000;
}

function addRow(name, cells) {
    const row = document.createElement("tr");
    for (const value of [name, ...cells]) {
        const cell = document.createElement("td");
        cell.textContent =
            typeof value === "number" ? value.toFixed(value < 10 ? 2 : 1) : (value ?? "");
        row.append(cell);
    }
    tableBody.append(row);
}

/** Chains `hops` callbacks, each scheduled by the previous one, and times each hop. */
function timerChain(schedule, hops) {
    return new Promise((resolve) => {
        const hopsMs = [];
        let last = performance.now();
        const hop = () => {
            const now = performance.now();
            hopsMs.push(now - last);
            last = now;
            if (hopsMs.length < hops) {
                schedule(hop);
            } else {
                resolve(hopsMs);
            }
        };
        schedule(hop);
    });
}

async function measureTimerChains() {
    const channel = new MessageChannel();
    let onMessage = null;
    channel.port1.onmessage = () => onMessage();
    const chains = {
        setTimeout: (hop) => setTimeout(hop, 0),
        MessageChannel: (hop) => {
            onMessage = hop;
            channel.port2.postMessage(null);
        },
    };
    if (typeof globalThis.scheduler?.postTask === "function") {
        chains["scheduler.postTask"] = (hop) => scheduler.postTask(hop);
    }
    for (const [name, schedule] of Object.entries(chains)) {
        const hopsMs = [];
        const totalsMs = [];
        for (let index = 0; index < 5; index++) {
            const started = performance.now();
            hopsMs.push(...(await timerChain(schedule, 1000)));
            totalsMs.push(performance.now() - started);
        }
        const chain = {
            name: `js-timer-chain/${name}-1000`,
            totalP50Ms: round(percentile(totalsMs, 0.5)),
            hopP50Ms: round(percentile(hopsMs, 0.5)),
            hopP95Ms: round(percentile(hopsMs, 0.95)),
            hopMaxMs: round(Math.max(...hopsMs)),
            // Hops from the sixth on, where HTML lets browsers clamp nested timers to 4 ms.
            nestedHopP50Ms: round(percentile(hopsMs.filter((_, hop) => hop % 1000 >= 5), 0.5)),
        };
        results.timerChains.push(chain);
        addRow(chain.name, [
            chain.totalP50Ms,
            null,
            null,
            null,
            null,
            null,
            null,
            chain.hopP50Ms,
            chain.hopP95Ms,
            chain.hopMaxMs,
        ]);
    }
    channel.port1.close();
}

async function measureCapabilities() {
    const sharedMemory = (pages) => {
        try {
            new WebAssembly.Memory({ initial: 1, maximum: pages, shared: true });
            return true;
        } catch (error) {
            return String(error);
        }
    };
    let webgpu = false;
    try {
        webgpu = navigator.gpu ? (await navigator.gpu.requestAdapter()) !== null : false;
    } catch (error) {
        webgpu = String(error);
    }
    return {
        userAgent: navigator.userAgent,
        hardwareConcurrency: navigator.hardwareConcurrency,
        crossOriginIsolated: globalThis.crossOriginIsolated === true,
        sharedArrayBuffer: typeof SharedArrayBuffer === "function",
        atomicsWaitAsync: typeof Atomics?.waitAsync === "function",
        sharedMemory4GiB: sharedMemory(65536),
        sharedMemory2GiB: sharedMemory(32768),
        sharedMemory1GiB: sharedMemory(16384),
        webgpu,
        webgl2: document.createElement("canvas").getContext("webgl2") !== null,
        trustedTypes: typeof globalThis.trustedTypes?.createPolicy === "function",
        longAnimationFrames: PerformanceObserver.supportedEntryTypes?.includes(
            "long-animation-frame",
        ),
        schedulerPostTask: typeof globalThis.scheduler?.postTask === "function",
        measureUserAgentSpecificMemory:
            typeof performance.measureUserAgentSpecificMemory === "function",
    };
}

/**
 * Lets wasm_thread start web workers from the worker script, and from nothing else: Trusted Types
 * refuse a plain string in `new Worker()`, and wasm_thread only has the script's URL as a string.
 */
function allowWorkerScript(url) {
    if (typeof globalThis.trustedTypes?.createPolicy !== "function") {
        return;
    }
    trustedTypes.createPolicy("default", {
        createScriptURL(value, _type, sink) {
            return sink === "Worker constructor" && value === url ? value : null;
        },
    });
}

function onResult(json) {
    const benchmark = JSON.parse(json);
    const column = (name) => benchmark.runs.map((run) => run[name]);
    const hopsMs = benchmark.runs.flatMap((run) => run.hopsMs);
    const frameGaps = benchmark.runs.map((run) => longestFrameGap(run.start, run.end));
    const animationFrames = benchmark.runs.map((run) => longestAnimationFrame(run.start, run.end));
    benchmark.stats = {
        totalP50Ms: round(percentile(column("totalMs"), 0.5)),
        totalP95Ms: round(percentile(column("totalMs"), 0.95)),
        workP50Ms: round(percentile(column("workMs"), 0.5)),
        workP95Ms: round(percentile(column("workMs"), 0.95)),
        longestTaskP50Ms: round(percentile(column("longestTaskMs"), 0.5)),
        longestTaskP95Ms: round(percentile(column("longestTaskMs"), 0.95)),
        frameGapP50Ms: round(percentile(frameGaps, 0.5)),
        frameGapP95Ms: round(percentile(frameGaps, 0.95)),
        longAnimationFrameP95Ms: round(percentile(animationFrames, 0.95)),
        hopP50Ms: round(percentile(hopsMs, 0.5)),
        hopP95Ms: round(percentile(hopsMs, 0.95)),
        hopMaxMs: hopsMs.length > 0 ? round(Math.max(...hopsMs)) : null,
        grammarLoadMs: benchmark.runs
            .map((run) => run.grammarLoadMs)
            .filter((load) => load !== null)
            .map(round),
    };
    // The hops are summarized: thousands of them per run would swamp the JSON.
    for (const run of benchmark.runs) {
        delete run.hopsMs;
    }
    results.benchmarks.push(benchmark);
    const stats = benchmark.stats;
    addRow(benchmark.error ? `${benchmark.name}: ${benchmark.error}` : benchmark.name, [
        stats.totalP50Ms,
        stats.totalP95Ms,
        stats.workP50Ms,
        stats.longestTaskP50Ms,
        stats.frameGapP50Ms,
        stats.frameGapP95Ms,
        stats.longAnimationFrameP95Ms,
        stats.hopP50Ms,
        stats.hopP95Ms,
        stats.hopMaxMs,
    ]);
    setState("running", `Ran ${benchmark.name}…`);
}

async function onDone(json) {
    results.summary = JSON.parse(json);
    if (typeof performance.measureUserAgentSpecificMemory === "function") {
        try {
            const memory = await performance.measureUserAgentSpecificMemory();
            results.summary.pageMemoryBytes = memory.bytes;
            results.summary.pageMemoryBreakdown = memory.breakdown
                .filter((entry) => entry.bytes > 0)
                .map((entry) => ({
                    bytes: entry.bytes,
                    types: entry.types,
                    scopes: entry.attribution.map((attribution) => attribution.scope),
                }));
        } catch (error) {
            results.summary.pageMemoryError = String(error);
        }
    }
    results.finishedAt = new Date().toISOString();
    document.getElementById("results").textContent = JSON.stringify(results, null, 2);
    if (results.summary.error) {
        setState("failed", `Failed: ${results.summary.error}`);
    } else {
        setState("done", "Done.");
    }
}

/** Runs a stress of the main thread's locks, and reports whether the main thread trapped. */
async function runStress(kind, workerScriptUrl) {
    const seconds = Number(parameters.get("seconds") ?? 10);
    const errors = [];
    addEventListener("error", (event) => errors.push(String(event.error ?? event.message)));
    addEventListener("unhandledrejection", (event) => errors.push(String(event.reason)));
    const font =
        kind === "text"
            ? new Uint8Array(await (await fetch("data/Lilex-Regular.ttf")).arrayBuffer())
            : null;
    setState("running", `Stressing the main thread's locks (${kind}) for ${seconds} s…`);
    const start = performance.now();
    const done = new Promise((resolve) =>
        stress({
            kind,
            seconds,
            parallelism: navigator.hardwareConcurrency,
            font,
            workerScriptUrl,
            onDone: (json) => resolve(JSON.parse(json)),
        }),
    );
    // A main thread that trapped never reports: its task died with the trap.
    const timeout = new Promise((resolve) => setTimeout(() => resolve(null), (seconds + 20) * 1000));
    const outcome = await Promise.race([done, timeout]);
    const end = performance.now();
    results.stress = {
        kind,
        seconds,
        outcome,
        // A trap may also kill the window's tasks only, while the stress's own task ends.
        trapped:
            outcome === null || errors.some((error) => error.includes("Atomics.wait")),
        errors: [...new Set(errors)],
        pageFrames: frames.filter((time) => time >= start && time <= end).length,
        longestFrameGapMs: round(longestFrameGap(start, end)),
    };
    document.getElementById("results").textContent = JSON.stringify(results, null, 2);
    if (results.stress.trapped || outcome.error) {
        setState(
            "failed",
            `Stress ${kind}: ${outcome?.error ?? `trapped: ${results.stress.errors.join("; ")}`}`,
        );
    } else {
        setState("done", `Stress ${kind}: done.`);
    }
}

async function main() {
    results.capabilities = await measureCapabilities();
    document.getElementById("capabilities").textContent = JSON.stringify(
        results.capabilities,
        null,
        2,
    );
    if (MULTITHREADED && !results.capabilities.crossOriginIsolated) {
        setState("failed", "This page is not cross-origin isolated: no shared memory, no threads.");
        return;
    }

    const workerScriptUrl = MULTITHREADED
        ? new URL(`./${WORKER_SCRIPT}`, import.meta.url).href
        : null;
    const stressKind = parameters.get("stress");
    if (stressKind) {
        if (workerScriptUrl) {
            allowWorkerScript(workerScriptUrl);
        }
        await init({ module_or_path: new URL("./@WASM@", import.meta.url) });
        await runStress(stressKind, workerScriptUrl);
        return;
    }

    const text = (path) =>
        fetch(new URL(path, import.meta.url)).then((response) => {
            if (!response.ok) {
                throw new Error(`${path}: ${response.status}`);
            }
            return response;
        });
    const [tree, guiSnapshots, concurrency, grammar] = await Promise.all([
        text("data/tree.txt").then((response) => response.text()),
        text("data/gui_snapshots.rs").then((response) => response.text()),
        text("data/buck2_concurrency_lib.rs").then((response) => response.text()),
        text("data/tree-sitter-rust.wasm").then((response) => response.arrayBuffer()),
    ]);

    if (parameters.get("timers") !== "0") {
        setState("running", "Timing the JavaScript timer chains…");
        await measureTimerChains();
    }

    setState("running", "Starting the module…");
    if (workerScriptUrl) {
        allowWorkerScript(workerScriptUrl);
    }
    await init({ module_or_path: new URL("./@WASM@", import.meta.url) });
    run({
        tree,
        files: [
            ["gui_snapshots.rs", guiSnapshots],
            ["buck2_concurrency/src/lib.rs", concurrency],
        ],
        grammar: new Uint8Array(grammar),
        runs,
        warmup,
        parallelism: navigator.hardwareConcurrency,
        only,
        workerScriptUrl,
        onResult,
        onDone,
    });
}

main().catch((error) => {
    console.error(error);
    setState("failed", `Failed: ${error?.message ?? error}`);
});
