import { describe, expect, test } from "bun:test";
import { buildFileResponse } from "../src/routes/site";

describe("site MIME types", () => {
  test("serves .md files inline as text/plain;charset=UTF-8", async () => {
    const body = Buffer.from("# Agent guide\n");
    const res = buildFileResponse(body, "skill.md");
    expect(res.status).toBe(200);
    expect(res.headers.get("content-type")).toBe("text/plain;charset=UTF-8");
    expect(await res.text()).toBe("# Agent guide\n");
  });
});
