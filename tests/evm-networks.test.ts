import { afterEach, describe, test, expect } from "bun:test";
import { NETWORKS, isNetworkMode } from "../src/chain/evm/networks";
import { alchemyRpcUrl } from "../src/chain/evm/alchemy";
import { openapiSpec } from "../src/openapi.evm";

const origAlchemyKey = process.env.ALCHEMY_API_KEY;
afterEach(() => {
  if (origAlchemyKey === undefined) delete process.env.ALCHEMY_API_KEY;
  else process.env.ALCHEMY_API_KEY = origAlchemyKey;
});

describe("networks", () => {
  test("registry has sepolia + monad + monadTestnet + robinhood + bsc with correct chain IDs", () => {
    expect(NETWORKS.sepolia.chainId).toBe(11155111);
    expect(NETWORKS.monad.chainId).toBe(143);
    expect(NETWORKS.monadTestnet.chainId).toBe(10143);
    expect(NETWORKS.robinhood.chainId).toBe(4663);
    expect(NETWORKS.bsc.chainId).toBe(56);
    expect(NETWORKS.bsc.currency).toBe("BNB");
  });

  test("each network has a contract address and currency", () => {
    for (const k of ["sepolia", "monad", "monadTestnet", "robinhood", "bsc"] as const) {
      expect(NETWORKS[k].contractAddress).toMatch(/^0x[0-9a-fA-F]{40}$/);
      expect(NETWORKS[k].currency.length).toBeGreaterThan(0);
    }
  });

  test("isNetworkMode accepts bsc and rejects unknown strings", () => {
    expect(isNetworkMode("sepolia")).toBe(true);
    expect(isNetworkMode("bsc")).toBe(true);
    expect(isNetworkMode("ethereum")).toBe(false);
    expect(isNetworkMode(undefined)).toBe(false);
  });

  test("alchemyRpcUrl builds BNB mainnet URL for bsc when ALCHEMY_API_KEY is set", () => {
    delete process.env.ALCHEMY_API_KEY;
    expect(alchemyRpcUrl("bsc")).toBeNull();

    process.env.ALCHEMY_API_KEY = "test-key-123";
    expect(alchemyRpcUrl("bsc")).toBe("https://bnb-mainnet.g.alchemy.com/v2/test-key-123");
    expect(alchemyRpcUrl("sepolia")).toBe("https://eth-sepolia.g.alchemy.com/v2/test-key-123");
    expect(alchemyRpcUrl("monad")).toBeNull();
    expect(alchemyRpcUrl("robinhood")).toBeNull();
  });

  test("EVM OpenAPI spec description lists Robinhood and BSC", () => {
    expect(openapiSpec.info.description).toContain("Robinhood");
    expect(openapiSpec.info.description).toContain("BSC");
  });
});
