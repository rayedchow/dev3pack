/**
 * Server-side reads from the Modélmon API (the Rust server in ../backend).
 * Server components cannot use the relative `/api` rewrite, so they call the
 * API by its absolute URL.
 */

export const API_URL = (process.env.MODELMON_API_URL ?? "http://localhost:8787").replace(/\/+$/, "");

/** The API answered with a non-2xx status. */
export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

/**
 * GET a JSON endpoint, uncached. Throws `ApiError` on a non-2xx answer and a
 * plain `Error` when the server cannot be reached.
 */
export async function apiGet<T>(path: string, init?: RequestInit): Promise<T> {
  let res: Response;
  try {
    res = await fetch(API_URL + path, { ...init, cache: "no-store", headers: { accept: "application/json", ...init?.headers } });
  } catch (cause) {
    console.error(`Modélmon API ${API_URL}${path}:`, cause instanceof Error ? cause.message : cause);
    throw new Error(`The Modélmon API at ${API_URL} is unreachable.`);
  }
  if (!res.ok) {
    const body = (await res.json().catch(() => null)) as { error?: string } | null;
    throw new ApiError(res.status, body?.error ?? `${res.status} ${res.statusText}`);
  }
  return (await res.json()) as T;
}

/** A one-line, user-facing reason for a failed API read. */
export function apiErrorMessage(error: unknown): string {
  return error instanceof Error ? error.message : "The Modélmon API did not answer.";
}
