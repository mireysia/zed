// @ts-check
// What the tests of the web client share: the page, its access token and its report.
const { expect } = require("@playwright/test");
const { readFileSync } = require("node:fs");

// Only ever typed into the page's password field: never printed.
const token = readFileSync("/run/secrets/zed-token", "utf8").trim();

/** Opens the page and types the access token, which starts the pre-test. */
async function submitToken(page) {
    await page.goto("/?backend=webgl");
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

module.exports = { canvasGeometry, clickRow, panelRows, report, submitToken };
