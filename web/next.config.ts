import type { NextConfig } from "next";

/** The Modélmon API (the Rust server in ../backend). */
const apiUrl = (process.env.MODELMON_API_URL ?? "http://localhost:8787").replace(/\/+$/, "");

const nextConfig: NextConfig = {
  devIndicators: false,
  // The app is frontend only: every API path is proxied to the Rust server.
  // Streams (Server-Sent Events) pass through unbuffered.
  async rewrites() {
    return [
      { source: "/api/:path*", destination: `${apiUrl}/api/:path*` },
      { source: "/v1/:path*", destination: `${apiUrl}/v1/:path*` },
    ];
  },
};

export default nextConfig;
