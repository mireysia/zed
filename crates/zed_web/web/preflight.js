// Checks that this browser reaches the server over WebTransport before the web client loads,
// and measures the round trip time. Zed needs QUIC, hence UDP, and has no fallback when it does
// not get through: this check is what tells the user so, instead of an IDE that never connects.

const HTTP_TIMEOUT_MS = 5000;
// Opening a session takes one or two round trips: past this, its packets are being dropped.
const SESSION_TIMEOUT_MS = 5000;
const ECHO_TIMEOUT_MS = 1000;
const PING_COUNT = 5;
// Each ping leaves with the echo of the previous one, or this long after it if the echo is late:
// on a short round trip they follow each other, on a long one they overlap, and the five take
// about one round trip instead of five. Far enough apart to travel in packets of their own, so
// that one lost packet loses one ping.
const PING_INTERVAL_MS = 10;
const PING_LEN = 8;
// A ticket asked ahead for the module's first session is only used with at least this much of
// its life left, since the session opens a few round trips after `requestTicket()` resolves.
const TICKET_MARGIN_MS = 10_000;

export class PreflightError extends Error {
    /**
     * @param {"no-webtransport" | "server-unreachable" | "ticket-refused" | "udp-blocked" |
     *     "session-failed" | "timeout"} kind
     */
    constructor(kind, message) {
        super(message);
        this.kind = kind;
    }
}

/**
 * @param {object} options
 * @param {(message: string | undefined) => Promise<string>} options.requestToken asks the user
 *     for the access token, with the reason a previous one was refused.
 * @param {() => void} [options.onTicket] called once the server gave a ticket, before the session
 *     opens.
 * @returns the measures, and in `connection` what the web client needs to open its sessions.
 */
export async function preflight({ requestToken, onTicket }) {
    if (typeof WebTransport === "undefined") {
        throw new PreflightError(
            "no-webtransport",
            window.isSecureContext
                ? "This browser does not support WebTransport, which Zed needs: use a recent " +
                      "Chrome, Edge, Firefox or Safari."
                : `WebTransport needs a secure context, which ${location.origin} is not: open ` +
                      "the page over HTTPS, or from localhost.",
        );
    }

    const { response, body: info } = await fetchJson("/zed/dev-info");
    performance.mark("zed:dev-info");
    if (!info) {
        throw new PreflightError(
            "server-unreachable",
            `The server answered HTTP ${response.status} for its connection details.`,
        );
    }
    const { ticket, token } = await requestTicket(info, requestToken);
    performance.mark("zed:ticket");
    onTicket?.();
    const nextTicket = ticketAhead(token);

    const sessionStarted = performance.now();
    const transport = await openSession(info, ticket);
    const sessionMs = performance.now() - sessionStarted;
    performance.mark("zed:probe-session");
    try {
        const rtt = await measureRtt(transport);
        performance.mark("zed:pings");
        return {
            workspace: ticket.workspace,
            platform: `${ticket.os} ${ticket.arch}`,
            sessionMs,
            ...rtt,
            connection: {
                port: info.port,
                certificateHash: info.certificate_hash ?? null,
                // The token stays in this closure: the module gets a new ticket for each of its
                // sessions, and never sees the token.
                requestTicket: nextTicket,
                sessionCloseCode,
            },
        };
    } finally {
        transport.close({ closeCode: 0, reason: "pre-test done" });
    }
}

async function fetchJson(path, init = {}) {
    let response;
    try {
        response = await fetch(path, { ...init, signal: AbortSignal.timeout(HTTP_TIMEOUT_MS) });
    } catch (error) {
        throw new PreflightError(
            "server-unreachable",
            `The server does not answer over HTTP (${path}): ${error.message}`,
        );
    }
    if (!response.ok) {
        return { response };
    }
    return { response, body: await response.json() };
}

/** The first ticket, and the token the server accepted for it, if it needs one. */
async function requestTicket(info, requestToken) {
    let refusal;
    for (;;) {
        // Read from a form rather than from the URL: even in the fragment, which never reaches
        // the server, the token would stay in the browser history.
        const token = info.token_required ? await requestToken(refusal) : undefined;
        const { response, body } = await postTicket(token);
        if (body) {
            return { ticket: body, token };
        }
        if (response.status === 401 && info.token_required) {
            refusal = "The server refused this access token.";
            continue;
        }
        throw new PreflightError("ticket-refused", ticketRefusal(response.status));
    }
}

/**
 * `requestTicket()` for the web client. The ticket of its first session is asked right away, so
 * that it arrives while the module downloads instead of once it starts: one round trip less
 * before the session. Every later call asks for a new one, as does the first if that ticket
 * failed or is about to expire.
 */
