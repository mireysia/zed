// @ts-check
const { defineConfig } = require("@playwright/test");

module.exports = defineConfig({
    testDir: "tests",
    // The UDP scenarios change the firewall of the network namespace that every test shares with
    // ws-demo: one test at a time.
    workers: 1,
    reporter: "list",
    timeout: 120_000,
    use: {
        browserName: "chromium",
        // The container shares the network namespace of ws-demo, so the page loads from loopback:
        // a secure context, where WebTransport works, unlike http://ws-demo:4433. 127.0.0.1
        // rather than localhost, which Chromium may send QUIC to ::1 for, where the server,
        // bound to 0.0.0.0, does not listen. The server allows both origins.
        baseURL: process.env.ZED_WEB_E2E_URL ?? "http://127.0.0.1:4433",
        // These would record the token typed in the page.
        trace: "off",
        screenshot: "off",
        video: "off",
        // No GPU in the container: the tests ask GPUI for WebGL2, which SwiftShader renders.
        launchOptions: {
            args: ["--use-angle=swiftshader", "--enable-unsafe-swiftshader"],
        },
    },
});
