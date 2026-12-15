// @ts-check
// The web client's editor (E17, in Zed's workspace since E18): a file opens from the panel in
// Zed's editor, colored once its grammar arrives; it edits with the default keymap, several
// cursors included; once the user trusts the workspace, rust-analyzer completes on the server;
// saving (`workspace::Save`) writes the file there.
//
// The canvas draws the editor: the page reflects what it shows in hidden lists (`#editor`,
// `#editor-lines`, `#editor-completions`, `#editor-diagnostics`, `#worktree-trust`), which these
// tests read. Chromium runs on Linux here: the keys are those of Zed's Linux keymap.
const { test, expect } = require("@playwright/test");
const { readFileSync, writeFileSync } = require("node:fs");
const { answerTrust, canvasGeometry, clickRow, panelRows, report, submitToken } = require("./helpers");

// The workspace's volume, which this container shares with ws-demo, as compose.yml mounts it.
const file = "/workspace/repo/src/main.rs";
const original = readFileSync(file, "utf8");

/** The data attributes of a reflected list, and those of its items. */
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

async function editor(page) {
    return (await reflected(page, "editor")) ?? {};
}

/** The text of the lines the editor shows. */
async function lines(page) {
    return ((await reflected(page, "editor-lines"))?.items ?? []).map((line) => line.text);
}

async function openMainRs(page) {
    // The client's errors and its own lines, which tell why a step doesn't come.
    page.on("console", (message) => {
        if (message.type() === "error" || /\[zed\]|zed_web|grammar/.test(message.text())) {
            console.log(`  [${message.type()}] ${message.text().slice(0, 300)}`);
        }
    });
    page.on("pageerror", (error) => console.log(`  [pageerror] ${error}`));
    const status = await submitToken(page);
    await expect(status).toHaveAttribute("data-connection", "connected", { timeout: 90_000 });
    await expect.poll(async () => (await panelRows(page))?.rows.length ?? 0).toBeGreaterThan(2);
    // Restricted for now: the completion test trusts the project from the status bar.
    await answerTrust(page, false);
    await clickRow(page, "src");
    await expect
        .poll(async () => (await panelRows(page))?.rows.some((row) => row.path === "src/main.rs"))
        .toBe(true);
    await clickRow(page, "src/main.rs");
    await expect
        .poll(async () => (await editor(page)).path, { timeout: 30_000 })
        .toBe("src/main.rs");
    await expect
        .poll(async () => (await editor(page)).highlighted, {
            timeout: 30_000,
            message: "the Rust grammar loaded and colored the file",
        })
        .toBe("true");
    // A click in Zed's project panel opens the file and leaves the focus in the panel: a click
    // in the editor gives it the keys.
    const opened = await editor(page);
    const canvas = await canvasGeometry(page, opened.viewportWidth);
    await page.mouse.click(
        canvas.left + (Number(opened.left) + Number(opened.width) / 2) * canvas.scale,
        canvas.top + (Number(opened.top) + Number(opened.height) / 2) * canvas.scale,
    );
    return status;
}

/** Clicks the middle of bounds that the page reflects as `left,top,width,height`. */
async function clickBounds(page, bounds, viewportWidth) {
    const [left, top, width, height] = bounds.split(",").map(Number);
    const canvas = await canvasGeometry(page, viewportWidth);
    await page.mouse.click(
        canvas.left + (left + width / 2) * canvas.scale,
        canvas.top + (top + height / 2) * canvas.scale,
    );
}

/** Undoes this test's edits: the buffer then has the text of the file again, unmodified. */
async function undoAll(page) {
    await page.keyboard.press("Escape");
    for (let undo = 0; undo < 30; undo++) {
        await page.keyboard.press("Control+z");
    }
}

test.afterEach(async ({ page }) => {
    // The project server outlives the page and keeps its buffers: the tests leave them
    // unmodified, and the file as it was, even when they fail midway. A later client couldn't
    // undo this page's edits.
    if ((await editor(page).catch(() => ({}))).dirty === "true") {
        await undoAll(page);
        await page.keyboard.press("Control+s");
        await expect.poll(async () => (await editor(page)).dirty).toBe("false");
    }
    // Only when it differs: a write of the same text gives the file a new time, after which the
    // next save of a later page finds a conflict and asks first (`workspace::Save`).
    if (readFileSync(file, "utf8") !== original) {
        writeFileSync(file, original);
    }
});

