# ADR 0010: A person's own AI program works over MCP

**Status:** accepted. It reads; with a second switch it also prepares changes.

People may ask about quotations, orders, purchase orders, articles, prices, stock, partners,
invoices, open items, revenue and documents from an AI program of their own choice, with exactly
their own rights. The program speaks the
[Model Context Protocol](https://modelcontextprotocol.io/specification/2026-07-28) (MCP).

- **Registry runs the endpoint**, `/mcp/{tenant}/{organization}` over streamable HTTP. It already
  selects the assistant's tools per person, asks the owners with the person's credentials and
  manages the accounts. A separate gateway would need all three again.
- **One tool definition.** The owners' published tools (`GET /v1/assistant/tools`) and Registry's
  own reads are described once; the assistant and MCP run the same code. MCP offers those on an
  explicit list (`OFFERED` in Registry's `assistant/external.rs`): a new tool stays inside until
  someone adds it there and to what the person agrees to. Reads about colleagues, the
  installation's AI budget and internal calculations (hours, costs, markup, margin) are not on it.
  The SDK crate `nabs-mcp` turns a description into the protocol with the official Rust library.
- **A program prepares, a person confirms.** Tools named `propose_…` (`assistant/program.rs`) run the
  assistant's own preparation, from the article and its draft bill of materials to the quotation,
  the order, purchasing, assembly, receipt and shipment. They store the same proposal as the
  assistant and answer with its ID and a link. `proposal_status` says whether the person confirmed or
  discarded it or it expired, and the number and ID of what came out, so that the program can go on.
  `open_proposals` lists what still waits. The same proposal again while the first one waits is that first one. Only the person confirms, in the Workspace, where the proposal
  names the program; the endpoint has no tool for it and the program's token opens no other API.
  A program reads text from outside the company, such as mails, so an instruction hidden there may
  at worst leave an unwanted proposal. Users, roles, uploaded files and the letterhead are not offered, nor is
  the release of a bill of materials. Several new articles are one proposal (`propose_articles`): the
  list goes through Master Data's import check, and applying it needs the import permission. It also
  carries class, attributes and tags, for existing articles too; only classes and attributes the
  company defined are taken. At
  most 48 proposals wait per person before a program can add another.
- **Two tokens.** The program's token has the audience `https://<host>/mcp` and opens nothing else;
  the APIs refuse it, and the endpoint refuses API tokens. Registry exchanges it at Keycloak (OAuth
  2.0 Token Exchange) for one the owners accept and keeps that to itself, so the program's token is
  never passed on. The company in the address is a selector; membership decides.
  The consent covers every company the person belongs to that allows it, and says so. Keycloak can
  bind a token to one of them only with resource indicators, which are still experimental there.
- **Registry registers programs** (OAuth 2.0 Dynamic Client Registration) behind the realm's
  registration address. Keycloak's own policy checks the program's home page rather than only
  where the sign-in code goes, and gives new clients the realm's scope for API accesses. Registry
  accepts only addresses on the person's own computer and creates a public client with PKCE, the
  person's consent and the MCP scope. Client ID Metadata Documents replace this once Keycloak
  supports them outside its experimental features.
- **Off by default**, per company. What a program reads goes to the model configured in that
  program; the installation's model settings do not reach it. Preparing changes is a second switch,
  also off, that needs the first. An administrator (`registry.mcp.manage`) decides.
