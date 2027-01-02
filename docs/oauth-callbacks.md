# OAuth callbacks for owner-configured grains

Platformd accepts the authorization code redirect at a stable HTTPS URL on
the shell host. Register the exact URI returned by the proxy with the
provider. For example, a deployment at `https://darude.example.org` uses
`https://darude.example.org/oauth/callback`. The provider must support a
query-mode redirect, state echo and PKCE S256. Only confidential clients
controlled by the grain owner should use this shared endpoint. Keep client
secrets inside trusted grains and use a distinct client per integration.

## Contract

The owner's browser sends same-origin **POST** requests with
`X-OAuth-Flow: 1` to these paths on the grain origin. They reach the grain
as ordinary proxied requests. Platformd strips all incoming `X-Darude-*`
headers before injecting the trusted headers below. The grain chooses the
JSON request and response formats. It must enforce owner access itself too.

| Grain path | Trusted headers added by platformd |
| --- | --- |
| `/_oauth/config` | `X-Darude-OAuth-Redirect` contains the exact callback URL for setup. |
| `/_oauth/begin` | Redirect plus `X-Darude-OAuth-State`, a fresh random state. Starting over invalidates the previous state for this owner and grain. |
| `/_oauth/poll` | Redirect and state. A completed response adds either `X-Darude-OAuth-Code` or `X-Darude-OAuth-Denied: 1` once. A missing or expired flow returns HTTP 410. |

1. The grain generates a fresh PKCE verifier, holds it together with the
   state, provider, redirect, client and requested scopes, and returns an
   authorization link with the challenge, redirect and state. The browser
   opens this link in a new tab. Keep the initiating grain open.
2. The provider redirects to the shell via a top-level GET. The callback
   requires a valid Darude shell session for the initiating user, an
   outstanding state and exactly one code or error. There is no caller-
   controlled redirect. The callback returns a static no-store response
   and uses a no-referrer policy. Configure upstream request logs to omit
   query strings on this route.
3. Poll from the owner UI. A waiting response has no outcome header. On
   completion the grain checks its own saved state and expiry, then
   exchanges the code directly with the pinned token endpoint using its
   verifier and client credentials. Require an account identity check
   before replacing credentials. Do not log or echo the code to the UI.
4. Handle denial, timeouts, interrupted delivery or a restart by
   discarding the verifier and starting a fresh flow. State is single-use.
   The shell holds only short-lived flow data in memory, with a ten-minute
   deadline and limits of 16 active flows per user and 1,024 per server.
   Replicas need sticky routing to the same platformd process.

The grain is responsible for token storage, rotation, disconnect behavior,
egress restrictions and delegated rights. Existing grants may survive a
disconnect, so pin the upstream subject and resource IDs. The
[Google Bridge](../platformd-rs/crates/apps/google-bridge/) is the reference
implementation.
