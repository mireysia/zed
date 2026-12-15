// Starts the web client once the WebTransport pre-test passes. script/build-web replaces the
// @...@ names with the hashed file names. The page's content security policy forbids inline
// scripts, hence these modules.
//
// The outcome stays in #status after the start, for tests and for the curious: data-state
// (checking, token, loading, started or failed), data-error, the round trip time and how it was
// measured, and the milliseconds from navigation to the diagnostic and to the start, without the
// time the token form waited for the user. Once started, the web client adds its connection to
// the server: data-connection (connecting, connected or failed), data-worktree, data-entries,
// data-files, data-connection-error and data-connected-ms.
//
// Each step of the startup is also a mark on the performance timeline (`zed:...`, from here, from
// the pre-test and from the web client), and each wait for the token a `zed:token-wait` measure:
// the startup measures of the bench read them with Resource Timing.
import { PreflightError, preflight } from "./@PREFLIGHT@";

performance.mark("zed:boot");

// The script that web workers start from, in the multithreaded build only (script/build-web
// --threads): its module needs shared memory, so a page that isn't cross-origin isolated can't
// run it.
const WORKER_SCRIPT = "@WORKER@";
// The fonts, files of their own next to the module (script/build-web): the browser keeps them
// cached when a new build changes the module.
const FONTS = "@FONTS@".split(",").filter((name) => name !== "");
// The grammars, modules of their own too (script/build-web-grammars): names to their file and the
// SHA-256 of its content, which the client checks before linking a grammar into its memory. The
// client downloads a grammar when a file of its language opens.
const GRAMMARS = "@GRAMMARS@";

const panel = document.getElementById("preflight");
const status = document.getElementById("status");
const tokenForm = document.getElementById("token-form");
const tokenInput = document.getElementById("token");
let tokenWaitMs = 0;

function report(state, message) {
    status.dataset.state = state;
    status.textContent = message;
}

function elapsedMs() {
    return Math.round(performance.now() - tokenWaitMs);
}

function fail(kind, message) {
    report("failed", message);
    status.dataset.error = kind;
    status.dataset.diagnosticMs = elapsedMs();
    status.setAttribute("role", "alert");
    console.error(`[zed] ${message}`);
}

/** Shows the token form, with the reason the previous token was refused if any. */
function requestToken(refusal) {
    report("token", refusal ?? "This server needs its access token.");
    tokenForm.hidden = false;
    tokenInput.focus();
    const shown = performance.now();
    return new Promise((resolve) => {
        tokenForm.addEventListener(
            "submit",
            (event) => {
                event.preventDefault();
                tokenWaitMs += performance.now() - shown;
                performance.measure("zed:token-wait", { start: shown });
                const token = tokenInput.value.trim();
                // The token is not kept in the page once sent.
                tokenInput.value = "";
                tokenForm.hidden = true;
                report("checking", "Checking the connection to the server…");
                resolve(token);
            },
            { once: true },
        );
    });
}

/**
 * Starts downloading and compiling the module, importing its glue and downloading the fonts, as
 * soon as the server gave a ticket: TCP and the token work, and the download covers the probe
 * session and its round trips. Nothing starts before: a browser without the token would download Zed for nothing.
 * Aborted if the pre-test fails, when UDP is blocked for instance. The module is public, so
 * fetching it before the session reveals nothing.
 */
function downloadModule() {
    const controller = new AbortController();
    const compiled = WebAssembly.compileStreaming(
        fetch(new URL("./@WASM@", import.meta.url), { signal: controller.signal }),
    ).then((compiled) => {
        performance.mark("zed:module-compiled");
        return compiled;
    });
    const glue = import("./@SCRIPT@");
    const fonts = Promise.all(
        FONTS.map(async (name) => {
            const response = await fetch(new URL(`./${name}`, import.meta.url), {
                signal: controller.signal,
            });
            if (!response.ok) {
                throw new Error(`the font ${name} did not download: HTTP ${response.status}`);
            }
            return response.arrayBuffer();
        }),
    ).then((fonts) => {
        performance.mark("zed:fonts-downloaded");
        return fonts;
    });
    // Awaited only once the pre-test passed: until then, a failure would be reported as unhandled.
    compiled.catch(() => {});
    glue.catch(() => {});
    fonts.catch(() => {});
    return { abort: () => controller.abort(), compiled, glue, fonts };
}

