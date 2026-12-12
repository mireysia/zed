// @ts-check
// The WebTransport pre-test of the web client (E14): the page reports the session and the round
// trip time before loading Zed, and says that UDP is blocked when it is, without loading Zed.
const { test, expect } = require("@playwright/test");
const { execFileSync } = require("node:child_process");
const { readFileSync } = require("node:fs");

// Only ever typed into the page's password field: never printed.
const token = readFileSync("/run/secrets/zed-token", "utf8").trim();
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

/** Records the requests for the module and its glue, which must wait for the pre-test. */
function watchModuleRequests(page) {
    const requests = [];
    page.on("request", (request) => {
        const path = new URL(request.url()).pathname;
        if (/\/assets\/zed_web(_bg)?-/.test(path)) {
            requests.push(path);
        }
    });
    return requests;
}

async function submitToken(page) {
    await page.goto("/?backend=webgl");
    const status = page.locator("#status");
    await expect(status).toHaveAttribute("data-state", "token");
    await page.locator("#token").fill(token);
    await page.locator("#token-form button").click();
    return status;
}

async function report(status) {
    const dataset = await status.evaluate((element) => ({ ...element.dataset }));
    console.log(`  #status ${JSON.stringify(dataset)}`);
    console.log(`  ${(await status.textContent())?.replaceAll("\n", "\n  ")}`);
}

test("reports the session and the round trip time, then starts Zed", async ({ page }) => {
    const moduleRequests = watchModuleRequests(page);
    const status = await submitToken(page);
    await expect(status).toHaveAttribute("data-state", /^(loading|started)$/);
    await expect(status).toContainText("Connected to /workspace/repo (Linux");
    await expect(status).toHaveAttribute("data-rtt-ms", /^\d+\.\d+$/);
    await expect(status).toHaveAttribute("data-datagrams", "available");

    await expect(status).toHaveAttribute("data-state", "started", { timeout: 90_000 });
    await expect(page.locator("canvas")).toHaveCount(1);
    await expect(page.locator("canvas")).toBeVisible();
    expect(moduleRequests.length).toBeGreaterThan(0);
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
        const moduleRequests = watchModuleRequests(page);
        execFileSync("iptables", ["-I", ...UDP_RULE, target], { stdio: "pipe" });
        const status = await submitToken(page);
        await expect(status).toHaveAttribute("data-state", "failed", { timeout: 20_000 });
        await expect(status).toHaveAttribute("data-error", "udp-blocked");
        await expect(status).toContainText("UDP blocked");
        await expect(status).toContainText("UDP port 4433 is blocked");
        await expect(page.locator("canvas")).toHaveCount(0);
        expect(moduleRequests).toEqual([]);
        await report(status);
    });
}
