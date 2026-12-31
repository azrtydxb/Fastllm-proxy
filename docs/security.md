# Security model

Who can call what, how secrets are stored, and where the trust boundaries are.
The detail behind each claim here is in
[the API reference](api/auth.md#admin-authentication); this page is the map.

## Three kinds of caller, three mechanisms

They are separate on purpose. A password proves a human is who they say; a
random key identifies a service; a proxy token says "I am a process in this
deployment". Collapsing any two of them means one leak costs more than it
should.

```mermaid
flowchart TB
    subgraph DP["data plane · :4000 · public"]
        direction TB
        C["client<br/>Bearer sk-…"] --> K["SHA-256 → principal<br/>401 if unknown or expired"]
        K --> G["model:invoke grant?<br/>403 if not"]
        G --> L["rate limit · budget<br/>429 · 402"]
        L --> U["forward upstream"]
    end

    subgraph AP["admin plane · :4001 · not public"]
        direction TB
        H["operator<br/>name + password"] --> S["Argon2id verify<br/>→ fastllm_session cookie<br/>HttpOnly · SameSite=Strict · 12h"]
        S --> P["per-route permission?<br/>403 if not"]
        P --> A["/admin/* · every write audited"]
        X["proxy process<br/>Bearer pt-…"] --> Y["/snapshot · /usage<br/>/limits/reconcile"]
    end

    U -.->|"never reaches"| AP
```

| caller                                       | credential                | verified with         |
| -------------------------------------------- | ------------------------- | --------------------- |
| A client calling the gateway                 | API key, `sk-…`           | SHA-256               |
| A human using the admin UI                   | password → session cookie | Argon2id              |
| A proxy replica talking to its control plane | `--proxy-token`           | constant-time compare |
| A client vouched for by a trusted front      | signed `x-fastllm-caller` | HMAC-SHA256           |
| A person signed in by a trusted front        | signed `x-fastllm-admin`  | HMAC-SHA256           |

**Keys hash with SHA-256, passwords with Argon2id, and that difference is
deliberate.** An API key is high-entropy random, so the only attack is
stealing it and a fast hash costs nothing; a password is low-entropy and
human-chosen, so it needs a hash that is slow on purpose. Unifying them would
either make key verification needlessly expensive on the request path or make
password cracking cheap. Do not unify them.

## Authorisation is not authentication

A valid session establishes _who_ is calling. Every `/admin/*` handler then
checks _what_ that principal may do:

| permission                  |                                                              |
| --------------------------- | ------------------------------------------------------------ |
| `config:write`              | Models, backends, frontend models, principals, roles, limits |
| `key:create` / `key:revoke` | API keys                                                     |
| `usage:read`                | Usage, spend, audit, metrics                                 |
| `model:invoke`              | Per model, and the only one the data plane checks            |

A principal that can log in is not, by that fact, an administrator. This
closed a real gap: any principal a password had ever been set for used to be a
full admin, because nothing checked past "is this a valid session".

![The permission matrix: roles down the side, the four admin permissions across, click a cell to grant or revoke](images/ui-permission-matrix.png)

**A grant on a frontend model covers the chain it routes to.** A frontend model
is how a model is exposed, so it is what gets granted, and a request naming one
is authorised against it.

The trade that comes with it, stated plainly: adding a target to a frontend
model extends the reach of everyone holding it, with no new grant on record.
What makes that acceptable is that editing a frontend model requires
`config:write`, which is all-or-nothing and already lets its holder grant
themselves any model outright — so it is not a route to anything they could not
take directly.

The rule it replaced required a grant on the resolved provider model. That
pinned every grant to a provider model's _name_, so renaming one revoked access
with nothing reporting it — which migration 0029 did on the dev cluster, to two
live roles. Provider models are not client-facing names at all now, so a
frontend model cannot be bypassed by naming what it routes to.

## What is stored, and in what form

|                               | stored as             | readable back?                                |
| ----------------------------- | --------------------- | --------------------------------------------- |
| API keys                      | SHA-256 hash + prefix | **No.** Plaintext shown once at creation      |
| User passwords                | Argon2id              | No                                            |
| Session tokens                | random, server-side   | No                                            |
| Upstream provider credentials | AES-256-GCM at rest   | Not through the API — only whether one is set |

**No route returns a credential.** `api_keys.hash` is a verifier, not a
display value, and is in no response body.

**No provider receives a client's credential.** `Authorization`, `x-api-key`,
`api-key`, `x-goog-api-key` and `cookie` are removed from a request before it
goes upstream, whatever the backend's protocol; the backend gets its own
configured key or none. `tests/anthropic_frontend.rs` checks it at the
receiving end.

There is one deliberate exception. A front holding `--trusted-caller-secret`
can hand over a request it intercepted on its way to a provider, naming that
provider's origin. The client's credential then goes to exactly that origin,
which is where the client was sending it, and there is no routing or failover
on that path that could take it elsewhere (`src/proxy/intercept.rs`,
`tests/trusted_caller.rs`). Whoever holds the secret can act as any principal,
have the gateway call any https origin, and sign in to the admin API as an
operator, so treat it like the proxy token.

`upstream_api_key` is the one secret that cannot be reduced to a hash — the
proxy has to present it to the backend as a bearer token — so it is encrypted
with `FASTLLM_ENCRYPTION_KEY` (32 bytes, `openssl rand -hex 32`) before it
reaches Postgres, and `--role control`/`all` refuses to start without the key
rather than falling back to plaintext.

Be precise about what that buys: **it protects the database, not the
snapshot.** Someone with read access to Postgres — a backup, a replica, a
leaked `pg_dump` — no longer gets every upstream credential for free. It does
nothing about `/snapshot`, which necessarily carries the credential in usable
form.

## The one boundary to get right

`/snapshot` returns **decrypted** upstream credentials to anything holding the
proxy token, because the data plane cannot present a credential it cannot
read. Three consequences, and they are not negotiable:

1. **The admin port must never share an address with the gateway.** Its
   callers hold inference keys and have no business reaching it.
2. **`/snapshot` must be TLS wherever a backend has a real credential.**
   `--tls-cert`/`--tls-key`, and `--ca-bundle` on the proxy side for a
   privately-issued certificate.
3. **The proxy token is a credential-bearing secret**, not a service
   discovery detail. Generate it (`pt-$(openssl rand -hex 24)`), keep it in a
   Secret, and rotate it like one.

Exposing the admin Service at all rests on three properties holding together:
a session-authenticated admin API, TLS, and a private network. Take away any
one and it should go back to ClusterIP. The manifests in `deploy/` say so
where the decision is made, rather than here where nobody applying them would
read it.

## Outbound URLs are checked, not trusted

Every outbound URL the operator configures — a provider's `api_base`, an MCP
server, an A2A agent, a GCP service account's `token_uri` — is validated when
it is stored. Hosts that resolve to private, loopback or link-local addresses
(RFC 1918, cloud metadata `169.254.169.254`, `0.0.0.0/8`, IPv6 ULA and
link-local) are rejected, so a stolen admin session cannot quietly point the
control plane at its own cloud metadata endpoint or another tenant's network.

A deployment whose upstreams are genuinely private says so through
`FASTLLM_SSRF_ACCEPT`: a comma-separated list of CIDRs and hostnames, where a
leading dot means any subdomain (`.tools.internal`) and a bare name matches
exactly. Entries are matched after the block: a listed name is accepted
whatever it resolves to; a CIDR admits the private addresses it covers. A
typo drops that entry with a warning at startup rather than failing to start —
a dead allowlist entry is recoverable, a control plane that refuses to boot is
not, and the warning is what tells the operator their entry never applied.

The guard's honest limit: the host is resolved once, when the URL is stored,
and the proxy resolves again on every request. DNS rebinding between the two
beats the check. That limit is acceptable because everything on the allowlist
is the operator's own infrastructure — if a deployment ever allowlists a name
it does not control, that is the day to pin resolved addresses instead.

The GCP token check is stricter than the URL guard, on purpose: a service
account's `token_uri` must be exactly `oauth2.googleapis.com` or
`accounts.google.com` over https — host compared, never a substring, since
`https://evil.com/?x=oauth2.googleapis.com/token` contains the right words.
The comparison is on the host because the token exchange posts an RSA client
assertion, which is a bearer credential; http would publish it.

## Every change is recorded

![The audit log: append-only, newest first, filterable by actor or target](images/ui-audit.png)

Every mutating admin call is audited before it is written, with the actor and
the target. Three absences are deliberate:

- **Reads are not recorded.** It answers "what changed", not "who looked".
- **Rejected attempts are not recorded.** A 403 wrote nothing, and an audit
  log that fills with them is one nobody reads.
- **The request body is never captured.** It carries passwords and upstream
  credentials, and an audit log is exactly the wrong place to put them.

A failed audit write never fails the request. Losing a row is serious; losing
the change _and_ the record of it is worse.

## Defaults that are deliberately inconvenient

|                                   |                                                                                                                     |
| --------------------------------- | ------------------------------------------------------------------------------------------------------------------- |
| **No default password**           | A fresh database has no login anyone can obtain. `set-password` is run once by whoever already holds cluster access |
| **`--host` is loopback**          | Binding `0.0.0.0` is an act                                                                                         |
| **Keys expire in 90 days**        | Not "never"                                                                                                         |
| **A new principal holds nothing** | Its key authenticates, then gets 403 on everything until it is given a role                                         |
| **`--role proxy` is the default** | The role that needs no database, no encryption key, and no admin surface                                            |

## Reporting something

Security issues go to the repository's private advisory form rather than a
public issue. If a claim on this page is false, that is itself the report —
this repository has shipped a doc claiming credentials were encrypted before
they were, and it was review that caught it, not the author.

## Where next

|                                                            |                                                       |
| ---------------------------------------------------------- | ----------------------------------------------------- |
| [API and administration](api/auth.md#admin-authentication) | Route-by-route detail, and the session cookie's flags |
| [Operations](operations/shapes.md)                         | Which deployment shape puts what on the public port   |
| [Architecture](architecture.md)                            | Where each check happens, and why none of them is I/O |