/**
 * Lets wasm_thread start web workers from the worker script, and from nothing else: Trusted Types
 * refuse a plain string in `new Worker()`, and wasm_thread only has the script's URL as a string.
 * The policy changes no header: the script is on the page's own origin, which `script-src 'self'`
 * already allows.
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

function milliseconds(value) {
    return `${value.toFixed(value < 10 ? 1 : 0)} ms`;
}

function describe(result) {
    const measure = {
        available: "over datagrams",
        unsupported: "on a stream, since this browser has no WebTransport datagrams",
        lost: "on a stream, since no datagram came back",
    }[result.datagrams];
    return (
        `Connected to ${result.workspace} (${result.platform}) over WebTransport.\n` +
        `Round trip ${milliseconds(result.rttMs)} ${measure} ` +
        `(median of ${result.samples}, ${milliseconds(result.rttMinMs)} to ` +
        `${milliseconds(result.rttMaxMs)}), session opened in ${milliseconds(result.sessionMs)}.`
    );
}

/** The grammars of the bundle, with the address of each module. */
function grammarUrls() {
    if (typeof GRAMMARS !== "object") {
        return {};
    }
    return Object.fromEntries(
        Object.entries(GRAMMARS).map(([name, { file, sha256 }]) => [
            name,
            { url: new URL(`./${file}`, import.meta.url).href, sha256 },
        ]),
    );
}

async function start() {
    if (WORKER_SCRIPT !== "" && !globalThis.crossOriginIsolated) {
        fail(
            "not-isolated",
            "This page is not cross-origin isolated (COOP and COEP headers), which the " +
                "multithreaded web client needs for its shared memory.",
        );
        return;
    }
    let result;
    let download;
    try {
        result = await preflight({
            requestToken,
            onTicket: () => {
                download = downloadModule();
            },
        });
    } catch (error) {
        download?.abort();
        if (error instanceof PreflightError) {
            fail(error.kind, error.message);
        } else {
            console.error(error);
            fail("session-failed", `The connection check failed: ${error?.message ?? error}`);
        }
        return;
    }

    const summary = describe(result);
    Object.assign(status.dataset, {
        rttMs: result.rttMs.toFixed(2),
        rttVia: result.via,
        datagrams: result.datagrams,
        diagnosticMs: elapsedMs(),
    });
    performance.mark("zed:diagnostic");
    report("loading", `${summary}\nLoading Zed…`);
    console.info(`[zed] ${summary}`);

    try {
        // The pre-test started the download once it had a ticket.
        const module = await download.glue;
        // wasm-bindgen instantiates a compiled module without compiling it again.
        await module.default({ module_or_path: await download.compiled });
        performance.mark("zed:module-instantiated");
        const workerScriptUrl =
            WORKER_SCRIPT === "" ? null : new URL(`./${WORKER_SCRIPT}`, import.meta.url).href;
        if (workerScriptUrl !== null) {
            allowWorkerScript(workerScriptUrl);
        }
        // Hands over to GPUI, which creates its own canvas and reports graphics failures on the
        // page itself, and opens the session.
        module.start({
            requestTicket: result.connection.requestTicket,
            sessionCloseCode: result.connection.sessionCloseCode,
            certificateHash: result.connection.certificateHash,
            port: result.connection.port,
            datagrams: result.datagrams,
            rttMs: result.rttMs,
            tokenWaitMs,
            workerScriptUrl,
            fonts: await download.fonts,
            grammars: grammarUrls(),
        });
    } catch (error) {
        console.error(error);
        fail("start-failed", `Zed could not start: ${error?.message ?? error}`);
        return;
    }
    status.dataset.startedMs = elapsedMs();
    performance.mark("zed:started");
    report("started", summary);
    panel.hidden = true;
}

await start();