function ticketAhead(token) {
    let ahead = fetchTicket(token).then((ticket) => ({
        ticket,
        usableUntil: performance.now() + ticket.expires_in_seconds * 1000 - TICKET_MARGIN_MS,
    }));
    // Awaited by the first call, if the module starts: until then, a failure would be reported
    // as unhandled.
    ahead.catch(() => {});
    return async () => {
        const first = ahead;
        ahead = undefined;
        const prefetched = await first?.catch(() => undefined);
        if (prefetched && performance.now() < prefetched.usableUntil) {
            return prefetched.ticket;
        }
        return fetchTicket(token);
    };
}

/**
 * A ticket for one more session of the web client. Throws an error written for the user, which
 * the web client shows.
 */
async function fetchTicket(token) {
    const { response, body } = await postTicket(token);
    if (body) {
        return body;
    }
    throw new Error(ticketRefusal(response.status));
}

function postTicket(token) {
    const headers = token === undefined ? {} : { Authorization: `Bearer ${token}` };
    return fetchJson("/zed/ticket", { method: "POST", headers });
}

function ticketRefusal(status) {
    switch (status) {
        case 401:
            return "The server refused the session ticket.";
        case 403:
            return (
                `The server does not accept this page's origin, ${location.origin}: add it to ` +
                "its allowed origins (--allowed-origin)."
            );
        case 429:
            return "Too many ticket requests: try again in a few seconds.";
        default:
            return `The server refused the session ticket: HTTP ${status}.`;
    }
}

async function openSession(info, ticket) {
    const url = new URL(`https://${location.hostname}`);
    url.port = info.port;
    url.pathname = "/zed/session";
    url.searchParams.set("ticket", ticket.ticket);
    url.searchParams.set("probe", "1");
    const options = info.certificate_hash
        ? {
              serverCertificateHashes: [
                  { algorithm: "sha-256", value: hexToBytes(info.certificate_hash) },
              ],
          }
        : {};

    let timer;
    const timeout = new Promise((resolve) => {
        timer = setTimeout(() => resolve("timeout"), SESSION_TIMEOUT_MS);
    });
    const transport = new WebTransport(url, options);
    // A failure shows through `ready`: this rejection would only be reported as unhandled.
    transport.closed.catch(() => {});
    let failure;
    try {
        const outcome = await Promise.race([transport.ready, timeout]);
        if (outcome !== "timeout") {
            return transport;
        }
        transport.close();
    } catch (error) {
        failure = error;
    } finally {
        clearTimeout(timer);
    }

    // Browsers give the same error whether the server refused the session or UDP never reached
    // it, e.g. when a closed port answers with an ICMP error. Only the server knows: the ticket
    // came over TCP, so if no session request carried it, UDP is what does not get through.
    const status = await ticketStatus(ticket.ticket);
    const port = info.port;
    if (status === "waiting") {
        const reason = failure
            ? "The session never reached the server"
            : `No answer from the server within ${SESSION_TIMEOUT_MS / 1000} s`;
        const certificate =
            failure && info.certificate_hash
                ? " If UDP does get through, this browser may also have refused the server's " +
                  "self-signed certificate."
                : "";
        throw new PreflightError(
            "udp-blocked",
            `UDP blocked. ${reason}: UDP port ${port} is blocked between this browser and the ` +
                "server, by a firewall, a VPN or a proxy. Zed needs QUIC over UDP and has no " +
                `fallback.${certificate}`,
        );
    }
    if (failure) {
        throw new PreflightError(
            "session-failed",
            status === "requested"
                ? "The server refused the WebTransport session: its logs tell why."
                : `The WebTransport session failed: ${failure.message}`,
        );
    }
    throw new PreflightError(
        "timeout",
        `The server received the session but did not open it within ${SESSION_TIMEOUT_MS / 1000} s.`,
    );
}

/**
 * Why the server closed the session that `ticket` opened, as its session close code, or null.
 * The server closes the whole QUIC connection, which browsers only report as lost: the web
 * client asks, to tell a takeover by another client from a network failure.
 */
async function sessionCloseCode(ticket) {
    try {
        const { body } = await fetchJson("/zed/ticket/status", { method: "POST", body: ticket });
        return body?.close_code ?? null;
    } catch (error) {
        console.warn("[zed] session status unavailable:", error);
        return null;
    }
}

/** What the server knows of the ticket, or undefined if it cannot tell. */
async function ticketStatus(ticket) {
    try {
        const { body } = await fetchJson("/zed/ticket/status", { method: "POST", body: ticket });
        return body?.status;
    } catch (error) {
        console.warn("[zed] ticket status unavailable:", error);
        return undefined;
    }
}

async function measureRtt(transport) {
    if (!transport.datagrams) {
        return { ...(await pingStream(transport)), datagrams: "unsupported" };
    }
    const samples = await pingDatagrams(transport);
    if (samples) {
        return { ...summarize(samples), via: "datagrams", datagrams: "available" };
    }
    return { ...(await pingStream(transport)), datagrams: "lost" };
}

