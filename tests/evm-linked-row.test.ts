import { afterEach, expect, spyOn, test } from "bun:test";
import { Interface, JsonRpcProvider } from "ethers";
import iqlabs from "@iqlabs-official/ethereum-sdk";
import { createEvmReader } from "../src/chain/evm/reader";
import { NETWORKS } from "../src/chain/evm/networks";
import "./helpers/cache-fixture";

const abi = new Interface(iqlabs.contract.CODEIN_ABI);
const hash = "0x" + "ab".repeat(32);
const root = "0x" + "cd".repeat(32);
const reader = createEvmReader("robinhood", "http://127.0.0.1:1");
const restore: Array<() => void> = [];
afterEach(() => { for (const undo of restore.splice(0).reverse()) undo(); });

for (const method of ["dbCodeIn", "dbInstructionCodeIn", "walletConnectionCodeIn"]) {
  test(`${method} reconstructs linked rows using named ABI fields and the SDK`, async () => {
    const fragment = abi.getFunction(method)!;
    const args = fragment.inputs.map((input) => {
      if (input.name === "onChainPath") return hash;
      if (input.name === "metadata") return '{"total_chunks":2}';
      if (input.type === "bytes32") return root;
      if (input.type === "address") return "0x" + "12".repeat(20);
      return "";
    });
    const transaction = spyOn(JsonRpcProvider.prototype, "getTransaction").mockResolvedValue({
      to: NETWORKS.robinhood.contractAddress,
      chainId: BigInt(NETWORKS.robinhood.chainId),
      blockHash: "0x" + "ee".repeat(32),
      data: abi.encodeFunctionData(method, args),
      from: "0x" + "12".repeat(20),
      blockNumber: 123,
    } as never);
    const receipt = spyOn(JsonRpcProvider.prototype, "getTransactionReceipt").mockResolvedValue({
      status: 1,
      hash,
      blockNumber: 123,
      blockHash: "0x" + "ee".repeat(32),
      logs: [],
    } as never);
    const block = spyOn(JsonRpcProvider.prototype, "getBlock").mockResolvedValue({
      timestamp: 1700000000,
    } as never);
    const inventory = spyOn(iqlabs.reader, "readCodeIn").mockRejectedValue(new Error(`Unexpected function: ${method}`));
    const chunks = spyOn(iqlabs.reader, "readSendCodeChain").mockResolvedValue('{"body":"reconstructed media","type":"audio"}');
    restore.push(
      () => transaction.mockRestore(),
      () => receipt.mockRestore(),
      () => block.mockRestore(),
      () => inventory.mockRestore(),
      () => chunks.mockRestore(),
    );
    const row = await reader.readSingleRow(hash);
    expect(row?.body).toBe("reconstructed media");
    expect(row?.__txHash).toBe(hash);
    expect(chunks).toHaveBeenCalledWith(hash);
    chunks.mockRejectedValueOnce(new Error("missing chunk history"));
    await expect(reader.readSingleRow(hash)).rejects.toThrow("missing chunk history");
  });
}
