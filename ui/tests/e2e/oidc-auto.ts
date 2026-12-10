// REQ: API-004 (issue #193, ADR-263) — the answer of `GET /api/v1/auth/status` of a server that has `[auth.oidc] auto_start`
// on, shared by the tests that make one out of the test server's own answer: `3-oidc.spec.ts` (a real provider, the oidc
// job only; its server has two providers and the option off) and `13-oidc-auto-start.spec.ts` (the same steps with the
// provider made up, which can run anywhere). One function, so that what the CI-only test sends is what a local test ran.

export type Status = Record<string, unknown> & { oidc?: { id: string }[] };

/** What a server with `auto_start = true`, the provider `id` as its one provider, and no password form offered to this
 * visitor would answer: that provider alone, with `autoStart`, `localLogin` off and the password sign-in restricted; every
 * other field (who is signed in, the token) as the server sent it. A body without that provider has none. */
export function asAutoStart(body: Status, id: string): Status {
  const only = (body.oidc ?? []).filter((o) => o.id === id).map((o) => ({ ...o, autoStart: true }));
  return { ...body, localLogin: false, passwordLoginRestricted: true, oidc: only };
}
