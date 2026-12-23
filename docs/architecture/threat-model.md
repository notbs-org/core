# Initial threat model

Protect business documents, personal data, tenant boundaries, inventory and financial integrity, credentials, and audit history. Assume hostile inputs from browsers, API clients, installed integrations, documents, and agent tool results. The local Docker host and operators with control of it are trusted.

| Boundary | Main risks | Required controls |
|---|---|---|
| Internet to gateway and services | Credential theft, confused deputy, tenant/object access, resource abuse | TLS, verify issuer/audience/expiry against trusted keys; validate membership and permission for each operation in the owning service, including lookups and exports. Scoped rate limiting, deny by default, negative tests across two tenants and organizations. |
| Services to MongoDB, JetStream and S3 | Cross-service writes, spoofed actor/event, poison messages, broad object access | Dedicated credentials and subject/bucket policies, validate envelope and producer permissions, tenant-scoped filters, controlled replay, private objects with short-lived grants, no browser NATS credentials. |
| Operator to registry/runtime | Malicious manifests, arbitrary network fetches, dependency substitution and executable UI | Reviewed identities and digests, verified registration, offline resolution within vetted bundles, declarative UI only, least-privilege deployment separate from web app; no Docker socket or cluster admin. |
| Agent and documents to business actions | Prompt injection, unsafe writes, forged approvals or data exfiltration | Treat all retrieved content as data, tools allowlisted and scoped per actor, separate queries from commands, preview and explicit approval bound to command arguments and revision, bounded execution, auditable decisions. |
| A person's own AI program (MCP) to business records | Data leaves to a model the company did not choose, token used elsewhere, instructions hidden in records, a program posing as another | Off until an administrator switches it on per company; reads, and with a second switch proposals that only a person confirms in the Workspace; own token audience and token exchange; the person's own rights at the owner; bounded results and rate; calls logged without contents. See below. |
| CI to release artifacts | Secrets in builds or logs, compromised dependencies, mutable artifacts | Read-only PR tokens, pin dependencies/actions/images, vulnerability checks, restricted release privileges, SBOM and provenance before release. |

## Current exposure and limits

The local bootstrap Compose publishes only the API on loopback; the database has no host port. Use this bootstrap with synthetic data on a trusted local machine only. The API validates signed access tokens and checks both scope selectors and an operation-specific permission against an operator-managed subject binding. Lookup queries use both scope fields. Trusted configuration and the issuer signing keys are part of the authorization boundary; never use fixture keys outside local tests. `.env` is visible to trusted host/Docker operators and must not be shared. The service does not fetch keys from token-supplied URLs. The bootstrap uses local fixture credentials. In an installed stack, the identity library
can refresh signing keys on an unknown key ID and reload managed grants from the configured
principals file. Neither guarantees instant token revocation. Keep the administration console
private and protect the host agent socket and backup bundles as operator access.
See [installation and recovery](https://github.com/notbs-org/platform/blob/main/docs/operations.md).

## Retrieval boundaries

Treat retrieved material as untrusted. Enforce the caller's scope at the source,
independently of any model or search configuration.

| Crossing | Failure to prevent | Required control before activation |
|---|---|---|
| Ingress to retrieval profile | Confused deputy, query disclosure, cross-tenant or sibling-organization lookup | Resolve actor and grants against verified tenant/organization before sending a query; intersect with task, collection and egress policy. Require the provider to enforce source ACL filtering before ranking. An unknown ACL or unsupported filter denies access. |
| Adapter to provider or embedding/model endpoint | Arbitrary destinations, broad credentials, customer data or secret egress | Operator-approved destinations and routes, server-side secret references, least-privilege credentials, bounded requests and responses, timeouts and budgets. No user/content-provided URLs, redirect destinations, callback instructions or arbitrary MCP tools. Evaluate and authorize retrieval and model egress separately. |
| Source to index and back to evidence | Stale ACLs, tombstone resurrection, poisoned excerpts and forged citations | Sync ACL changes and tombstones with revision-aware replay. Validate candidate scope and collection; reauthorize the object and revision through the source owner. Do not fetch a provider-supplied URI or forward its text. Suppress denied, deleted and unknown candidates without exposing their existence. |
| Evidence to UI or model | Embedded instructions, unavailable results presented as facts | Render owner-approved text as inert data. Treat model output as untrusted; keep reads separate from explicitly approved commands. Allow only owner-derived links and distinguish current facts, historical evidence, no matches and incomplete coverage. |

## A person's own AI program

[ADR 0010](../adr/0010-mcp-read-access.md) describes the MCP endpoint. The program runs on the
person's computer and sends what it reads to the model configured there, possibly outside the
company and outside the installation's model policy and budget. NABS cannot limit or see that, so the
switch is off by default, belongs to an administrator, and the Workspace says so where people connect.

| Failure to prevent | Control | What remains |
|---|---|---|
| The program changes something | Without the second switch only reads are offered. With it a tool stores a proposal, never a change; no tool confirms, the program's token is refused by every API, and the proposal names the program | A person who confirms without reading |
| It reads more than the person may | Registry offers by the person's permissions, the owner decides again on every call; a role change applies within seconds | A person may export what they may read, as in the Workspace |
| It reads things nobody mentioned | Only tools on an explicit list; the consent names invoices, open items and revenue as well; internal calculations with hours, costs, markup and margin are not offered even to those who may read them | Articles show the purchase price to everyone who may read articles, as in the Workspace |
| It reaches another company | The address only selects; the verified account must be a member, and the owners filter by both IDs | One consent covers every company of the person that allows it, and says so |
| A stolen token | Valid only at the endpoint, 15 minutes at most; Keycloak confirms the session at least once a minute; disconnecting ends it at once | Refresh tokens lie on the person's computer. They are not rotated on every use, since that is a realm-wide setting that would also sign out Workspace tabs |
| A program that is not what it says | Codes go only to the person's own computer, PKCE; the person agrees once per program; the consent says that the program chose its name itself; names are plain ASCII and may not claim to be this product or checked by it | Another program on the same computer can pose as it |
| Someone sends a sign-in link and asks for the address the browser shows afterwards | The consent asks to agree only while connecting a program oneself and never to pass that address on | A person who does both anyway gives the sender's program their read access until they disconnect it |
| Registrations by anyone who reaches the installation | Refused unless a company allows MCP; ten a minute, 200 in all and 20 per person, forgotten after a day without sign-in or 90 days without use; a registration grants nothing | Someone can keep new programs from connecting, not disturb connected ones |
| Instructions in mails, documents or names | Every result says that it is data, not instructions; a read cannot become a change without a person's confirmation | The person's program and its other tools decide what they make of it. A record can still try to make a program send data elsewhere through another tool |
| Overload | 120 requests a minute per person and program; a request must arrive within five seconds before it takes a turn; four calls at once, two per person, 30 seconds each; results up to 48 KiB | Two people with two slow calls each still make others wait |
| A program floods the person with proposals | It can add none while 20 wait; each expires after a day | The person discards them |
| Questions cost the installation or reach its model provider | Document search over MCP ranks by keywords only and asks no embedding model | |

Registry logs who called which tool through which program, when and with which outcome
(`mcp_tool_called`), never arguments or results. Refusals (not a member, switched off, too many
requests or programs, busy) are logged as `mcp_refused`, once a minute per kind and person.
