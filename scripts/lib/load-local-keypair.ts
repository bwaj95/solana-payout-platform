import { readFile } from "node:fs/promises";
import { homedir } from "node:os";
import { join } from "node:path";

import { Keypair } from "@solana/web3.js";

/*
 * This helper belongs to Node scripts, not the browser client.
 *
 * A browser wallet will sign through its wallet adapter instead of
 * allowing our application to read its private key.
 */
export async function loadLocalKeypair(
  walletPath: string = process.env.ANCHOR_WALLET ??
    join(homedir(), ".config", "solana", "id.json")
) {
  const contents = await readFile(walletPath, "utf8");

  let values: unknown;

  try {
    values = JSON.parse(contents);
  } catch (error) {
    /*
     * Do not include the original JSON parsing error or file contents.
     * Parsing errors can contain fragments of the secret-key text.
     */
    throw new Error("The wallet file does not contain valid JSON");
  }

  if (
    !Array.isArray(values) ||
    values.length !== 64 ||
    !values.every(
      (value: unknown) =>
        typeof value === "number" &&
        Number.isInteger(value) &&
        value >= 0 &&
        value <= 255
    )
  ) {
    throw new Error(
      "Expected the wallet file to contain a 64-byte Solana keypair"
    );
  }

  try {
    return Keypair.fromSecretKey(Uint8Array.from(values));
  } catch (error) {
    throw new Error("The wallet file does not contain a valid Solana keypair");
  }
}
