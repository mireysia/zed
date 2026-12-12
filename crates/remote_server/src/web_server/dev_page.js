"use strict";

const output = document.getElementById("output");
const log = (line) => {
  output.textContent += line + "\n";
};

const hexToBytes = (hex) =>
  new Uint8Array(hex.match(/../g).map((byte) => parseInt(byte, 16)));

async function probe(token) {
  output.textContent = "";
  if (typeof WebTransport === "undefined") {
    log("This browser does not support WebTransport.");
    return;
  }
  const info = await (await fetch("/zed/dev-info")).json();
  const ticketResponse = await fetch("/zed/ticket", {
    method: "POST",
    headers: { Authorization: `Bearer ${token}` },
  });
  if (!ticketResponse.ok) {
    log(`Ticket refused: ${ticketResponse.status} ${await ticketResponse.text()}`);
    return;
  }
  const ticket = await ticketResponse.json();
  log(`Ticket issued for ${ticket.workspace} (${ticket.os} ${ticket.arch}).`);

  const url = `https://${location.hostname}:${info.port}/zed/session?ticket=${encodeURIComponent(ticket.ticket)}&probe=1`;
  const options = info.certificate_hash
    ? { serverCertificateHashes: [{ algorithm: "sha-256", value: hexToBytes(info.certificate_hash) }] }
    : {};
  const transport = new WebTransport(url, options);
  const timeout = setTimeout(() => {
    log("No answer after 5 s: UDP or QUIC is probably blocked between this browser and the server.");
  }, 5000);
  try {
    await transport.ready;
  } catch (error) {
    clearTimeout(timeout);
    log(`WebTransport failed: ${error}`);
    return;
  }
  clearTimeout(timeout);
  log("WebTransport session established.");

  const stream = await transport.createBidirectionalStream();
  const writer = stream.writable.getWriter();
  const reader = stream.readable.getReader();
  for (let index = 0; index < 5; index++) {
    const started = performance.now();
    await writer.write(new Uint8Array([index]));
    await reader.read();
    log(`Echo ${index}: ${(performance.now() - started).toFixed(1)} ms`);
  }
  transport.close();
  log("Done.");
}

fetch("/zed/dev-info")
  .then((response) => response.json())
  .then((info) => {
    document.getElementById("certificate-hash").textContent =
      info.certificate_hash ?? "public certificate";
  });

document.getElementById("probe-form").addEventListener("submit", (event) => {
  event.preventDefault();
  probe(document.getElementById("token").value).catch((error) => log(`Error: ${error}`));
});
