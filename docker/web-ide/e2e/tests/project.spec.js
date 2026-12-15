// @ts-check
// The web client's project (E16, Zed's workspace since E18): Zed's project panel shows the tree
// of the workspace, which the client replicates and keeps up to date, and Zed's file finder finds
// its files. The canvas draws them; the page reflects the rows the panel draws, where they are,
// and the finder's matches, in hidden lists that these tests read. They click the canvas where
// the reflection says a row is.
const { test, expect } = require("@playwright/test");
const { existsSync, rmSync, writeFileSync, statSync } = require("node:fs");
const { answerTrust, clickRow, panelRows, report, submitToken } = require("./helpers");

// The workspace's volume, which this container shares with ws-demo, as compose.yml mounts it.
const workspace = "/workspace/repo";
const newFile = `${workspace}/nouveau.rs`;

async function expectRow(page, path, shown = true) {
    await expect
        .poll(
            async () => (await panelRows(page))?.rows.some((row) => row.path === path) ?? false,
            { timeout: 30_000, message: `${path} ${shown ? "shown" : "gone"} in the panel` },
        )
        .toBe(shown);
}

async function entries(page) {
    return Number(await page.locator("#status").getAttribute("data-entries"));
}

test.afterEach(() => {
    rmSync(newFile, { force: true });
});

test("shows the tree of the workspace and follows its changes", async ({ page }) => {
    const status = await submitToken(page);
    await expect(status).toHaveAttribute("data-connection", "connected", { timeout: 90_000 });
    await answerTrust(page, false);

    // The root unfolded, then its directories before its files.
    await expect.poll(async () => (await panelRows(page))?.rows.length ?? 0).toBeGreaterThan(2);
    const panel = await panelRows(page);
    console.log(`  rows ${JSON.stringify(panel.rows.map((row) => row.path))}`);
    expect(panel.rows[0]).toMatchObject({ path: "", dir: "true", expanded: "true" });
    const kinds = panel.rows.slice(1).map((row) => row.dir);
    expect(kinds.indexOf("false"), "directories first").toBeGreaterThan(kinds.lastIndexOf("true"));
    expect(panel.rows.find((row) => row.path === "src")).toMatchObject({ dir: "true", expanded: "false" });
    expect(panel.rows.some((row) => row.path === "Cargo.toml" && row.dir === "false")).toBe(true);

    await clickRow(page, "src");
    await expectRow(page, "src/main.rs");

    // This container writes to the workspace's volume as root; the project server, which runs as
    // dev, must see the file, through inotify on the same volume.
    const before = await entries(page);
    writeFileSync(newFile, "fn nouveau() {}\n");
    expect(statSync(newFile).mode & 0o004, "the file is readable by dev").toBeTruthy();
    await expectRow(page, "nouveau.rs");
    await expect(status).toHaveAttribute("data-entries", String(before + 1));

    rmSync(newFile);
    expect(existsSync(newFile)).toBe(false);
    await expectRow(page, "nouveau.rs", false);
    await expect(status).toHaveAttribute("data-entries", String(before));
    await report(status);
});

test("finds src/main.rs first when typing main", async ({ page }) => {
    const status = await submitToken(page);
    await expect(status).toHaveAttribute("data-connection", "connected", { timeout: 90_000 });
    await answerTrust(page, false);
    await expect.poll(async () => (await panelRows(page))?.rows.length ?? 0).toBeGreaterThan(2);
    // Zed's file finder, with the key of the Linux keymap.
    await page.keyboard.press("Control+p");
    const results = page.locator("#file-search-results");
    // The finder opens asynchronously: keys typed before it has the focus would go elsewhere.
    await expect(results).toHaveAttribute("data-open", "true");
    await page.keyboard.type("main");
    await expect(results).toHaveAttribute("data-query", "main", { timeout: 30_000 });
    await expect(results.locator("li").first()).toHaveAttribute("data-path", "src/main.rs");
    console.log(
        `  results ${JSON.stringify(await results.locator("li").evaluateAll((items) => items.map((item) => /** @type {HTMLElement} */ (item).dataset.path)))}`,
    );
    await page.keyboard.press("Escape");
    await expect(results).toHaveAttribute("data-open", "false");
});