/** The round trip times of datagram echoes, or null if none comes back. */
async function pingDatagrams(transport) {
    const datagrams = transport.datagrams;
    // `writable` is deprecated in favor of `createWritable()`, which not every browser has yet.
    const writable =
        typeof datagrams.createWritable === "function"
            ? datagrams.createWritable()
            : datagrams.writable;
    const writer = writable.getWriter();
    const reader = datagrams.readable.getReader();
    const pings = pingTracker();
    const reading = (async () => {
        for (;;) {
            const { value, done } = await reader.read();
            if (done) {
                return;
            }
            if (value.byteLength >= 4) {
                const view = new DataView(value.buffer, value.byteOffset, value.byteLength);
                pings.echoed(view.getUint32(0, true));
            }
        }
    })();
    // The transport closes once the pre-test is over, which ends the read with an error.
    reading.catch(() => {});

    for (let index = 0; index < PING_COUNT; index++) {
        await pings.turnOf(index);
        pings.sent(index);
        await writer.write(pingPayload(index));
    }
    await withTimeout(pings.all, ECHO_TIMEOUT_MS);
    writer.releaseLock();
    reader.releaseLock();
    return pings.samples.length > 0 ? pings.samples : null;
}

async function pingStream(transport) {
    const stream = await transport.createBidirectionalStream();
    const writer = stream.writable.getWriter();
    const reader = stream.readable.getReader();
    let buffered = new Uint8Array(0);
    const readPing = async () => {
        while (buffered.byteLength < PING_LEN) {
            const { value, done } = await reader.read();
            if (done) {
                throw new PreflightError("session-failed", "The server closed the echo stream.");
            }
            const joined = new Uint8Array(buffered.byteLength + value.byteLength);
            joined.set(buffered);
            joined.set(value, buffered.byteLength);
            buffered = joined;
        }
        const ping = buffered.slice(0, PING_LEN);
        buffered = buffered.slice(PING_LEN);
        return ping;
    };

    const pings = pingTracker();
    const writing = (async () => {
        for (let index = 0; index < PING_COUNT; index++) {
            await pings.turnOf(index);
            pings.sent(index);
            await writer.write(pingPayload(index));
        }
    })();
    // Awaited once every echo came back: a failure before shows through the reads.
    writing.catch(() => {});
    // The echoes come back in order, each one after its ping.
    for (let index = 0; index < PING_COUNT; index++) {
        const echo = await withTimeout(readPing(), ECHO_TIMEOUT_MS + PING_INTERVAL_MS * index);
        if (echo === undefined) {
            throw new PreflightError(
                "timeout",
                `The session opened, but the server's echo did not come back within ` +
                    `${ECHO_TIMEOUT_MS / 1000} s.`,
            );
        }
        pings.echoed(index);
    }
    await writing;
    return { ...summarize(pings.samples), via: "stream" };
}

/** When each ping left and came back, and when the next one may leave. */
function pingTracker() {
    const sentAt = [];
    const echoedAt = [];
    const echoes = [];
    const resolvers = [];
    for (let index = 0; index < PING_COUNT; index++) {
        echoes.push(new Promise((resolve) => resolvers.push(resolve)));
    }
    const samples = [];
    return {
        samples,
        all: Promise.all(echoes),
        sent(index) {
            sentAt[index] = performance.now();
        },
        echoed(index) {
            // Unknown, or a duplicate: the network may deliver a datagram twice.
            if (sentAt[index] === undefined || echoedAt[index] !== undefined) {
                return;
            }
            echoedAt[index] = performance.now();
            samples.push(echoedAt[index] - sentAt[index]);
            resolvers[index]();
        },
        /** Resolves once ping `index` may leave. */
        turnOf(index) {
            return index === 0
                ? Promise.resolve()
                : withTimeout(echoes[index - 1], PING_INTERVAL_MS);
        },
    };
}

function pingPayload(index) {
    const payload = new Uint8Array(PING_LEN);
    new DataView(payload.buffer).setUint32(0, index, true);
    return payload;
}

/** Resolves to undefined when `promise` takes longer than `milliseconds`. */
async function withTimeout(promise, milliseconds) {
    let timer;
    const timeout = new Promise((resolve) => {
        timer = setTimeout(resolve, milliseconds);
    });
    try {
        return await Promise.race([promise, timeout]);
    } finally {
        clearTimeout(timer);
    }
}

function summarize(samples) {
    const sorted = [...samples].sort((left, right) => left - right);
    return {
        rttMs: sorted[Math.floor(sorted.length / 2)],
        rttMinMs: sorted[0],
        rttMaxMs: sorted[sorted.length - 1],
        samples: sorted.length,
    };
}

function hexToBytes(hex) {
    const bytes = new Uint8Array(hex.length / 2);
    for (let index = 0; index < bytes.length; index++) {
        bytes[index] = parseInt(hex.slice(index * 2, index * 2 + 2), 16);
    }
    return bytes;
}
