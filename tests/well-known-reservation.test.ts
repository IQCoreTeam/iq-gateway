import { describe, expect, test } from "bun:test";
import { Hono } from "hono";
import {
  isWellKnownPath,
  isReservedGatewayPath,
  RESERVED_GATEWAY_PATHS,
} from "../src/site-hosts";

describe("RFC 8615 /.well-known host-routing reservation", () => {
  test("RESERVED_GATEWAY_PATHS includes /.well-known and blocks case/slash/encoded variants", () => {
    expect(RESERVED_GATEWAY_PATHS).toContain("/.well-known");

    const blockedPaths = [
      "/.well-known",
      "/.well-known/",
      "/.well-known/acme-challenge/token123",
      "/.well-known/security.txt",
      "/.WELL-KNOWN/ACME-CHALLENGE/token123",
      "//.well-known/security.txt",
      "/%2ewell-known/acme-challenge/token123",
      "/%252ewell-known/acme-challenge/token123",
      "/.well-known%2fsecurity.txt",
      "\\.well-known\\acme-challenge\\tok",
      "/.well-known/%E0%A4%A",
    ];
    for (const p of blockedPaths) {
      expect(isWellKnownPath(p)).toBe(true);
      expect(isReservedGatewayPath(p)).toBe(true);
    }

    const allowedPaths = [
      "/",
      "/index.html",
      "/well-known",
      "/.well-known-other",
      "/assets/app.js",
      "/assets/.well-known/info.json",
    ];
    for (const p of allowedPaths) {
      expect(isWellKnownPath(p)).toBe(false);
    }
  });

  test("*.sol.site host routing skips tenant lookup completely for /.well-known/* paths", async () => {
    let snsCalls = 0;
    const hostApp = new Hono();
    hostApp.use("/*", async (c, next) => {
      if (isReservedGatewayPath(c.req.path)) return next();
      snsCalls++;
      return c.text("tenant-served", 200);
    });
    hostApp.get("/.well-known/security.txt", (c) => c.text("gateway-security-policy", 200));

    const acmeRes = await hostApp.request("http://tenant.sol.site/.well-known/acme-challenge/tok");
    expect(acmeRes.status).toBe(404);
    expect(snsCalls).toBe(0);

    const secRes = await hostApp.request("http://tenant.sol.site/.well-known/security.txt");
    expect(secRes.status).toBe(200);
    expect(await secRes.text()).toBe("gateway-security-policy");
    expect(snsCalls).toBe(0);

    const upperRes = await hostApp.request("http://tenant.sol.site/.WELL-KNOWN/acme-challenge/tok");
    expect(upperRes.status).toBe(404);
    expect(snsCalls).toBe(0);

    const encodedRes = await hostApp.request("http://tenant.sol.site/%2ewell-known/acme-challenge/tok");
    expect(encodedRes.status).toBe(404);
    expect(snsCalls).toBe(0);

    const doubleEncodedRes = await hostApp.request("http://tenant.sol.site/%252ewell-known/acme-challenge/tok");
    expect(doubleEncodedRes.status).toBe(404);
    expect(snsCalls).toBe(0);

    const homeRes = await hostApp.request("http://tenant.sol.site/");
    expect(homeRes.status).toBe(200);
    expect(await homeRes.text()).toBe("tenant-served");
    expect(snsCalls).toBe(1);
  });
});
