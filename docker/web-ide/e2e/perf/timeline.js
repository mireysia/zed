// @ts-check
// The startup of the web client as the page records it: its own marks and those of the web
// client (`zed:...`), Navigation and Resource Timing, and #status. Turned into the measures and
// counts of `project-benchmarks scenario`, so that `project-benchmarks report` merges the passes
// and compares them with a baseline.

/**
 * Runs in the page before its scripts: records the long animation frames (Chrome 123+), which
 * the performance timeline does not keep.
 */
function recordLongFrames() {
    window.__zedLongFrames = [];
    try {
        new PerformanceObserver((list) => {
            for (const frame of list.getEntries()) {
                window.__zedLongFrames.push({
                    start: frame.startTime,
                    duration: frame.duration,
                    blocking: frame.blockingDuration,
                    scripts: frame.scripts
                        .slice(0, 3)
                        .map((script) => `${script.invoker} ${Math.round(script.duration)} ms`),
                });
            }
        }).observe({ type: "long-animation-frame", buffered: true });
    } catch {
        // Not every browser has long animation frames.
    }
}

/** Runs in the page: everything the startup left on the performance timeline. */
function readTimeline() {
    const navigation = /** @type {PerformanceNavigationTiming} */ (
        performance.getEntriesByType("navigation")[0]
    );
    const marks = {};
    for (const mark of performance.getEntriesByType("mark")) {
        if (mark.name.startsWith("zed:") && !(mark.name in marks)) {
            marks[mark.name] = mark.startTime;
        }
    }
    const tokenWaits = performance
        .getEntriesByName("zed:token-wait")
        .map((wait) => ({ start: wait.startTime, end: wait.startTime + wait.duration }));
    const resources = performance.getEntriesByType("resource").map((entry) => {
        const resource = /** @type {PerformanceResourceTiming} */ (entry);
        return {
            path: new URL(resource.name).pathname,
            startTime: resource.startTime,
            connectStart: resource.connectStart,
            connectEnd: resource.connectEnd,
            requestStart: resource.requestStart,
            responseStart: resource.responseStart,
            responseEnd: resource.responseEnd,
            transferSize: resource.transferSize,
            encodedBodySize: resource.encodedBodySize,
            decodedBodySize: resource.decodedBodySize,
            protocol: resource.nextHopProtocol,
        };
    });
    const status = document.getElementById("status");
    return {
        navigation: {
            connectStart: navigation.connectStart,
            connectEnd: navigation.connectEnd,
            responseStart: navigation.responseStart,
            responseEnd: navigation.responseEnd,
            transferSize: navigation.transferSize,
            protocol: navigation.nextHopProtocol,
        },
        marks,
        tokenWaits,
        resources,
        status: status ? { ...status.dataset } : {},
        longFrames: window.__zedLongFrames ?? [],
    };
}

/** The marks the startup must have left once the client is connected and has drawn. */
const REQUIRED_MARKS = ["zed:first-frame", "zed:connected"];

/**
 * Waits until the web client is connected and has drawn its first frame, then reads it all.
 * Fails as soon as the page reports a failure.
 */
async function collectTimeline(page, { timeout }) {
    const outcome = await page.waitForFunction(
        (required) => {
            const status = document.getElementById("status");
            if (status?.dataset.state === "failed" || status?.dataset.connection === "failed") {
                return `failed: ${status.textContent} ${status.dataset.connectionMessage ?? ""}`;
            }
            const names = new Set(performance.getEntriesByType("mark").map((mark) => mark.name));
            return required.every((name) => names.has(name)) && "done";
        },
        REQUIRED_MARKS,
        { timeout, polling: 100 },
    );
    const result = await outcome.jsonValue();
    if (result !== "done") {
        throw new Error(`the web client did not start: ${result}`);
    }
    return page.evaluate(readTimeline);
}

// Measure name → mark, in the order of the startup.
const MARKS = [
    ["boot", "zed:boot"],
    ["dev_info", "zed:dev-info"],
    ["ticket", "zed:ticket"],
    ["probe_session", "zed:probe-session"],
    ["pings", "zed:pings"],
    ["diagnostic", "zed:diagnostic"],
    ["module.compiled", "zed:module-compiled"],
    ["module.instantiated", "zed:module-instantiated"],
    ["start", "zed:start"],
    ["initialized", "zed:initialized"],
    ["first_frame", "zed:first-frame"],
    ["session", "zed:session"],
    ["worktree", "zed:worktree"],
    ["tree", "zed:connected"],
];

