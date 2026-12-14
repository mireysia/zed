#!/bin/sh
# Entry point of e2e-perf. The page loads from http://127.0.0.1:4434, which relays to ws-perf over
# the network of ws-perf, so that netem-perf shapes what it downloads. From loopback rather than
# http://ws-perf:4434: a page on loopback is a secure context, where WebTransport works, and
# Chromium only asks for brotli from secure origins, so it would otherwise download the module
# uncompressed (14 MB instead of 3.6). The server allows that origin.
set -eu

socat TCP4-LISTEN:4434,bind=127.0.0.1,fork,reuseaddr TCP:ws-perf:4434 &
# A child per client address: each QUIC connection of the browser comes from a port of its own.
socat UDP4-LISTEN:4434,bind=127.0.0.1,fork,reuseaddr UDP:ws-perf:4434 &

exec npx playwright test --config playwright.perf.config.js "$@"
