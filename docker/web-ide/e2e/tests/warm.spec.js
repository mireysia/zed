// @ts-check
// The warm project server (P1): the workspace has one project server, which outlives its
// clients. A reloaded page, or another browser, joins it, its language servers still running,
// instead of starting another one.
const { test, expect } = require("@playwright/test");
const { report, submitToken } = require("./helpers");

// The entries of the workspace's worktree as `wt-client handshake` counted them: ./dev.sh e2e
// passes it.
const expectedEntries = process.env.ZED_WEB_E2E_ENTRIES ?? "";

/** The project server, as the readiness route of `serve` reports it. The tests share the
 * network of ws-demo, whose health port is internal. */
async function projectServer() {
    const response = await fetch("http://127.0.0.1:8080/readyz");
    return (await response.json()).project_server;
}

/** Connects the page, and returns its status and the id of the worktree that it added. */
async function connect(page) {
    const added = page.waitForEvent("console", {
        predicate: (message) => /worktree \d+ added/.test(message.text()),
        timeout: 90_000,
    });
    const status = await submitToken(page);
    await expect(status).toHaveAttribute("data-connection", "connected", { timeout: 90_000 });
    await expect(status).toHaveAttribute("data-worktree", "repo");
    await expect(status).toHaveAttribute("data-entries", expectedEntries);
    const worktreeId = (await added).text().match(/worktree (\d+) added/)?.[1];
    return { status, worktreeId };
}

test("a reloaded page joins the same project server and worktree", async ({ page }) => {
    expect(expectedEntries, "ZED_WEB_E2E_ENTRIES, which ./dev.sh e2e sets").toMatch(/^\d+$/);
    const first = await connect(page);
    const before = await projectServer();
    expect(before.running).toBe(true);

    await page.reload();
    const second = await connect(page);
    const after = await projectServer();
    expect(after.pid, "the same project server").toBe(before.pid);
    expect(after.generation).toBe(before.generation);
    expect(second.worktreeId, "the worktree of the workspace, not a second one").toBe(
        first.worktreeId,
    );
    console.log(`  project server ${after.pid}, worktree ${second.worktreeId}`);
    await report(second.status);
});

test("another browser joins the same project server", async ({ browser }) => {
    // Contexts share nothing, `localStorage` included: two browsers, as far as the server knows.
    const firstContext = await browser.newContext();
    const secondContext = await browser.newContext();
    try {
        const first = await connect(await firstContext.newPage());
        const before = await projectServer();

        const second = await connect(await secondContext.newPage());
        const after = await projectServer();
        expect(after.pid, "the same project server").toBe(before.pid);
        expect(second.worktreeId).toBe(first.worktreeId);
        // One session at a time: the second browser took it over.
        await expect(first.status).toHaveAttribute("data-connection", "failed");
        await expect(first.status).toHaveAttribute(
            "data-connection-message",
            /another client took over the server/,
        );
        await report(second.status);
    } finally {
        await firstContext.close();
        await secondContext.close();
    }
});
