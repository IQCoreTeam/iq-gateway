// SNS routes.

import type { Context } from "hono";
import { Hono } from "hono";
import {
  resolveDomainToSig,
  resolveDomainOwner,
  resolveDomainRecord,
  resolveDomainUrl,
  resolveDomainPointer,
} from "../chain/solana/sns";
import { isSafePath } from "../site-hosts";
import { isFreshParam } from "../utils";

export const snsRouter = new Hono();

// GET /sns/tls-check?domain=<host> -> 200 if <host> is a .sol.site whose .sol
// domain has an on-chain host-routing pointer (Record.SOL / Record.TXT) OR a
// direct Record.Url site link, else 403.
snsRouter.get("/tls-check", async (c) => {
  const host = (c.req.query("domain") ?? "").toLowerCase().trim();
  const m = host.match(/^([a-z0-9_-]+)\.sol\.site$/);
  if (!m) return c.text("not a sol.site host", 403);
  try {
    const pointer = await resolveDomainPointer(m[1], false);
    if (pointer) return c.text("ok", 200);
    const urlRecord = await resolveDomainUrl(m[1], false);
    if (urlRecord) return c.text("ok", 200);
    const sig = await resolveDomainToSig(m[1], false);
    return sig ? c.text("ok", 200) : c.text("no pointer record", 403);
  } catch {
    // RPC failure - fail closed (don't mint a cert we can't verify).
    return c.text("sns lookup failed", 403);
  }
});

snsRouter.get("/:domain/pointer", async (c) => {
  const domain = c.req.param("domain").replace(/\.sol(\.site)?$/i, "").toLowerCase();
  if (!domain) return c.text("missing domain", 400);
  const fresh = isFreshParam(c.req.query("fresh"));
  try {
    const pointer = await resolveDomainPointer(domain, fresh);
    return c.json({ domain: `${domain}.sol`, pointer });
  } catch {
    return c.json({ error: "SNS lookup failed (RPC)" }, 503);
  }
});

snsRouter.get("/:domain/url", async (c) => {
  const domain = c.req.param("domain").replace(/\.sol(\.site)?$/i, "").toLowerCase();
  if (!domain) return c.text("missing domain", 400);
  const fresh = isFreshParam(c.req.query("fresh"));
  try {
    const url = await resolveDomainUrl(domain, fresh);
    return c.json({ domain: `${domain}.sol`, url });
  } catch {
    return c.json({ error: "SNS lookup failed (RPC)" }, 503);
  }
});

snsRouter.get("/:domain", async (c) => {
  const domain = c.req.param("domain").replace(/\.sol(\.site)?$/i, "").toLowerCase();
  if (!domain) return c.text("missing domain", 400);
  const fresh = isFreshParam(c.req.query("fresh"));

  const [ownerR, recordR] = await Promise.allSettled([
    resolveDomainOwner(domain, fresh),
    resolveDomainRecord(domain, fresh),
  ]);
  if (ownerR.status === "rejected" || recordR.status === "rejected") {
    return c.json({ error: "SNS lookup failed (RPC)" }, 503);
  }

  return c.json({ domain: `${domain}.sol`, owner: ownerR.value, record: recordR.value });
});

snsRouter.get("/:domain/record", (c) => redirectFor(c, c.req.param("domain"), ""));
snsRouter.get("/:domain/record/*", (c) => {
  const domain = c.req.param("domain");
  const prefix = `/sns/${domain}/record/`;
  const rest = c.req.path.startsWith(prefix) ? c.req.path.slice(prefix.length) : "";
  return redirectFor(c, domain, rest);
});

async function redirectFor(c: Context, rawDomain: string, rest: string): Promise<Response> {
  const domain = rawDomain.replace(/\.sol(\.site)?$/i, "").toLowerCase();
  if (!domain) return c.text("missing domain", 400);
  if (!isSafePath(rest)) return c.text("unsafe path", 400);

  const resolved = await resolveDomainToSig(domain);
  if (!resolved) {
    return c.text(
      `no IQ record found on ${domain}.sol - set the URL record to https://gateway.iqlabs.dev/site/<your-sig>/`,
      404,
    );
  }
  const slash = resolved.indexOf("/");
  const sig = slash === -1 ? resolved : resolved.slice(0, slash);
  const recordPath = slash === -1 ? "" : resolved.slice(slash + 1);
  const target = rest || recordPath;
  return c.redirect(target ? `/site/${sig}/${target}` : `/site/${sig}/`, 302);
}
