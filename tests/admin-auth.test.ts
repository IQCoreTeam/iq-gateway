import { afterEach, describe, expect, test } from "bun:test";
import { checkAdminAuth, isAdminEnabled } from "../src/routes/admin";

const originalAdminToken = process.env.ADMIN_TOKEN;

afterEach(() => {
  if (originalAdminToken === undefined) delete process.env.ADMIN_TOKEN;
  else process.env.ADMIN_TOKEN = originalAdminToken;
});

describe("checkAdminAuth (constant-time SHA-256 token verification)", () => {
  const token = "test-operator-token-for-unit-check-only";

  test("accepts matching Bearer token", () => {
    expect(checkAdminAuth(`Bearer ${token}`, token)).toBe(true);

    process.env.ADMIN_TOKEN = token;
    expect(checkAdminAuth(`Bearer ${token}`)).toBe(true);
    expect(isAdminEnabled()).toBe(true);
  });

  test("rejects wrong token of identical length", () => {
    const sameLenWrong = token.slice(0, -1) + (token.endsWith("x") ? "y" : "x");
    expect(sameLenWrong.length).toBe(token.length);
    expect(checkAdminAuth(`Bearer ${sameLenWrong}`, token)).toBe(false);

    process.env.ADMIN_TOKEN = token;
    expect(checkAdminAuth(`Bearer ${sameLenWrong}`)).toBe(false);
  });

  test("rejects wrong token of different length", () => {
    expect(checkAdminAuth("Bearer short", token)).toBe(false);
    expect(checkAdminAuth(`Bearer ${token}-extra-suffix`, token)).toBe(false);

    process.env.ADMIN_TOKEN = token;
    expect(checkAdminAuth("Bearer short")).toBe(false);
    expect(checkAdminAuth(`Bearer ${token}-extra-suffix`)).toBe(false);
  });

  test("rejects missing Bearer prefix, empty header, or unset expected token", () => {
    process.env.ADMIN_TOKEN = token;

    expect(checkAdminAuth(token, token)).toBe(false);
    expect(checkAdminAuth("Bearer ", token)).toBe(false);
    expect(checkAdminAuth("", token)).toBe(false);
    expect(checkAdminAuth(undefined, token)).toBe(false);
    expect(checkAdminAuth(`Bearer ${token}`, undefined)).toBe(false);
    expect(checkAdminAuth(`Bearer ${token}`, "")).toBe(false);

    expect(checkAdminAuth(token)).toBe(false);
    expect(checkAdminAuth("Bearer ")).toBe(false);
    expect(checkAdminAuth("")).toBe(false);
    expect(checkAdminAuth(undefined)).toBe(false);
  });

  test("fails closed when process.env.ADMIN_TOKEN is unset or empty", () => {
    delete process.env.ADMIN_TOKEN;
    expect(isAdminEnabled()).toBe(false);
    expect(checkAdminAuth(`Bearer ${token}`)).toBe(false);
    expect(checkAdminAuth("Bearer ")).toBe(false);
    expect(checkAdminAuth(undefined)).toBe(false);

    process.env.ADMIN_TOKEN = "";
    expect(isAdminEnabled()).toBe(false);
    expect(checkAdminAuth(`Bearer ${token}`)).toBe(false);
    expect(checkAdminAuth("Bearer ")).toBe(false);
  });

  test("reads process.env.ADMIN_TOKEN dynamically across runtime rotation", () => {
    process.env.ADMIN_TOKEN = "initial-admin-token-v1";
    expect(checkAdminAuth("Bearer initial-admin-token-v1")).toBe(true);
    expect(checkAdminAuth("Bearer rotated-admin-token-v2")).toBe(false);

    process.env.ADMIN_TOKEN = "rotated-admin-token-v2";
    expect(checkAdminAuth("Bearer initial-admin-token-v1")).toBe(false);
    expect(checkAdminAuth("Bearer rotated-admin-token-v2")).toBe(true);

    delete process.env.ADMIN_TOKEN;
    expect(checkAdminAuth("Bearer rotated-admin-token-v2")).toBe(false);
    expect(isAdminEnabled()).toBe(false);
  });
});
