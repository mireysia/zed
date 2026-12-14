// @ts-check
// The WebTransport pre-test of the web client (E14): the page reports the session and the round
// trip time before starting Zed, and says that UDP is blocked when it is, without starting Zed.
// The module downloads during the pre-test, once the server gave a ticket (P3), and the page
// cancels it if the pre-test fails.
const { test, expect } = require("@playwright/test");
const { execFileSync } = require("node:child_process");
const { report, submitToken } = require("./helpers");

// On loopback only, so that the Mac's clients of the bench keep working during the test.
const UDP_RULE = ["INPUT", "-i", "lo", "-p", "udp", "--dport", "4433", "-j"];

function unblockUdp() {
    for (const target of ["DROP", "REJECT"]) {
        // Removes every copy a failed run may have left, until iptables finds none.
        for (;;) {
            try {
                execFileSync("iptables", ["-D", ...UDP_RULE, target], { stdio: "pipe" });
            } catch {
                break;
            }
        }
    }
}

test.beforeAll(unblockUdp);
test.afterEach(unblockUdp);

/**
 * Follows the module's request through the DevTools protocol: it leaves once the server gave a
 * ticket, and is cancelled if the pre-test fails. Counts the bytes it received.
 */
async function watchModule(page) {
    const session = await page.context().newCDPSession(page);
    await session.send("Network.enable");
    const module = { requests: 0, bytes: 0, finished: false, canceled: false };
    let requestId;
    session.on("Network.requestWillBeSent", (event) => {
        if (/\/assets\/zed_web_bg-[0-9a-f]+\.wasm$/.test(new URL(event.request.url).pathname)) {
            requestId = event.requestId;
            module.requests += 1;
        }
    });
    session.on("Network.dataReceived", (event) => {
        if (event.requestId === requestId) {
            module.bytes += event.encodedDataLength;
        }
    });
    session.on("Network.loadingFinished", (event) => {
        if (event.requestId === requestId) {
            module.finished = true;
            module.bytes = Math.max(module.bytes, event.encodedDataLength);
        }
    });
    session.on("Network.loadingFailed", (event) => {
        if (event.requestId === requestId) {
            module.canceled = event.canceled === true;
        }
    });
    return module;
}

test("reports the session and the round trip time, then starts Zed", async ({ page }) => {
    const module = await watchModule(page);
    const status = await submitToken(page);
    await expect(status).toHaveAttribute("data-state", /^(loading|started)$/);
    await expect(status).toContainText("Connected to /workspace/repo (Linux");
    await expect(status).toHaveAttribute("data-rtt-ms", /^\d+\.\d+$/);
    await expect(status).toHaveAttribute("data-datagrams", "available");

    await expect(status).toHaveAttribute("data-state", "started", { timeout: 90_000 });
    await expect(page.locator("canvas")).toHaveCount(1);
    await expect(page.locator("canvas")).toBeVisible();
    expect(module.requests).toBe(1);
    // The module downloads during the pre-test, from the moment the server gave a ticket.
    const { ticket, requested } = await page.evaluate(() => ({
        ticket: performance.getEntriesByName("zed:ticket")[0]?.startTime,
        requested: performance
            .getEntriesByType("resource")
            .find((entry) => /zed_web_bg-[0-9a-f]+\.wasm$/.test(entry.name))?.startTime,
    }));
    expect(requested).toBeGreaterThanOrEqual(ticket);
    await report(status);
});

test("measures on a stream in browsers without datagrams", async ({ page }) => {
    // As Safari on iOS 26.6, which has WebTransport but no datagrams.
    await page.addInitScript(() => {
        delete WebTransport.prototype.datagrams;
    });
    const status = await submitToken(page);
    await expect(status).toHaveAttribute("data-state", /^(loading|started)$/);
    await expect(status).toHaveAttribute("data-rtt-via", "stream");
    await expect(status).toHaveAttribute("data-datagrams", "unsupported");
    await expect(status).toContainText("on a stream");
    await report(status);
});

for (const target of [
    // A firewall that drops packets: Chromium gives up the handshake after about 4 s, before
    // the page's own 5 s timeout. Either way the session never reached the server.
    "DROP",
    // A closed port, as when Docker publishes TCP only: an ICMP error fails the session at once.
    "REJECT",
]) {
    test(`says that UDP is blocked when the firewall uses ${target}`, async ({ page }) => {
        const module = await watchModule(page);
        execFileSync("iptables", ["-I", ...UDP_RULE, target], { stdio: "pipe" });
        const status = await submitToken(page);
        await expect(status).toHaveAttribute("data-state", "failed", { timeout: 20_000 });
        await expect(status).toHaveAttribute("data-error", "udp-blocked");
        await expect(status).toContainText("UDP blocked");
        await expect(status).toContainText("UDP port 4433 is blocked");
        await expect(page.locator("canvas")).toHaveCount(0);
        // The ticket came over TCP, so the module started downloading; the failure cancels it,
        // unless it was already complete.
        expect(module.requests).toBe(1);
        await expect.poll(() => module.finished || module.canceled).toBe(true);
        console.log(
            `  module: ${module.bytes} bytes received, ` +
                `${module.canceled ? "cancelled" : "complete before the failure"}`,
        );
        await report(status);
    });
}
