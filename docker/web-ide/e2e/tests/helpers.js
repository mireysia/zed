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

module.exports = { report, submitToken };
