// @ts-check
// The startup of the web client, cold then warm, for `./dev.sh perf web` (P3). Each pass launches
// Chromium on a new profile, loads the page (cold: empty HTTP and code caches), then loads it
// again in the same profile (warm). The page and the web client mark each step of the startup;
// each load is written in the JSON form of `project-benchmarks scenario`.
const { test, expect, chromium } = require("@playwright/test");
const { mkdirSync, mkdtempSync, rmSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { join } = require("node:path");
const { submitToken } = require("../tests/helpers");
const { collectTimeline, recordLongFrames, scenarioResults, startupMeasures } = require("./timeline");
const { startWasmTrace, usedCodeCache, wroteCodeCache } = require("./wasm-trace");

// A relay to ws-perf on the loopback of e2e-perf (perf/run.sh).
const url = process.env.ZED_WEB_E2E_URL ?? "http://127.0.0.1:4434";
const profile = process.env.ZED_WEB_PERF_PROFILE ?? "local";
const runs = Number.parseInt(process.env.ZED_WEB_PERF_RUNS ?? "3", 10);
const output = process.env.ZED_WEB_PERF_OUTPUT ?? "/results/web";
// Time left to V8 after each load to tier the module up and write its code cache, before the
// next load. The trace covers it.
const settleMs = Number.parseInt(process.env.ZED_WEB_PERF_SETTLE_MS ?? "5000", 10);
// Under degrade, the module alone took close to two minutes (E15).
const loadTimeoutMs = 10 * 60_000;
const meta = JSON.parse(process.env.ZED_WEB_PERF_META ?? "{}");

/** The HTTP connections that the page's requests used, by the DevTools protocol. */
async function watchConnections(context, page) {
    const session = await context.newCDPSession(page);
    await session.send("Network.enable");
    const ids = new Set();
    session.on("Network.responseReceived", ({ response }) => {
        if (response.url.startsWith("http") && response.connectionId) {
            ids.add(response.connectionId);
        }
    });
    return { clear: () => ids.clear(), count: () => ids.size };
}

/**
 * Launches Chromium on a new profile: a context of `browser.newContext()` is off the record, and
 * Chromium keeps no code cache for those. The full Chromium in its headless mode, closer to
 * Chrome than the headless shell, Playwright's default.
 */
function launch(profileDir, netLog) {
    // No GPU in the container: the page asks GPUI for WebGL2, which SwiftShader renders.
    const args = ["--use-angle=swiftshader", "--enable-unsafe-swiftshader"];
    if (netLog) {
        args.push(`--log-net-log=${netLog}`);
    }
    return chromium.launchPersistentContext(profileDir, {
        baseURL: url,
        channel: "chromium",
        headless: true,
        args,
    });
}

test("cold and warm startups of the web client", async () => {
    test.setTimeout((runs * 2 + 1) * (loadTimeoutMs + settleMs + 60_000));
    mkdirSync(output, { recursive: true });

    // The first client of the project server starts it and waits for the scan of the whole
    // workspace; the next ones join it as it is. One load first, not measured, so that every pass
    // finds the server as a user would after a prewarm or a previous visit.
    const warmUpDir = mkdtempSync(join(tmpdir(), "zed-perf-"));
    const warmUp = await launch(warmUpDir);
    try {
        const page = warmUp.pages()[0] ?? (await warmUp.newPage());
        await submitToken(page);
        await collectTimeline(page, { timeout: loadTimeoutMs });
    } finally {
        await warmUp.close();
        rmSync(warmUpDir, { recursive: true, force: true });
    }

    for (let pass = 1; pass <= runs; pass++) {
        const profileDir = mkdtempSync(join(tmpdir(), "zed-perf-"));
        // ZED_WEB_PERF_NETLOG=1 records the network log of each pass, to read connections and
        // sessions one by one.
        const netLog =
            process.env.ZED_WEB_PERF_NETLOG === "1"
                ? join(output, `pass-${pass}-netlog.json`)
                : undefined;
        const context = await launch(profileDir, netLog);
        try {
            await context.addInitScript(recordLongFrames);
            const page = context.pages()[0] ?? (await context.newPage());
            const connections = await watchConnections(context, page);
            const browserVersion = await page.evaluate(() => navigator.userAgent);
            for (const state of ["cold", "warm"]) {
                const stopTrace = await startWasmTrace(context, page);
                connections.clear();
                const status = await submitToken(page);
                const timeline = await collectTimeline(page, { timeout: loadTimeoutMs });
                // Through the relay, a new connection takes no time on loopback: the DevTools
                // protocol tells them apart.
                timeline.httpConnections = connections.count();
                await expect(status).not.toHaveAttribute("data-connection-error");
                await page.waitForTimeout(settleMs);
                const wasm = await stopTrace();
                const results = scenarioResults({
                    profile,
                    state,
                    meta: {
                        ...meta,
                        browser: `${browserVersion}, WebGL2 on SwiftShader`,
                        code_cache_hit: String(usedCodeCache(wasm)),
                        code_cache_written: String(wroteCodeCache(wasm)),
                    },
                    loads: [timeline],
                });
                writeFileSync(
                    join(output, `pass-${pass}-${state}.json`),
                    JSON.stringify(results, null, 2),
                );
                writeFileSync(
                    join(output, `pass-${pass}-${state}.timeline.json`),
                    JSON.stringify({ ...timeline, wasm }, null, 2),
                );
                const { measures, counts } = startupMeasures(timeline);
                const at = (name) => `${Math.round(measures[name] ?? Number.NaN)} ms`;
                console.log(
                    `  pass ${pass} ${state}: usable ${at("usable")}, tree ${at("tree")}, ` +
                        `diagnostic ${at("diagnostic")}, module ${at("module.request")} → ` +
                        `${at("module.downloaded")} (${counts["module.transfer_bytes"]} bytes), ` +
                        `instantiated ${at("module.instantiated")}, first frame ${at("first_frame")}, ` +
                        `${counts["tree.entries"]} entries, code cache hit ${usedCodeCache(wasm)}, ` +
                        `written ${wroteCodeCache(wasm)}`,
                );
            }
        } finally {
            await context.close();
            rmSync(profileDir, { recursive: true, force: true });
        }
    }
});