test("opens src/main.rs colored, and edits it with several cursors", async ({ page }) => {
    const status = await openMainRs(page);
    const opened = await editor(page);
    console.log(`  #editor ${JSON.stringify(opened)}`);
    expect(opened).toMatchObject({ dirty: "false", language: "Rust", selections: "1" });
    const shown = (await reflected(page, "editor-lines"))?.items ?? [];
    const signature = shown.find((line) => line.text?.startsWith("fn greeting"));
    expect(signature?.highlights?.split(","), "fn is a keyword").toContain("keyword");
    expect(signature?.highlights?.split(","), "greeting is a function").toContain("function");

    // Typing at the end of the file, accents included, as a dead key or an input method gives
    // them.
    await page.keyboard.press("Control+End");
    await page.keyboard.type("\n// typed in the browser");
    await page.keyboard.insertText(" — déjà vu");
    await expect.poll(() => lines(page)).toContain("// typed in the browser — déjà vu");
    await expect.poll(async () => (await editor(page)).dirty).toBe("true");
    // Past the editor's grouping of transactions, so that an undo only takes the next edit.
    await page.waitForTimeout(600);

    // Two cursors, on the first two lines.
    await page.keyboard.press("Control+Home");
    await page.keyboard.press("Shift+Alt+ArrowDown");
    await expect.poll(async () => (await editor(page)).selections).toBe("2");
    await page.keyboard.type("/*x*/");
    await expect
        .poll(async () => (await lines(page)).slice(0, 2).map((line) => line.startsWith("/*x*/")))
        .toEqual([true, true]);
    await page.keyboard.press("Control+z");
    await expect
        .poll(async () => (await lines(page)).slice(0, 2).some((line) => line.startsWith("/*x*/")))
        .toBe(false);
    expect(await lines(page)).toContain("// typed in the browser — déjà vu");

    await undoAll(page);
    await expect.poll(async () => (await editor(page)).dirty).toBe("false");
    await report(status);
});

test("completes with rust-analyzer once trusted, and saves on the server", async ({ page }) => {
    // rust-analyzer starts when the workspace is trusted, and loads the standard library first:
    // minutes on a project server that starts cold.
    test.setTimeout(600_000);
    const status = await openMainRs(page);

    // Restricted until the user trusts the workspace, from the status bar. The project server
    // keeps the trust for its life: a page that joins it after an earlier one trusted is trusted.
    const trust = await reflected(page, "worktree-trust");
    if (trust?.state === "restricted") {
        expect(trust.asking).toBe("false");
        await clickBounds(page, trust.button, trust.viewportWidth);
        // The workspace's trust dialog, which its confirm key accepts.
        await expect
            .poll(async () => (await reflected(page, "worktree-trust"))?.asking)
            .toBe("true");
        await page.keyboard.press("Enter");
    } else {
        console.log("  already trusted by the project server");
    }
    await expect
        .poll(async () => (await reflected(page, "worktree-trust"))?.state)
        .toBe("trusted");

    // In main: `let text = greeting("e2e");`, then `text.le`, which rust-analyzer completes.
    const mainLine = (await lines(page)).findIndex((line) => line.startsWith("fn main"));
    expect(mainLine).toBeGreaterThanOrEqual(0);
    await page.keyboard.press("Control+Home");
    for (let row = 0; row < mainLine; row++) {
        await page.keyboard.press("ArrowDown");
    }
    await page.keyboard.press("End");
    await page.keyboard.type('\nlet text = greeting("e2e");\ntext.le');
    const started = Date.now();
    let labels = [];
    await expect
        .poll(
            async () => {
                labels = ((await reflected(page, "editor-completions"))?.items ?? []).map(
                    (entry) => entry.label,
                );
                if (!labels.some((label) => label.startsWith("len()"))) {
                    // Asks again, as the user would, while rust-analyzer loads.
                    await page.keyboard.press("Control+Space");
                    return false;
                }
                return true;
            },
            { timeout: 540_000, intervals: [2_000], message: "rust-analyzer completes text.le" },
        )
        .toBe(true);
    console.log(`  completions after ${Date.now() - started} ms: ${JSON.stringify(labels.slice(0, 5))}`);
    for (let step = 0; step < labels.findIndex((label) => label.startsWith("len()")); step++) {
        await page.keyboard.press("ArrowDown");
    }
    await page.keyboard.press("Enter");
    await expect.poll(() => lines(page)).toContain("    text.len()");
    await page.keyboard.type(";");

    // Saving writes the file on the server, whose volume this container shares.
    await page.keyboard.press("Control+s");
    await expect
        .poll(async () => (await editor(page)).dirty)
        .toBe("false")
        .catch(async (error) => {
            const panes = await reflected(page, "workspace-panes");
            console.log(`  the save left the buffer modified; a question is open: ${panes?.prompt}`);
            throw error;
        });
    await expect
        .poll(() => readFileSync(file, "utf8"))
        .toContain('    let text = greeting("e2e");\n    text.len();\n');
    const diagnostics = (await reflected(page, "editor-diagnostics"))?.items ?? [];
    console.log(`  diagnostics ${JSON.stringify(diagnostics)}`);

    // Back to the original text, saved, so that the server's buffer matches the file again.
    await undoAll(page);
    await page.keyboard.press("Control+s");
    await expect.poll(() => readFileSync(file, "utf8")).toBe(original);
    await expect.poll(async () => (await editor(page)).dirty).toBe("false");
    await report(status);
});
