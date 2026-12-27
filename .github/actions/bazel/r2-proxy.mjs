#!/usr/bin/env node
// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Zero-dependency loopback HTTP remote cache proxy for Bazel backed directly by Cloudflare R2's
// S3-compatible API (5 GiB single-PUT limit, avoiding Cloudflare Workers' 100 MiB request cap
// and keeping R2 credentials out of `.bazelrc` and command lines).
//
// Env:
//   R2_ENDPOINT          https://<account_id>.r2.cloudflarestorage.com (or http://... in tests)
//   R2_BUCKET            Bucket name (e.g. cladefs-bazel-cache-us)
//   R2_ACCESS_KEY_ID     Bucket-scoped R2 S3 Access Key ID
//   R2_SECRET_ACCESS_KEY Bucket-scoped R2 S3 Secret Access Key
//
// Usage:
//   node r2-proxy.mjs --ready-file PATH [--pid-file PATH] [--port 0]

import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import https from "node:https";

const CACHE_PATH = /^\/(ac|cas)\/([0-9a-f]{64})$/;
const EMPTY_SHA256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

function parseArgs(argv) {
  const opts = { readyFile: "", pidFile: "", port: 0 };
  for (let i = 0; i < argv.length; i += 1) {
    if (argv[i] === "--ready-file" && argv[i + 1]) {
      opts.readyFile = argv[++i];
    } else if (argv[i] === "--pid-file" && argv[i + 1]) {
      opts.pidFile = argv[++i];
    } else if (argv[i] === "--port" && argv[i + 1]) {
      opts.port = Number(argv[++i]);
    }
  }
  return opts;
}

function sha256Hex(data) {
  return crypto.createHash("sha256").update(data).digest("hex");
}

function hmac(key, data) {
  return crypto.createHmac("sha256", key).update(data).digest();
}

function signV4({ method, host, canonicalUri, payloadHash, accessKeyId, secretAccessKey, extraHeaders }) {
  const now = new Date();
  const amzDate = now.toISOString().replace(/[:-]|\.\d{3}/g, "");
  const dateStamp = amzDate.slice(0, 8);
  const region = "auto";
  const service = "s3";

  const headers = {
    host,
    "x-amz-content-sha256": payloadHash,
    "x-amz-date": amzDate,
    ...extraHeaders,
  };
  const headerKeys = Object.keys(headers).sort();
  const canonicalHeaders = headerKeys.map((k) => `${k}:${headers[k]}\n`).join("");
  const signedHeaders = headerKeys.join(";");
  const canonicalRequest = [
    method,
    canonicalUri,
    "",
    canonicalHeaders,
    signedHeaders,
    payloadHash,
  ].join("\n");

  const credentialScope = `${dateStamp}/${region}/${service}/aws4_request`;
  const stringToSign = [
    "AWS4-HMAC-SHA256",
    amzDate,
    credentialScope,
    sha256Hex(canonicalRequest),
  ].join("\n");

  const kDate = hmac(`AWS4${secretAccessKey}`, dateStamp);
  const kRegion = hmac(kDate, region);
  const kService = hmac(kRegion, service);
  const kSigning = hmac(kService, "aws4_request");
  const signature = crypto.createHmac("sha256", kSigning).update(stringToSign).digest("hex");

  return {
    ...headers,
    authorization: `AWS4-HMAC-SHA256 Credential=${accessKeyId}/${credentialScope}, SignedHeaders=${signedHeaders}, Signature=${signature}`,
  };
}

function readAll(stream) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    stream.on("data", (c) => chunks.push(c));
    stream.on("end", () => resolve(Buffer.concat(chunks)));
    stream.on("error", reject);
  });
}

