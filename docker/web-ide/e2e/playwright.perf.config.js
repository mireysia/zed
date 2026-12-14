// @ts-check
// The startup measures of the web client (`./dev.sh perf web`), run by the e2e-perf service in the
// network of ws-perf, whose sending netem-perf shapes. Apart from the browser tests: one pass
// after the other, each with a browser profile of its own.
const { defineConfig } = require("@playwright/test");

module.exports = defineConfig({
    testDir: "perf",
    testMatch: "*.perf.js",
    workers: 1,
    reporter: "list",
    use: {
        // These would record the token typed in the page.
        trace: "off",
        screenshot: "off",
        video: "off",
    },
});
