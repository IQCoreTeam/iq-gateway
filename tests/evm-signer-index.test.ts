import "./helpers/cache-fixture";
import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { Hono } from "hono";
import { JsonRpcProvider } from "ethers";
import iqlabs from "@iqlabs-official/ethereum-sdk";
import { getDiskCache, setDiskCache } from "../src/cache";
import { createEvmReader } from "../src/chain/evm/reader";
import { recordSignerSig, getSignerSigs } from "../src/chain/evm/signer-index";
import { buildEvmWrapper, type EvmEnv } from "../src/chain/wrappers";
import { userRouter } from "../src/routes/evm/user";

const tx = (n: number) => "0x" + n.toString(16).padStart(64, "0");
const restore: Array<() => void> = [];
afterEach(() => {
  for (const undo of restore.splice(0).reverse()) undo();
});

describe("EVM signer-index per-network isolation", () => {
  test("memory cache isolates the same wallet across robinhood, bsc, and sepolia", async () => {
    const wallet = "0x29f300000000000000000000000000000000dc47";
    recordSignerSig(wallet, tx(1), "robinhood");
    recordSignerSig(wallet.toUpperCase().replace("0X", "0x"), tx(2), "bsc");

    expect(await getSignerSigs(wallet, 10, "robinhood")).toEqual([tx(1)]);
    expect(await getSignerSigs(wallet, 10, "bsc")).toEqual([tx(2)]);
    expect(await getSignerSigs(wallet, 10, "sepolia")).toEqual([]);
  });

  test("disk cache namespaces signer-index by network and never collides with default solana", async () => {
    const diskOnlyWallet = "0x4c38000000000000000000000000000000001111";
    await setDiskCache("signer-index", diskOnlyWallet.toLowerCase(), JSON.stringify([tx(10)]), "robinhood");

    expect(await getSignerSigs(diskOnlyWallet, 10, "bsc")).toEqual([]);
    expect(await getSignerSigs(diskOnlyWallet, 10, "sepolia")).toEqual([]);
    expect(await getSignerSigs(diskOnlyWallet, 10, "robinhood")).toEqual([tx(10)]);

    const writeWallet = "0x5d49000000000000000000000000000000002222";
    recordSignerSig(writeWallet, tx(20), "bsc");

    let persisted: Buffer | null = null;
    for (let i = 0; i < 100 && !persisted; i++) {
      persisted = await getDiskCache("signer-index", writeWallet.toLowerCase(), "bsc");
      if (!persisted) await Bun.sleep(5);
    }
    expect(persisted?.toString("utf8")).toBe(JSON.stringify([tx(20)]));
    expect(await getDiskCache("signer-index", writeWallet.toLowerCase(), "robinhood")).toBeNull();
    expect(await getDiskCache("signer-index", writeWallet.toLowerCase())).toBeNull();
  });

  test("/user/:address/posts scopes results to the request network wrapper", async () => {
    const wallet = "0x6e5a000000000000000000000000000000003333";
    recordSignerSig(wallet, tx(31), "robinhood");
    recordSignerSig(wallet, tx(32), "bsc");

    const wrappers = {
      robinhood: buildEvmWrapper("robinhood"),
      bsc: buildEvmWrapper("bsc"),
      sepolia: buildEvmWrapper("sepolia"),
    };

    const app = new Hono<EvmEnv>();
    app.use("*", async (c, next) => {
      const net = (c.req.query("network") || "sepolia") as keyof typeof wrappers;
      c.set("chain", wrappers[net]);
      c.set("network", net);
      await next();
    });
    app.route("/user", userRouter);

    const bscBody = (await (await app.request(`/user/${wallet}/posts?network=bsc`)).json()) as {
      txHashes: string[];
      count: number;
    };
    const rhBody = (await (await app.request(`/user/${wallet}/posts?network=robinhood`)).json()) as {
      txHashes: string[];
      count: number;
    };
    const sepBody = (await (await app.request(`/user/${wallet}/posts?network=sepolia`)).json()) as {
      txHashes: string[];
      count: number;
    };

    expect(bscBody.txHashes).toEqual([tx(32)]);
    expect(bscBody.count).toBe(1);
    expect(rhBody.txHashes).toEqual([tx(31)]);
    expect(rhBody.count).toBe(1);
    expect(sepBody.txHashes).toEqual([]);
    expect(sepBody.count).toBe(0);
  });

  test("createEvmReader.readSingleRow records signer txHash only under the reader network", async () => {
    const wallet = "0x7f6b000000000000000000000000000000004444";
    const hash = tx(41);
    const rhReader = createEvmReader("robinhood", "http://127.0.0.1:1");
    const getTx = spyOn(JsonRpcProvider.prototype, "getTransaction").mockResolvedValue({
      to: rhReader.config.contractAddress,
      data: "0x",
      from: wallet,
      blockNumber: null,
    } as never);
    const getReceipt = spyOn(JsonRpcProvider.prototype, "getTransactionReceipt").mockResolvedValue({
      status: 1,
    } as never);
    const readCodeIn = spyOn(iqlabs.reader, "readCodeIn").mockResolvedValue({
      data: '{"body":"hello from robinhood"}',
      metadata: {},
    } as never);
    restore.push(() => getTx.mockRestore(), () => getReceipt.mockRestore(), () => readCodeIn.mockRestore());

    const row = await rhReader.readSingleRow(hash);
    expect(row?.__signer).toBe(wallet);
    expect(await getSignerSigs(wallet, 10, "robinhood")).toEqual([hash]);
    expect(await getSignerSigs(wallet, 10, "bsc")).toEqual([]);
  });
});
