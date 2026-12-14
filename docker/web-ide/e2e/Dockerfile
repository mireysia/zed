# syntax=docker/dockerfile:1.7

# Playwright and its headless Chromium. The browsers of the image match one version of the
# library: keep this tag and @playwright/test in package.json at the same version.
FROM mcr.microsoft.com/playwright:v1.63.0-noble
# The UDP scenarios block port 4433 in the network namespace shared with ws-demo. socat relays
# the page of e2e-perf to ws-perf (perf/run.sh).
RUN apt-get update \
    && apt-get install -y --no-install-recommends iptables socat \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /e2e
COPY package.json package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY playwright.config.js playwright.perf.config.js ./
COPY tests ./tests
COPY perf ./perf
ENTRYPOINT ["npx", "playwright", "test"]
