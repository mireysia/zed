// @ts-check
// What the tests of the web client share: the page, its access token and its report.
const { expect } = require("@playwright/test");
const { readFileSync } = require("node:fs");

// Only ever typed into the page's password field: never printed.
const token = readFileSync("/run/secrets/zed-token", "utf8").trim();

/**
 * Opens the page and types the access token, which starts the pre-test. The page reflects what
 * the canvas draws, for these tests, only when its address asks for it (`reflect=1`).
 */
async function submitToken(page) {
    await page.goto("/?backend=webgl&reflect=1");
    const status = page.locator("#status");
    await expect(status).toHaveAttribute("data-state", "token");
    await page.locator("#token").fill(token);
    await page.locator("#token-form button").click();
    return status;
}

/** Prints what the page reports in `#status`. */
async function report(status) {
    const dataset = await status.evaluate((element) => ({ ...element.dataset }));
    console.log(`  #status ${JSON.stringify(dataset)}`);
    console.log(`  ${(await status.textContent())?.replaceAll("\n", "\n  ")}`);
}

/** The rows the panel draws, with the list's geometry, in GPUI's logical pixels. */
async function panelRows(page) {
    return page.evaluate(() => {
        const list = document.getElementById("project-panel-rows");
        if (!list) {
            return null;
        }
        return {
            ...list.dataset,
            rows: [...list.children].map((row) => ({ ...(/** @type {HTMLElement} */ (row)).dataset })),
        };
    });
}

/** Scales GPUI's logical pixels to the page's, from the canvas's size. */
async function canvasGeometry(page, viewportWidth) {
    const rect = await page.locator("canvas").boundingBox();
    if (!rect) {
        throw new Error("no canvas");
    }
    return { left: rect.x, top: rect.y, scale: rect.width / Number(viewportWidth) };
}

async function clickRow(page, path) {
    const panel = await panelRows(page);
    const row = panel?.rows.find((candidate) => candidate.path === path);
    expect(row, `a row for ${path}`).toBeTruthy();
    const canvas = await canvasGeometry(page, panel.viewportWidth);
    await page.mouse.click(
        canvas.left + (Number(panel.left) + 40) * canvas.scale,
        canvas.top + (Number(row.top) + Number(panel.rowHeight) / 2) * canvas.scale,
    );
}

/**
 * Answers the question that the workspace asks once it opens a restricted project, as desktop
 * does: `trust` trusts the project (its confirm key), otherwise it stays restricted (the key of
 * `workspace::ToggleWorktreeSecurity` in the Linux keymap). The question takes the keys until it
 * is answered. A project server keeps the trust for its life: once a page trusted the project,
 * the next ones aren't asked.
 */
async function answerTrust(page, trust) {
    const trustState = () =>
        page.evaluate(() => ({ .../** @type {HTMLElement} */ (document.getElementById("worktree-trust"))?.dataset }));
    await expect
        .poll(
            async () => {
                const state = await trustState();
                return state.asking === "true" || state.state === "trusted";
            },
            { timeout: 30_000, message: "the workspace asks whether to trust the project, or trusts it" },
        )
        .toBe(true);
    if ((await trustState()).asking === "true") {
        await page.keyboard.press(trust ? "Enter" : "Control+Alt+Shift+S");
        await expect.poll(async () => (await trustState()).asking).toBe("false");
    }
}

module.exports = { answerTrust, canvasGeometry, clickRow, panelRows, report, submitToken };
