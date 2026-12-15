// @ts-check
// Zed's workspace in the web client (E18): it starts on the server's project, files open in tabs
// of a pane, `workspace::Save` writes the file on the server, and closing a tab with unsaved
// changes asks first. The page reflects the panes, their tabs and whether a question is open
// (`#workspace-panes`), which these tests read. Chromium runs on Linux here: the keys are those
// of Zed's Linux keymap.
const { test, expect } = require("@playwright/test");
const { readFileSync, rmSync, writeFileSync } = require("node:fs");
const { answerTrust, panelRows, report, submitToken } = require("./helpers");

// The workspace's volume, which this container shares with ws-demo, as compose.yml mounts it.
const cargoToml = "/workspace/repo/Cargo.toml";
const original = readFileSync(cargoToml, "utf8");

async function reflected(page, id) {
    return page.evaluate((id) => {
        const list = document.getElementById(id);
        if (!list) {
            return null;
        }
        return {
            ...list.dataset,
            items: [...list.children].map((item) => ({ .../** @type {HTMLElement} */ (item).dataset })),
        };
    }, id);
}

async function tabs(page) {
    return (await reflected(page, "workspace-panes"))?.items ?? [];
}

async function openWithFinder(page, path) {
    await page.keyboard.press("Control+p");
    // The finder opens asynchronously: keys typed before it has the focus would go elsewhere.
    await expect
        .poll(async () => (await reflected(page, "file-search-results"))?.open)
        .toBe("true");
    await page.keyboard.type(path);
    await expect
        .poll(async () => (await reflected(page, "file-search-results"))?.items[0]?.path, {
            timeout: 30_000,
        })
        .toBe(path);
    await page.keyboard.press("Enter");
    await expect
        .poll(async () => (await tabs(page)).find((tab) => tab.active === "true")?.path, {
            timeout: 30_000,
        })
        .toBe(path);
}

test.afterEach(async ({ page }) => {
    // The project server outlives the page and keeps its buffers: leave Cargo.toml unmodified,
    // on the server and on disk.
    const dirty = (await tabs(page).catch(() => [])).some(
        (tab) => tab.path === "Cargo.toml" && tab.dirty === "true",
    );
    if (dirty) {
        await page.keyboard.press("Escape");
        for (let undo = 0; undo < 10; undo++) {
            await page.keyboard.press("Control+z");
        }
        await page.keyboard.press("Control+s");
    }
    // Only when it differs: a write of the same text gives the file a new time, after which the
    // next save finds a conflict and asks first.
    if (readFileSync(cargoToml, "utf8") !== original) {
        writeFileSync(cargoToml, original);
    }
});

async function startWorkspace(page) {
    page.on("pageerror", (error) => console.log(`  [pageerror] ${error}`));
    const status = await submitToken(page);
    await expect(status).toHaveAttribute("data-connection", "connected", { timeout: 90_000 });
    await expect
        .poll(() => page.evaluate(() => performance.getEntriesByName("zed:workspace-ready").length))
        .toBe(1);
    await expect.poll(async () => (await panelRows(page))?.rows.length ?? 0).toBeGreaterThan(2);
    await answerTrust(page, false);
    return status;
}

/**
 * Opens a new file of the workspace and changes it, then asks to close its tab: resolves once the
 * workspace's question is open. The question stays open in the project server's buffer, which
 * outlives the page: the file is the test's own, deleted afterwards.
 */
async function askToCloseModified(page, name) {
    const path = `/workspace/repo/${name}`;
    writeFileSync(path, "scratch\n");
    await expect.poll(async () => (await panelRows(page))?.rows.some((row) => row.path === name)).toBe(true);
    await openWithFinder(page, name);
    await page.keyboard.press("Control+End");
    await page.keyboard.type("typed in the browser\n");
    await expect.poll(async () => (await tabs(page)).find((tab) => tab.path === name)?.dirty).toBe("true");
    await page.keyboard.press("Control+w");
    await expect
        .poll(async () => (await reflected(page, "workspace-panes"))?.prompt, {
            message: "a question before closing a modified tab",
        })
        .toBe("true");
    return path;
}

test("opens files in tabs, saves, and closes a saved tab without asking", async ({ page }) => {
    const status = await startWorkspace(page);
    const started = await page.evaluate(() =>
        Object.fromEntries(
            performance
                .getEntriesByType("mark")
                .filter((mark) => /zed:(connected|workspace-ready)/.test(mark.name))
                .map((mark) => [mark.name, Math.round(mark.startTime)]),
        ),
    );
    console.log(`  startup ${JSON.stringify(started)}`);

    // Two files, two tabs of the same pane; the second is active.
    await openWithFinder(page, "src/main.rs");
    await openWithFinder(page, "Cargo.toml");
    const shown = await tabs(page);
    console.log(`  tabs ${JSON.stringify(shown.map((tab) => [tab.path, tab.active, tab.dirty]))}`);
    expect(shown.map((tab) => tab.path)).toEqual(["src/main.rs", "Cargo.toml"]);
    expect((await reflected(page, "workspace-panes"))?.panes).toBe("1");

    // A change at the end of Cargo.toml: its tab has unsaved changes.
    await page.keyboard.press("Control+End");
    await page.keyboard.type("\n# typed in the browser\n");
    await expect
        .poll(async () => (await tabs(page)).find((tab) => tab.path === "Cargo.toml")?.dirty)
        .toBe("true");

    // `workspace::Save` writes it on the server, whose volume this container shares.
    await page.keyboard.press("Control+s");
    await expect
        .poll(async () => (await tabs(page)).find((tab) => tab.path === "Cargo.toml")?.dirty)
        .toBe("false");
    await expect.poll(() => readFileSync(cargoToml, "utf8")).toContain("# typed in the browser");

    // Saved, it closes without a question; the other tab stays.
    await page.keyboard.press("Control+w");
    await expect.poll(async () => (await tabs(page)).map((tab) => tab.path)).toEqual(["src/main.rs"]);
    expect((await reflected(page, "workspace-panes"))?.prompt).toBe("false");

    // The server's buffer back to the file's text.
    writeFileSync(cargoToml, original);
    await report(status);
});

test("asks before closing a modified tab", async ({ page }) => {
    await startWorkspace(page);
    const path = await askToCloseModified(page, `close-asks-${Date.now()}.txt`);
    expect((await tabs(page)).find((tab) => tab.active === "true")).toMatchObject({ dirty: "true" });
    rmSync(path);
});

test("answers the question with the keyboard", async ({ page }) => {
    // Zed's dialogs don't get the keyboard in the web client: GPUI paints the dialog after the
    // window's other elements without a place in the tree that keys follow, so Escape and Enter
    // go to the workspace (to the right dock while it is open); a click answers. Remove this line
    // once they do.
    test.fail();
    await startWorkspace(page);
    const path = await askToCloseModified(page, `close-escape-${Date.now()}.txt`);
    try {
        await page.keyboard.press("Escape");
        await expect
            .poll(async () => (await reflected(page, "workspace-panes"))?.prompt, { timeout: 5_000 })
            .toBe("false");
        expect((await tabs(page)).find((tab) => tab.active === "true")).toMatchObject({ dirty: "true" });
    } finally {
        rmSync(path);
    }
});
