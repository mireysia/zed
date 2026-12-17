// @ts-check
// The web client's session with the server (E15): once started, the client opens a project
// session, adds the workspace as a worktree and counts its entries. The canvas draws the result,
// and the page mirrors it in the data attributes of #status.
const { test, expect } = require("@playwright/test");
const { report, submitToken } = require("./helpers");

// The entries of the workspace's worktree as `wt-client handshake` counted them, on the same
// server, just before: ./dev.sh e2e passes it.
const expectedEntries = process.env.ZED_WEB_E2E_ENTRIES ?? "";

test("connects to the workspace and counts the entries of its worktree", async ({ page }) => {
    expect(expectedEntries, "ZED_WEB_E2E_ENTRIES, which ./dev.sh e2e sets").toMatch(/^\d+$/);
    const connected = page.waitForEvent("console", {
        predicate: (message) => message.text().startsWith("[zed] connected — worktree repo,"),
        timeout: 90_000,
    });
    const status = await submitToken(page);
    await expect(status).toHaveAttribute("data-connection", "connected", { timeout: 90_000 });
    await expect(status).toHaveAttribute("data-worktree", "repo");
    await expect(status).toHaveAttribute("data-entries", expectedEntries);
    await expect(status).not.toHaveAttribute("data-connection-error");
    await expect(status).toHaveAttribute("data-connected-ms", /^\d+$/);
    console.log(`  ${(await connected).text()}`);
    await report(status);
});

// GPUI's dispatcher starts a web worker per logical core, unless the application caps them: the
// multithreaded client caps them at two (crates/zed_web/src/zed_web.rs), whatever the cores of
// the machine. The single-threaded client starts none.
test("runs background tasks on two web workers at most", async ({ page }) => {
    const status = await submitToken(page);
    await expect(status).toHaveAttribute("data-connection", "connected", { timeout: 90_000 });
    // Once a background task ran: on a worker, when the client has them.
    await page.waitForFunction(
        () => performance.getEntriesByName("zed:background-ready").length > 0,
        null,
        { timeout: 30_000 },
    );
    const cores = await page.evaluate(() => navigator.hardwareConcurrency);
    const workers = page.workers().length;
    console.log(`  ${workers} web workers, ${cores} logical cores`);
    expect(workers).toBeLessThanOrEqual(2);
});

test("a tab taken over by another stops instead of taking the server back", async ({
    context,
}) => {
    const first = await context.newPage();
    const firstStatus = await submitToken(first);
    await expect(firstStatus).toHaveAttribute("data-connection", "connected", {
        timeout: 90_000,
    });

    // Every tab has a session of its own, and the server serves one session at a time.
    const second = await context.newPage();
    const secondStatus = await submitToken(second);
    await expect(secondStatus).toHaveAttribute("data-connection", "connected", {
        timeout: 90_000,
    });
    await expect(firstStatus).toHaveAttribute("data-connection", "failed");
    await expect(firstStatus).toHaveAttribute("data-connection-error", "disconnected");
    await expect(firstStatus).toHaveAttribute(
        "data-connection-message",
        /another client took over the server/,
    );

    // Reconnecting would take the server back, and the second tab would do the same in turn.
    await first.waitForTimeout(5_000);
    await expect(secondStatus).toHaveAttribute("data-connection", "connected");
    await expect(secondStatus).not.toHaveAttribute("data-connection-error");
    await report(firstStatus);
    await report(secondStatus);
});
