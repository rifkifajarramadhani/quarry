import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { statSync } from "node:fs";
import { resolve } from "node:path";
import { performance } from "node:perf_hooks";

const binary = process.argv[2];
assert(binary && process.argv.length === 3, "usage: smoke-core.mjs <path-to-dbcored>");
const PROTOCOL_VERSION = 1;
const MAX_STARTUP_MS = 50;
const MAX_SIZE_MIB = 20;
const RUNS = 5;

function frame(message) {
  const body = Buffer.from(JSON.stringify({ jsonrpc: "2.0", ...message }));
  return Buffer.concat([Buffer.from(`Content-Length: ${body.length}\r\n\r\n`), body]);
}

async function* readFrames(stdout) {
  let buffer = Buffer.alloc(0);
  for await (const chunk of stdout) {
    buffer = Buffer.concat([buffer, chunk]);
    for (;;) {
      const headerEnd = buffer.indexOf("\r\n\r\n");
      if (headerEnd < 0) break;
      const lines = buffer.subarray(0, headerEnd).toString().split("\r\n");
      let contentLength;
      for (const line of lines) {
        const sep = line.indexOf(":");
        assert(sep > 0, `dbcored wrote a malformed header to stdout: ${line}`);
        const name = line.slice(0, sep).trim().toLowerCase();
        const value = line.slice(sep + 1).trim();
        if (name === "content-length") {
          assert(contentLength === undefined, "dbcored wrote duplicate Content-Length headers");
          assert(/^\d+$/.test(value), `dbcored wrote a non-numeric Content-Length: ${value}`);
          contentLength = Number(value);
        }
      }
      assert(contentLength !== undefined, "dbcored omitted Content-Length header on stdout");
      const bodyStart = headerEnd + 4;
      const bodyEnd = bodyStart + contentLength;
      if (buffer.length < bodyEnd) break;
      yield JSON.parse(buffer.subarray(bodyStart, bodyEnd).toString());
      buffer = buffer.subarray(bodyEnd);
    }
  }
  assert.equal(buffer.length, 0, "dbcored wrote an incomplete stdout frame");
}

async function handshake(child, started) {
  child.stdin.write(
    frame({
      id: 1,
      method: "initialize",
      params: {
        processId: null,
        capabilities: {},
        initializationOptions: { protocolVersion: PROTOCOL_VERSION },
      },
    }),
  );
  let elapsed;
  let didShutdown = false;
  for await (const response of readFrames(child.stdout)) {
    assert.equal(response.jsonrpc, "2.0");
    if (elapsed === undefined) {
      elapsed = performance.now() - started;
      assert.equal(response.id, 1);
      assert.equal(response.result?.protocolVersion, PROTOCOL_VERSION);
      assert(response.result.drivers.includes("sqlite"), "packaged core must include SQLite");
      assert(response.result.drivers.includes("postgres"), "packaged core must include PostgreSQL");
      assert(response.result.drivers.includes("mysql"), "packaged core must include MySQL");
      child.stdin.write(frame({ method: "initialized", params: {} }));
      child.stdin.write(frame({ id: 2, method: "shutdown" }));
    } else {
      assert(!didShutdown, "unexpected stdout frame after shutdown");
      assert.deepEqual(response, { jsonrpc: "2.0", id: 2, result: null });
      didShutdown = true;
      child.stdin.end(frame({ method: "exit" }));
    }
  }
  assert(didShutdown, "dbcored exited before initialize and shutdown completed");
  return elapsed;
}

async function initializeOnce() {
  const started = performance.now();
  const child = spawn(resolve(binary), ["--stdio"], {
    stdio: ["pipe", "pipe", "inherit"],
    timeout: 5000,
    killSignal: "SIGKILL",
    env: { ...process.env, RUST_LOG: "warn" },
  });
  child.stdin.on("error", (error) => child.stdout.destroy(error));
  const closed = once(child, "close");
  try {
    const [elapsed, [code, signal]] = await Promise.all([handshake(child, started), closed]);
    assert.equal(code, 0, `dbcored exited with ${code ?? signal}`);
    return elapsed;
  } finally {
    child.kill("SIGKILL");
    await closed.catch(() => {});
  }
}

const sizeMib = statSync(binary).size / 1024 ** 2;
assert(sizeMib <= MAX_SIZE_MIB, `dbcored is ${sizeMib.toFixed(2)} MiB, limit ${MAX_SIZE_MIB} MiB`);
const timings = [];
for (let i = 0; i < RUNS; i += 1) {
  timings.push(await initializeOnce());
}
timings.sort((a, b) => a - b);
const median = timings[Math.floor(RUNS / 2)];
process.stdout.write(
  `dbcored is ${sizeMib.toFixed(2)} MiB. Initialize median ${median.toFixed(1)} ms over ${RUNS} cold starts.\n`,
);
assert(median < MAX_STARTUP_MS, `initialize median must be under ${MAX_STARTUP_MS} ms`);