function startProxy() {
  const opts = parseArgs(process.argv.slice(2));
  const endpointRaw = process.env.R2_ENDPOINT || "";
  const bucket = process.env.R2_BUCKET || "";
  const accessKeyId = process.env.R2_ACCESS_KEY_ID || "";
  const secretAccessKey = process.env.R2_SECRET_ACCESS_KEY || "";
  if (!endpointRaw || !bucket || !accessKeyId || !secretAccessKey) {
    process.stderr.write("r2-proxy: missing R2_ENDPOINT, R2_BUCKET, R2_ACCESS_KEY_ID, or R2_SECRET_ACCESS_KEY\n");
    process.exit(2);
  }

  const endpoint = new URL(endpointRaw);
  const isHttps = endpoint.protocol === "https:";
  const transport = isHttps ? https : http;
  const agent = new transport.Agent({ keepAlive: true, maxSockets: 64 });
  const basePath = endpoint.pathname.replace(/\/+$/, "");

  const server = http.createServer(async (req, res) => {
    const method = req.method || "GET";
    const urlPath = (req.url || "/").split("?")[0];
    if (urlPath === "/healthz" && (method === "GET" || method === "HEAD")) {
      res.writeHead(200, { "content-type": "text/plain" });
      res.end(method === "HEAD" ? undefined : "ok\n");
      return;
    }

    const match = CACHE_PATH.exec(urlPath);
    if (!match) {
      res.writeHead(404);
      res.end();
      return;
    }
    if (method !== "GET" && method !== "HEAD" && method !== "PUT") {
      res.writeHead(405, { allow: "GET, HEAD, PUT" });
      res.end();
      return;
    }

    const kind = match[1];
    const hash = match[2];
    const canonicalUri = `${basePath}/${encodeURIComponent(bucket)}/${kind}/${hash}`;

    let bufferedBody = null;
    let payloadHash = EMPTY_SHA256;
    const extraHeaders = {};

    if (method === "PUT") {
      const contentLength = req.headers["content-length"];
      if (contentLength !== undefined) {
        extraHeaders["content-length"] = String(contentLength);
        // For /cas/<sha256>, pass the expected SHA-256 so R2 verifies content integrity while
        // streaming arbitrarily large blobs (up to 5 GiB) with O(1) memory.
        payloadHash = kind === "cas" ? hash : "UNSIGNED-PAYLOAD";
      } else {
        try {
          bufferedBody = await readAll(req);
        } catch {
          res.writeHead(400);
          res.end();
          return;
        }
        extraHeaders["content-length"] = String(bufferedBody.length);
        payloadHash = kind === "cas" ? hash : sha256Hex(bufferedBody);
      }
      extraHeaders["content-type"] = "application/octet-stream";
    }

    const signedHeaders = signV4({
      method,
      host: endpoint.host,
      canonicalUri,
      payloadHash,
      accessKeyId,
      secretAccessKey,
      extraHeaders,
    });

    const upstream = transport.request(
      {
        protocol: endpoint.protocol,
        hostname: endpoint.hostname,
        port: endpoint.port || (isHttps ? 443 : 80),
        method,
        path: canonicalUri,
        headers: signedHeaders,
        agent,
        timeout: 120_000,
      },
      (upRes) => {
        const status = upRes.statusCode || 502;
        const outHeaders = {};
        if (upRes.headers["content-length"] !== undefined) {
          outHeaders["content-length"] = upRes.headers["content-length"];
        }
        if (upRes.headers["content-type"] !== undefined) {
          outHeaders["content-type"] = upRes.headers["content-type"];
        }
        if (upRes.headers["etag"] !== undefined) {
          outHeaders["etag"] = upRes.headers["etag"];
        }
        if (method === "PUT" && status >= 200 && status < 300) {
          res.writeHead(200);
          upRes.resume();
          res.end();
          return;
        }
        res.writeHead(status, outHeaders);
        if (method === "HEAD") {
          upRes.resume();
          res.end();
        } else {
          upRes.pipe(res);
        }
      },
    );

    upstream.on("timeout", () => {
      upstream.destroy(new Error("upstream timeout"));
    });
    upstream.on("error", () => {
      if (!res.headersSent) {
        res.writeHead(502);
      }
      res.end();
    });
    req.on("aborted", () => {
      upstream.destroy();
    });

    if (method === "PUT") {
      if (bufferedBody !== null) {
        upstream.end(bufferedBody);
      } else {
        req.pipe(upstream);
      }
    } else {
      upstream.end();
    }
  });

  server.requestTimeout = 0;
  server.headersTimeout = 60_000;

  const shutdown = () => {
    server.close(() => process.exit(0));
    setTimeout(() => process.exit(0), 2000).unref();
  };
  process.on("SIGTERM", shutdown);
  process.on("SIGINT", shutdown);

  server.listen(opts.port, "127.0.0.1", () => {
    const addr = server.address();
    if (opts.pidFile) {
      fs.writeFileSync(opts.pidFile, `${process.pid}\n`);
    }
    if (opts.readyFile) {
      fs.writeFileSync(opts.readyFile, `http://127.0.0.1:${addr.port}\n`);
    }
  });
}

startProxy();
