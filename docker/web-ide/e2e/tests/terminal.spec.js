// @ts-check
// The web client's terminal (E18): Zed's terminal panel, whose terminals run on the server, in
// its process server. A command's output shows, `cargo build` builds the demo project, Ctrl-C
// stops `yes` within a second, and the browser's policies hold: a program copies into the
// clipboard (OSC 52) only from the focused terminal, and a link to `file://` (OSC 8) doesn't open.
//
// The page reflects what the terminal shows (`#terminal`: the lines of its screen, its geometry,
// what a policy last decided), and marks `zed:terminal-watch` once it shows the text set in
// `data-zed-terminal-watch`. Chromium runs on Linux here: the keys are those of Zed's Linux keymap.
const { test, expect } = require("@playwright/test");
const { answerTrust, canvasGeometry, panelRows, report, submitToken } = require("./helpers");

async function terminal(page) {
    return page.evaluate(() => {
        const list = document.getElementById("terminal");
        if (!list) {
            return null;
        }
        return {
            ...list.dataset,
            lines: [...list.children].map((item) => /** @type {HTMLElement} */ (item).dataset.text ?? ""),
        };
    });
}

async function watchMarks(page) {
    return page.evaluate(() => performance.getEntriesByName("zed:terminal-watch").map((mark) => mark.startTime));
}

/** Types a command and runs it; resolves once `shown` is on the terminal's screen. */
async function run(page, command, shown, timeout = 30_000) {
    await page.keyboard.type(command);
    const before = (await watchMarks(page)).length;
    await page.evaluate((text) => document.documentElement.setAttribute("data-zed-terminal-watch", text), shown);
    await page.keyboard.press("Enter");
    await expect
        .poll(async () => (await watchMarks(page)).length, { timeout, message: `"${shown}" shown` })
        .toBeGreaterThan(before);
}

async function openTerminal(page) {
    page.on("pageerror", (error) => console.log(`  [pageerror] ${error}`));
    const status = await submitToken(page);
    await expect(status).toHaveAttribute("data-connection", "connected", { timeout: 90_000 });
    await expect.poll(async () => (await panelRows(page))?.rows.length ?? 0).toBeGreaterThan(2);
    await answerTrust(page, false);
    await page.keyboard.press("Control+Backquote");
    await expect.poll(async () => (await terminal(page))?.open, { timeout: 30_000 }).toBe("true");
    // The shell is ready once it echoes.
    await run(page, "echo ready-$((40+2))", "ready-42");
    return status;
}

test("runs commands on the server and stops yes with Ctrl-C", async ({ page }) => {
    test.setTimeout(300_000);
    const status = await openTerminal(page);

    await run(page, "echo hello-from-the-$((1+1))nd-terminal", "hello-from-the-2nd-terminal");
    // The page reflects the terminal a little after the mark (50 ms): poll the reflection.
    await expect
        .poll(async () => (await terminal(page))?.lines.some((line) => line.includes("hello-from-the-2nd-terminal")))
        .toBe(true);
    const shown = await terminal(page);
    console.log(`  #terminal ${JSON.stringify({ ...shown, lines: shown?.lines.filter(Boolean).slice(-4) })}`);
    // The reflection holds what the terminal draws: its screen, not its history.
    const screenLines = Number(await page.locator("#terminal").getAttribute("data-lines"));
    expect(screenLines).toBeGreaterThan(0);
    expect(shown?.lines.length).toBeLessThanOrEqual(screenLines);

    // The demo project builds, in the workspace.
    // The watched text must not be in the command, which the terminal shows as it is typed.
    await run(page, "cargo build 2>&1 | tail -2; echo build-ex''it-${PIPESTATUS[0]}", "build-exit-", 240_000);
    await expect
        .poll(async () => (await terminal(page))?.lines.some((line) => line.includes("build-exit-0")))
        .toBe(true);

    // Ctrl-C under yes: the next command runs within a second.
    await page.keyboard.type("yes");
    await page.keyboard.press("Enter");
    await page.waitForTimeout(1500);
    const before = (await watchMarks(page)).length;
    await page.keyboard.press("Control+c");
    const interrupted = await page.evaluate(() => performance.now());
    await page.keyboard.type("echo after-$((40+2))");
    await page.evaluate(() => document.documentElement.setAttribute("data-zed-terminal-watch", "after-42"));
    await page.keyboard.press("Enter");
    await expect.poll(async () => (await watchMarks(page)).length, { timeout: 10_000 }).toBeGreaterThan(before);
    const elapsed = (await watchMarks(page)).at(-1) - interrupted;
    console.log(`  Ctrl-C under yes, then the next command's output: ${elapsed.toFixed(0)} ms`);
    expect(elapsed).toBeLessThan(1000);
    await report(status);
});

test("copies only from the focused terminal, and opens no file link", async ({ page }) => {
    await openTerminal(page);

    // OSC 52 from the focused terminal: copied, without the final line break ("hello").
    await run(page, "printf '\\e]52;c;aGVsbG8K\\a'; echo copied-$((1+1))", "copied-2");
    await expect.poll(async () => (await terminal(page))?.notice).toBe("ClipboardCopied(5)");

    // The same while the focus is in the file finder: refused.
    await page.keyboard.type("sleep 1; printf '\\e]52;c;aGVsbG8K\\a'");
    await page.keyboard.press("Enter");
    await page.keyboard.press("Control+p");
    await expect
        .poll(async () => (await terminal(page))?.notice, { timeout: 10_000 })
        .toBe("ClipboardRefused(NotFocused)");
    await page.keyboard.press("Escape");

    // A link to file:// (OSC 8), clicked with the key that opens links: refused.
    await run(page, "clear; printf '\\e]8;;file:///etc/passwd\\e\\\\passwd-\\x6cink\\e]8;;\\e\\\\\\n'", "passwd-link");
    const linkRow = async () => (await terminal(page))?.lines.findIndex((line) => line.startsWith("passwd-link")) ?? -1;
    await expect.poll(linkRow).toBeGreaterThanOrEqual(0);
    const shown = await terminal(page);
    const row = await linkRow();
    const rows = await panelRows(page);
    const canvas = await canvasGeometry(page, rows?.viewportWidth);
    const x = canvas.left + (Number(shown?.left) + Number(shown?.cellWidth) * 3) * canvas.scale;
    const y = canvas.top + (Number(shown?.top) + Number(shown?.lineHeight) * (row + 0.5)) * canvas.scale;
    // Zed finds the hovered link in the background: hover it with the key, then click.
    await page.mouse.move(x - 10, y);
    await page.keyboard.down("Control");
    await page.mouse.move(x, y);
    await page.waitForTimeout(500);
    await page.mouse.down();
    await page.mouse.up();
    await page.keyboard.up("Control");
    await expect
        .poll(async () => (await terminal(page))?.notice, { timeout: 10_000 })
        .toBe('LinkRefused("file:///etc/passwd")');
    expect(page.context().pages().map((opened) => opened.url())).toHaveLength(1);
});
