# design-modules

An Axum (Tokio) service that forwards GET and POST requests to Xano endpoints,
so a site can call Xano through one origin with CORS, a timeout, an API-group
allowlist, and an optional cache.

## The site

[ChalkDust Consulting](https://chalkdust-emdash.yoonsunlee150.workers.dev/) moved off WordPress
to EmDash on Cloudflare. Its admin runs CRM Sync's Brand Studio as a plugin: edit the look,
publish, and the site's blocks pick it up.

<img src="docs/emdash-brand-studio.png" alt="The site's EmDash admin on the Customize page: CRM Sync's Brand Studio for the chalkdust brand, with embed instructions, the Look and Content tabs, and a live preview" width="800">

Its [design page](https://chalkdust-emdash.yoonsunlee150.workers.dev/design/) shows the brand
applied to every UIkit component the site's blocks use: colours, type, buttons, alerts, cards,
sections, forms and navigation.

<img src="docs/design-page.png" alt="The site's design page: the Brand configurator header with Customize and theme.css buttons, brand colour swatches, the type scale, buttons and labels, and alerts, all in the ChalkDust orange and charcoal" width="800">

The Xano routes in this repository (a sign-up form, and a contact form behind Turnstile and an
MX check) are an example setup, not the site's live forms.

## How it works

    GET|POST /xano/{group}/{path}?{query}  ->  {XANO_BASE_URL}/api:{group}/{path}?{query}
    GET      /health

- The query string, body (POST), and `Authorization`, `Content-Type`, `Accept`,
  `Accept-Language` headers are passed on. Cookies and other headers are not.
- Xano's status, content type, and body come back unchanged. If Xano can't be
  reached the service returns 502, or 504 after `XANO_TIMEOUT_SECONDS`.
- Only the endpoints in `XANO_ROUTES` work, each with its method, for example
  `POST web/contact, GET web/news/*`. Anything else is 404 without
  calling Xano, even when Xano itself leaves that endpoint public. An entry
  can start with a Xano host to use another instance for that endpoint, e.g.
  `POST your-instance.xano.io/crm/contact`. The Worker
  in front checks the same list before waking the container.
- With `XANO_CACHE_SECONDS` > 0, successful GETs **without** an `Authorization`
  header are cached in memory (`x-cache: HIT|MISS|BYPASS`). Signed-in requests
  are never cached or shared.
- Request bodies are limited to 1 MB.
- An `Idempotency-Key` header is passed on unchanged, to Xano and to SAP and
  Dataverse.

## SAP S/4HANA and Dataverse

    GET|POST|PATCH /sap/{Service}/{EntitySet}...  ->  {SAP_BASE_URL}/{Service}/{EntitySet}...
    GET|POST|PATCH /dataverse/{EntitySet}...      ->  {DATAVERSE_URL}/api/data/v9.2/{EntitySet}...

- Off unless `SAP_ROUTES` / `DATAVERSE_ROUTES` are set along with their
  credentials and `PROXY_KEY`. Incomplete settings switch that backend off
  (listed under `disabled` on `/health`) without stopping the Xano routes.
- The service signs these requests itself: SAP with `APIKey` (Business
  Accelerator Hub sandbox) or a communication user, Dataverse with an Entra ID
  client-credentials token that is reused until it nearly expires. The
  caller's `Authorization` is **not** passed on.
- Because the requests carry the service's credentials, callers must send
  `x-proxy-key: {PROXY_KEY}`. CORS does not allow that header, so only servers
  (Xano, or a site's own server) can call these routes, never a browser.
- Routes are OData: `GET contacts/*` covers `contacts(…)` and
  `contacts(…)/…`. Allowed methods are GET, POST, and PATCH (updates, and
  Dataverse upserts by alternate key). DELETE is never forwarded.
- SAP writes fetch a CSRF token and session cookie first, as SAP Gateway
  requires. Dataverse's `OData-EntityId` and `ETag` response headers come back, and
  `Retry-After` on a 429 so callers can respect service protection limits.
- Only released APIs should be listed (SAP Business Accelerator Hub). Each
  document this creates in S/4HANA can count as SAP Digital Access.

Set the credentials as Worker secrets, not `vars`:

    npx wrangler secret put PROXY_KEY
    npx wrangler secret put SAP_API_KEY          # or SAP_USER + SAP_PASSWORD
    npx wrangler secret put DATAVERSE_CLIENT_SECRET

and the non-secret settings (`SAP_BASE_URL`, `SAP_ROUTES`, `DATAVERSE_URL`,
`DATAVERSE_ROUTES`, `DATAVERSE_TENANT_ID`, `DATAVERSE_CLIENT_ID`) as `vars` in
`wrangler.jsonc`.

## Run

    cp .env.example .env        # then edit
    set -a; . ./.env; set +a
    cargo run --release

    curl localhost:8080/xano/web/some-endpoint?page=1
    curl -X POST localhost:8080/xano/web/some-endpoint \
      -H 'content-type: application/json' -d '{"email":"a@example.com"}'

From a page:

    fetch("https://<this service>/xano/web/some-endpoint", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ email }),
    }).then((r) => r.json());

## Test

    cargo test

The tests run the router against a fake Xano: forwarding, POST bodies, error
pass-through, the allowlist, path traversal, caching rules, and CORS; and
against a fake SAP Gateway, Dataverse, and Entra ID: request signing, the
proxy key, CSRF handling, token reuse, and OData key paths.

## Deploy (Cloudflare Containers)

`worker/index.ts` is a Worker that starts the container (`Dockerfile`) and
passes every request to it. Settings are the `vars` in `wrangler.jsonc`.

The image is built by Cloudflare's Workers Builds from this repository, so no
local Docker is needed: push to `main` and Workers Builds runs
`npx wrangler deploy`, which builds the image, pushes it to Cloudflare's
registry, and rolls out the container. The first deploy takes a few minutes
while the container is provisioned.

With Docker (or Colima) running locally, `npm run deploy` does the same from
this machine.
