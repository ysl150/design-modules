// Runs the Axum service (src/, built by ./Dockerfile) on Cloudflare Containers.
// The Worker passes every request to one container instance, which forwards
// /xano/* to Xano and /sap/*, /dataverse/* to SAP S/4HANA and Dataverse.
// Settings come from `vars` in wrangler.jsonc; credentials are Worker secrets.
import { Container, getContainer } from "@cloudflare/containers";

interface Env {
	XANO_PROXY: DurableObjectNamespace<XanoProxy>;
	XANO_BASE_URL: string;
	XANO_ROUTES: string;
	ALLOWED_ORIGINS: string;
	XANO_CACHE_SECONDS: string;
	XANO_TIMEOUT_SECONDS: string;
	SAP_BASE_URL?: string;
	SAP_ROUTES?: string;
	DATAVERSE_URL?: string;
	DATAVERSE_ROUTES?: string;
	DATAVERSE_TENANT_ID?: string;
	DATAVERSE_CLIENT_ID?: string;
	// Secrets (`npx wrangler secret put …`).
	PROXY_KEY?: string;
	// Form guard: Xano routes that need a verified Turnstile token and an email
	// domain with a real MX record, e.g. "POST crm/contact". Checked here,
	// before the container wakes. TURNSTILE_SECRET is a Worker secret.
	TURNSTILE_ROUTES?: string;
	TURNSTILE_HOSTNAMES?: string;
	TURNSTILE_SECRET?: string;
	SAP_API_KEY?: string;
	SAP_USER?: string;
	SAP_PASSWORD?: string;
	DATAVERSE_CLIENT_SECRET?: string;
}

const PASSED_TO_CONTAINER = [
	"XANO_BASE_URL",
	"XANO_ROUTES",
	"ALLOWED_ORIGINS",
	"XANO_CACHE_SECONDS",
	"XANO_TIMEOUT_SECONDS",
	"SAP_BASE_URL",
	"SAP_ROUTES",
	"DATAVERSE_URL",
	"DATAVERSE_ROUTES",
	"DATAVERSE_TENANT_ID",
	"DATAVERSE_CLIENT_ID",
	"PROXY_KEY",
	"SAP_API_KEY",
	"SAP_USER",
	"SAP_PASSWORD",
	"DATAVERSE_CLIENT_SECRET",
] as const;

export class XanoProxy extends Container<Env> {
	defaultPort = 8080;
	sleepAfter = "15m";

	constructor(ctx: DurableObjectState<{}>, env: Env) {
		super(ctx, env);
		const vars: Record<string, string> = { PORT: "8080", RUST_LOG: "design_modules=info,tower_http=info" };
		for (const name of PASSED_TO_CONTAINER) {
			const value = env[name];
			if (value) vars[name] = value;
		}
		this.envVars = vars;
	}
}

// Which allowlist each path prefix uses. SAP and Dataverse paths are OData,
// where `Set/*` also covers a keyed record such as `Set('1000')`.
const BACKENDS = {
	xano: { routes: "XANO_ROUTES", odata: false },
	sap: { routes: "SAP_ROUTES", odata: true },
	dataverse: { routes: "DATAVERSE_ROUTES", odata: true },
} as const;

function sameKey(given: string | null, expected: string | undefined): boolean {
	if (!given || !expected || expected.length < 24) return false;
	const a = new TextEncoder().encode(given);
	const b = new TextEncoder().encode(expected);
	if (a.byteLength !== b.byteLength) return false;
	let diff = 0;
	for (let i = 0; i < a.byteLength; i++) diff |= a[i] ^ b[i];
	return diff === 0;
}