const MODULE = /\/assets\/zed_web_bg-[0-9a-f]+\.wasm$/;
const GLUE = /\/assets\/zed_web-[0-9a-f]+\.js$/;

/**
 * Measures (milliseconds from navigation, without the time the token form waited) and counts
 * of one page load.
 */
function startupMeasures(timeline) {
    // Leaves out every wait for the token that ended before `time`.
    const withoutTokenWait = (time) =>
        time -
        timeline.tokenWaits
            .filter((wait) => wait.end <= time)
            .reduce((total, wait) => total + (wait.end - wait.start), 0);
    const measures = {};
    const set = (name, time) => {
        if (typeof time === "number" && time > 0) {
            measures[name] = withoutTokenWait(time);
        }
    };

    set("html", timeline.navigation.responseEnd);
    for (const [name, mark] of MARKS) {
        set(name, timeline.marks[mark]);
    }
    const module = timeline.resources.find((resource) => MODULE.test(resource.path));
    const glue = timeline.resources.find((resource) => GLUE.test(resource.path));
    if (module) {
        set("module.request", module.requestStart || module.startTime);
        set("module.first_byte", module.responseStart);
        set("module.downloaded", module.responseEnd);
    }
    if (glue) {
        set("glue.downloaded", glue.responseEnd);
    }
    if (measures.first_frame !== undefined && measures.worktree !== undefined) {
        measures.usable = Math.max(measures.first_frame, measures.worktree);
    }
    const rtt = Number.parseFloat(timeline.status.rttMs);

    // HTTP connections of the page: as the DevTools protocol counted them when given, else the
    // document's and each resource's that took time to set one up.
    const connections =
        timeline.httpConnections ??
        (timeline.navigation.connectEnd > timeline.navigation.connectStart ? 1 : 0) +
            timeline.resources.filter((resource) => resource.connectEnd > resource.connectStart)
                .length;
    const counts = {
        "tree.entries": Number.parseInt(timeline.status.entries ?? "0", 10),
        connections,
        "requests.before_diagnostic": timeline.resources.filter(
            (resource) => resource.startTime < (timeline.marks["zed:diagnostic"] ?? Infinity),
        ).length,
    };
    if (module) {
        counts["module.transfer_bytes"] = module.transferSize;
        counts["module.encoded_bytes"] = module.encodedBodySize;
        counts["module.decoded_bytes"] = module.decodedBodySize;
    }
    counts["page.transfer_bytes"] =
        timeline.navigation.transferSize +
        timeline.resources.reduce((total, resource) => total + resource.transferSize, 0);
    return { measures, counts, rttMs: Number.isNaN(rtt) ? undefined : rtt };
}

/** One pass in the JSON form of `project-benchmarks scenario`. */
function scenarioResults({ profile, state, meta, loads }) {
    const samples = {};
    const counts = {};
    for (const load of loads) {
        const { measures, counts: loadCounts, rttMs } = startupMeasures(load);
        for (const [name, value] of Object.entries(measures)) {
            (samples[name] ??= []).push(value);
        }
        if (rttMs !== undefined) {
            (samples["rtt.pretest"] ??= []).push(rttMs);
        }
        Object.assign(counts, loadCounts);
    }
    const order = [...MARKS.map(([name]) => name), "html", "glue.downloaded", "module.request"];
    const measures = Object.entries(samples)
        .sort(([left], [right]) => rank(order, left) - rank(order, right))
        .map(([name, values]) => milliseconds(name, profile, values));
    return {
        scenario: "web-startup",
        profile,
        server_state: state,
        passes: 1,
        meta,
        measures,
        counts,
        memory: {},
        progress: [],
    };
}

function rank(order, name) {
    const index = order.indexOf(name);
    return index === -1 ? order.length : index;
}

/** The same fields as `Measure::milliseconds` in project-benchmarks. */
function milliseconds(name, profile, samples) {
    const sorted = [...samples].sort((left, right) => left - right);
    const percentile = (fraction) =>
        sorted[Math.min(sorted.length, Math.max(1, Math.ceil(fraction * sorted.length))) - 1];
    const p50 = percentile(0.5);
    return {
        name,
        profile,
        unit: "ms",
        samples,
        p50,
        p95: percentile(0.95),
        min: sorted[0],
        max: sorted[sorted.length - 1],
        pass_p50s: [p50],
    };
}

module.exports = { collectTimeline, readTimeline, recordLongFrames, scenarioResults, startupMeasures };
