import { NextResponse, type NextRequest } from "next/server";

/**
 * Keeps Server-Sent Events from the Modélmon API streaming.
 *
 * `next.config.ts` rewrites `/api/*` to the Rust server. In production
 * (`next start`) Next gzips proxied responses whose Cache-Control lacks
 * `no-transform`, and gzip holds events back until the stream ends. For the
 * two SSE endpoints this drops the request's Accept-Encoding, so the stream is
 * passed through uncompressed and each event arrives as it is sent. Every
 * other request goes straight to the rewrite untouched.
 */
export function proxy(req: NextRequest) {
  const { pathname, searchParams } = req.nextUrl;
  const sse =
    (pathname === "/api/v1/events" && searchParams.get("format") !== "json") ||
    (pathname === "/api/monitor" && searchParams.has("stream"));
  if (!sse) return NextResponse.next();
  const headers = new Headers(req.headers);
  headers.delete("accept-encoding");
  return NextResponse.next({ request: { headers } });
}

export const config = { matcher: ["/api/v1/events", "/api/monitor"] };