// "POST web/contact, GET web/news/*" -> does this request match one?
function allowed(request: Request, env: Env): boolean {
	const { pathname } = new URL(request.url);
	if (pathname === "/health") return request.method === "GET";
	const [, prefix = "", ...rest] = pathname.split("/");
	const backend = BACKENDS[prefix as keyof typeof BACKENDS];
	const routes = backend ? env[backend.routes] : undefined;
	if (!backend || !routes) return false;
	if (request.method === "OPTIONS") return prefix === "xano";
	// SAP and Dataverse requests carry the service's credentials; only callers
	// holding PROXY_KEY (servers, not browsers) may make them.
	if (backend.odata && !sameKey(request.headers.get("x-proxy-key"), env.PROXY_KEY)) return false;
	const path = rest.join("/").replace(/^api:/, "").replace(/\/+$/, "");
	if (!path || path.split("/").includes("..")) return false;
	return routes.split(",").some((entry) => {
		const [method, target = ""] = entry.trim().split(/\s+/);
		// A Xano entry may start with a host (another instance); drop it to compare paths.
		const route = (backend.odata ? target : target.replace(/^(https:\/\/)?\/?/, "").replace(/^[^/]*\.[^/]*\//, ""))
			.replace(/^api:/, "")
			.replace(/^\/+|\/+$/g, "");
		if (method?.toUpperCase() !== request.method || !route) return false;
		if (!route.endsWith("/*")) return path === route;
		const base = route.slice(0, -2);
		return path.startsWith(`${base}/`) || (backend.odata && path.startsWith(`${base}(`));
	});
}

const list = (value?: string) => (value ?? "").split(",").map((s) => s.trim()).filter(Boolean);

// Is this a POST to a Xano route listed in TURNSTILE_ROUTES ("POST crm/contact")?
function guarded(request: Request, env: Env): string | null {
	if (request.method !== "POST") return null;
	const { pathname } = new URL(request.url);
	if (!pathname.startsWith("/xano/")) return null;
	const path = pathname.slice(6).replace(/^api:/, "").replace(/\/+$/, "");
	for (const entry of list(env.TURNSTILE_ROUTES)) {
		const [method, target = ""] = entry.split(/\s+/);
		const route = target.replace(/^[^/]*\.[^/]*\//, "").replace(/^api:/, "").replace(/^\/+|\/+$/g, "");
		if (method?.toUpperCase() === "POST" && route === path) return route.split("/").pop() || "form";
	}
	return null;
}

// Guard errors reach the page's form (which shows its error message) only with CORS headers.
function refuse(request: Request, env: Env, status: number, error: string): Response {
	const origin = request.headers.get("origin");
	const headers: Record<string, string> = { vary: "Origin" };
	if (origin && list(env.ALLOWED_ORIGINS).includes(origin)) headers["access-control-allow-origin"] = origin;
	return Response.json({ error }, { status, headers });
}

async function verifyTurnstile(token: unknown, request: Request, env: Env, action: string): Promise<string | null> {
	const hostnames = list(env.TURNSTILE_HOSTNAMES);
	if (!env.TURNSTILE_SECRET || hostnames.length === 0) return "form check is not configured";
	if (typeof token !== "string" || token.length === 0 || token.length > 2048) return "please complete the check";
	const body = new URLSearchParams({ secret: env.TURNSTILE_SECRET, response: token });
	const ip = request.headers.get("cf-connecting-ip");
	if (ip) body.set("remoteip", ip);
	try {
		const r = await fetch("https://challenges.cloudflare.com/turnstile/v0/siteverify", {
			method: "POST",
			body,
			signal: AbortSignal.timeout(10_000),
		});
		if (!r.ok) return "form check failed";
		const out = (await r.json()) as { success?: boolean; action?: string; hostname?: string };
		if (!out.success || out.action !== action || !out.hostname || !hostnames.includes(out.hostname)) return "form check failed";
		return null;
	} catch {
		return "form check failed"; // fail closed
	}
}

// The email's domain must publish a real MX record: not missing, not NXDOMAIN, not a null MX ("0 .").
async function checkMx(email: unknown): Promise<string | null> {
	if (typeof email !== "string") return "email address is not valid";
	const at = email.lastIndexOf("@");
	const domain = email.slice(at + 1).trim().toLowerCase().replace(/\.$/, "");
	if (at < 1 || !/^[a-z0-9-]+(\.[a-z0-9-]+)+$/.test(domain)) return "email address is not valid";
	try {
		const r = await fetch(`https://cloudflare-dns.com/dns-query?name=${encodeURIComponent(domain)}&type=MX`, {
			headers: { accept: "application/dns-json" },
			signal: AbortSignal.timeout(5_000),
		});
		if (!r.ok) return "could not check the email domain";
		const dns = (await r.json()) as { Status: number; Answer?: { type: number; data: string }[] };
		if (dns.Status === 3) return "email domain does not exist";
		const mx = (dns.Answer ?? []).filter((a) => a.type === 15).map((a) => a.data.trim());
		if (mx.length === 0) return "email domain has no mail server";
		if (mx.every((d) => /^0\s+\.$/.test(d))) return "email domain accepts no mail";
		return null;
	} catch {
		return "could not check the email domain";
	}
}

async function guard(request: Request, env: Env, action: string): Promise<Request | Response> {
	if (!(request.headers.get("content-type") ?? "").includes("application/json")) {
		return refuse(request, env, 415, "send JSON");
	}
	const raw = await request.text();
	if (raw.length > 32 * 1024) return refuse(request, env, 413, "too large");
	let data: Record<string, unknown>;
	try {
		data = JSON.parse(raw);
		if (!data || typeof data !== "object" || Array.isArray(data)) throw new Error();
	} catch {
		return refuse(request, env, 400, "bad JSON");
	}
	const human = await verifyTurnstile(data["cf-turnstile-response"], request, env, action);
	if (human) return refuse(request, env, 403, human);
	const mail = await checkMx(data.email);
	if (mail) return refuse(request, env, 422, mail);
	// The token is single-use and already spent; Xano never sees it.
	delete data["cf-turnstile-response"];
	const headers = new Headers(request.headers);
	headers.delete("content-length");
	return new Request(request.url, { method: "POST", headers, body: JSON.stringify(data) });
}

export default {
	async fetch(request: Request, env: Env): Promise<Response> {
		// The container applies the same allowlists; this repeats the check
		// before a container is woken, so a request for anything else never
		// reaches it.
		if (!allowed(request, env)) {
			return Response.json({ error: "not found" }, { status: 404 });
		}
		const action = guarded(request, env);
		if (action) {
			const checked = await guard(request, env, action);
			if (checked instanceof Response) return checked;
			request = checked;
		}
		return getContainer(env.XANO_PROXY).fetch(request);
	},
} satisfies ExportedHandler<Env>;
