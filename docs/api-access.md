# Access for other systems

Another system, for example a CAD or PDM system, uses the same API as the Workspace. It signs in
with an **API access** (OAuth 2.0 client credentials) instead of a person's account.

1. An administrator creates a role with what the system may do, for example for a BOM import:
   `manufacturing.plan.read`, `manufacturing.bom-revision.draft`, `master-data.article.read`,
   `master-data.article.register`, `master-data.article-commercial.write` and
   `master-data.partner.read`. To read or set purchase prices, also `master-data.purchase-price.read`;
   without it the import works and reports the prices it left out. Releasing stays with people.
2. In *Administration → API accesses* (or `POST /v1/admin/api-accesses`, see
   [Registry API](../contracts/openapi/registry-v1.yaml)) the administrator creates
   the access with a name and that role. The secret is shown once; rotate it when it is lost.
   An API access never manages users or the platform.
3. The system asks Keycloak for a token and calls the API with it and the company headers.
   Everything it does is recorded with the access's name as the actor.

```sh
# Synthetic values; the token URL and client_id come from the API access.
curl -s https://erp.example.com/realms/nabs/protocol/openid-connect/token \
  -d grant_type=client_credentials \
  -d client_id=api-3f9a1c7e2b40 \
  -d client_secret="$NABS_CLIENT_SECRET"
# {"access_token":"eyJ...","expires_in":900,"token_type":"Bearer",...}

curl -s https://erp.example.com/v1/manufacturing/boms:import?dry_run=true \
  -H "Authorization: Bearer $ACCESS_TOKEN" \
  -H "X-Nabs-Tenant: 00000000-0000-4000-8000-000000000001" \
  -H "X-Nabs-Organization: 00000000-0000-4000-8000-000000000002" \
  -H "Idempotency-Key: cad-run-1" \
  -H "Content-Type: application/json" \
  -d '{"sku":"NM-PACKER","name":"Packaging station","revision":"C","components":[
        {"sku":"NM-SERVO","name":"Servo motor 0.4 kW","quantity":"2","unit":"EA"}]}'
```

The BOM import (`importBom` in [manufacturing-v1](../contracts/openapi/manufacturing-v1.yaml))
registers missing Articles, fills only empty facts, creates draft revisions and answers a report
with conflicts and the plausibility check. A person releases the draft in the Workspace.
[`tools/examples/bom-import-csv.py`](../tools/examples/bom-import-csv.py) sends a CSV file with
the columns `level,sku,name,qty,unit` this way.

## A person's own AI program

This is not an API access: a person signs in, and the program reads with that person's rights over
the Model Context Protocol. If the company allows it, the program also prepares changes such as a
quotation, a new article or a draft bill of materials, and learns what became of it. Nothing is
written until the person opens the link and confirms.

1. An administrator switches it on in *Administration → API & AI programs*
   (`registry.mcp.manage`). It is off by default, because what a program reads goes to the model
   configured in that program. Preparing changes is a second switch there.
2. Each person copies the address from *Own AI programs* in the account menu into their program as a remote
   MCP server (streamable HTTP). The program opens the sign-in in the browser; the person agrees.
3. The same page lists the connected programs and disconnects them.

The program must run on the person's own computer and register itself (OAuth 2.0 Dynamic Client
Registration). See [ADR 0010](adr/0010-mcp-read-access.md) and the
[threat model](architecture/threat-model.md#a-persons-own-ai-program).
