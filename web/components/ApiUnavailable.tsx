/** Shown by a server-rendered page when the Modélmon API could not answer. */
export function ApiUnavailable({ what, reason }: { what: string; reason: string }) {
  return (
    <section style={{ maxWidth: 640, margin: "48px auto", padding: "0 16px" }}>
      <p className="msg" data-tone="bad" role="alert">
        Couldn&apos;t load {what}: {reason} Try again in a moment.
      </p>
    </section>
  );
}
