// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// HTTP remote cache for Bazel (`--remote_cache=https://bazel-cache.semistrict.com`), backed by
// Cloudflare R2 (`cladefs-bazel-cache`, 14-day lifecycle expiry, $0 egress).
//
// Implements Bazel's HTTP remote caching protocol:
//   GET  /ac/<sha256>   and /cas/<sha256>
//   HEAD /ac/<sha256>   and /cas/<sha256>
//   PUT  /ac/<sha256>   and /cas/<sha256>  (R2 verifies the SHA-256 digest on /cas/ puts)

interface Env {
  CACHE: R2Bucket;
  AUTH_TOKEN: string;
}

const CACHE_PATH = /^\/(ac|cas)\/([0-9a-f]{64})$/;
const encoder = new TextEncoder();

async function authorized(request: Request, expectedToken: string): Promise<boolean> {
  if (!expectedToken) {
    return false;
  }
  const header = request.headers.get("authorization");
  if (!header || !header.startsWith("Bearer ")) {
    return false;
  }
  const presented = header.slice("Bearer ".length);
  const [a, b] = await Promise.all([
    crypto.subtle.digest("SHA-256", encoder.encode(presented)),
    crypto.subtle.digest("SHA-256", encoder.encode(expectedToken)),
  ]);
  return crypto.subtle.timingSafeEqual(a, b);
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === "/healthz" && (request.method === "GET" || request.method === "HEAD")) {
      return new Response(request.method === "HEAD" ? null : "ok\n", {
        status: 200,
        headers: { "content-type": "text/plain; charset=utf-8" },
      });
    }

    if (!(await authorized(request, env.AUTH_TOKEN))) {
      return new Response("unauthorized\n", { status: 401 });
    }

    const match = CACHE_PATH.exec(url.pathname);
    if (!match) {
      return new Response("not found\n", { status: 404 });
    }
    const kind = match[1];
    const hash = match[2];
    const key = `${kind}/${hash}`;

    switch (request.method) {
      case "HEAD": {
        const obj = await env.CACHE.head(key);
        if (!obj) {
          return new Response(null, { status: 404 });
        }
        return new Response(null, {
          status: 200,
          headers: {
            "content-length": String(obj.size),
            "content-type": "application/octet-stream",
            etag: obj.httpEtag,
          },
        });
      }
      case "GET": {
        const obj = await env.CACHE.get(key);
        if (!obj) {
          return new Response(null, { status: 404 });
        }
        return new Response(obj.body, {
          status: 200,
          headers: {
            "content-length": String(obj.size),
            "content-type": "application/octet-stream",
            etag: obj.httpEtag,
          },
        });
      }
      case "PUT": {
        const body = request.body ?? new Uint8Array(0);
        try {
          if (kind === "cas") {
            await env.CACHE.put(key, body, { sha256: hash });
          } else {
            await env.CACHE.put(key, body);
          }
        } catch (err) {
          const message = err instanceof Error ? err.message : String(err);
          // R2 rejects SHA-256 mismatches with a checksum error (400).
          if (kind === "cas" && /checksum|sha-?256|digest/i.test(message)) {
            return new Response("sha256 mismatch\n", { status: 400 });
          }
          return new Response("storage error\n", { status: 500 });
        }
        return new Response(null, { status: 200 });
      }
      default:
        return new Response("method not allowed\n", {
          status: 405,
          headers: { allow: "GET, HEAD, PUT" },
        });
    }
  },
};
