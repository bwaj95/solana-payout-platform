import { randomUUID } from "node:crypto";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

import { BN } from "@anchor-lang/core";
import { Connection, PublicKey } from "@solana/web3.js";
import bs58 from "bs58";
import nacl from "tweetnacl";

import { PayoutApiClient, PayoutApiError } from "../clients/api/payout-api";
import { buildInitializeOrganizationTransaction } from "../clients/solana/initialize-organization";
import { findMemberPda, findOrganizationPda } from "../clients/solana/pdas";

import { DEVNET_GENESIS_HASH, DEVNET_RPC_URL } from "../clients/solana/network";
import { PROGRAM_ID } from "../clients/solana/program";
import { readDevnetScriptConfig } from "./lib/devnet-config";
import { loadLocalKeypair } from "./lib/load-local-keypair";

const { apiBaseUrl: API_BASE_URL, rpcUrl: RPC_URL } = readDevnetScriptConfig();

type AttemptContext = {
  apiOrigin: string;
  cluster: "devnet";
  programId: string;
  walletAddress: string;
  organizationId: string;
  ownerMemberId: string;
};

type InitializationAttempt = AttemptContext & {
  version: 1;
  idempotencyKey: string;
  transactionSignature: string;
  blockhash: string;
  lastValidBlockHeight: number;
};

function requiredU64(name: string): string {
  const value = process.env[name];

  if (
    value === undefined ||
    !/^(0|[1-9][0-9]{0,19})$/.test(value) ||
    BigInt(value) > 18446744073709551615n
  ) {
    throw new Error(
      `${name} must contain a decimal u64 ID from the API response`
    );
  }

  return value;
}

/*
 * A missing file means there is no saved attempt.
 *
 * Permission errors, malformed JSON, and mismatched context are errors.
 * We must not treat those situations as permission to create another
 * transaction.
 */
async function loadAttempt(
  filePath: string,
  context: AttemptContext
): Promise<InitializationAttempt | null> {
  let contents: string;

  try {
    contents = await readFile(filePath, "utf8");
  } catch (error: unknown) {
    if (
      typeof error === "object" &&
      error !== null &&
      "code" in error &&
      error.code === "ENOENT"
    ) {
      return null;
    }

    throw error;
  }

  let parsed: unknown;

  try {
    parsed = JSON.parse(contents);
  } catch {
    throw new Error(
      "Saved attempt contains invalid JSON. Stop and inspect it locally."
    );
  }

  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new Error("Saved attempt must be a JSON object");
  }

  const stored = parsed as Record<string, unknown>;

  /*
   * Bind recovery to the same API origin, deployment, wallet, and IDs.
   * Do not accidentally report an attempt for another organization.
   */
  if (
    stored.version !== 1 ||
    !Object.entries(context).every(
      ([field, value]) => stored[field] === value
    ) ||
    typeof stored.idempotencyKey !== "string" ||
    stored.idempotencyKey.length === 0 ||
    typeof stored.transactionSignature !== "string" ||
    typeof stored.blockhash !== "string" ||
    typeof stored.lastValidBlockHeight !== "number" ||
    !Number.isSafeInteger(stored.lastValidBlockHeight) ||
    stored.lastValidBlockHeight < 0
  ) {
    throw new Error(
      "Saved attempt is invalid or belongs to a different context"
    );
  }

  if (
    bs58.decode(stored.transactionSignature).length !== 64 ||
    bs58.decode(stored.blockhash).length !== 32
  ) {
    throw new Error("Saved attempt contains an invalid signature or blockhash");
  }

  return {
    ...context,
    version: 1,
    idempotencyKey: stored.idempotencyKey,
    transactionSignature: stored.transactionSignature,
    blockhash: stored.blockhash,
    lastValidBlockHeight: stored.lastValidBlockHeight,
  };
}

/*
 * Save before broadcasting.
 *
 * "wx" creates a new file but refuses to overwrite an existing one.
 * Two script processes therefore cannot silently replace each other's
 * saved attempt and then both proceed to broadcast.
 *
 * No private key, bearer token, or signed transaction bytes are stored.
 */
async function saveAttempt(
  filePath: string,
  attempt: InitializationAttempt
): Promise<void> {
  await mkdir(dirname(filePath), {
    recursive: true,
    mode: 0o700,
  });

  await writeFile(filePath, `${JSON.stringify(attempt, null, 2)}\n`, {
    encoding: "utf8",
    flag: "wx",
    mode: 0o600,
    flush: true,
  });
}

/*
 * Only the backend worker can activate the organization.
 * This function merely reads the API until that happens.
 */
async function waitForActivation(
  api: PayoutApiClient,
  accessToken: string,
  attempt: InitializationAttempt
): Promise<void> {
  const expectedOrganization = findOrganizationPda(
    new PublicKey(attempt.walletAddress),
    new BN(attempt.organizationId, 10)
  );

  const expectedOwnerMember = findMemberPda(
    expectedOrganization,
    new BN(attempt.ownerMemberId, 10)
  );

  const deadline = Date.now() + 120_000;
  let previousStatus: string | undefined;

  while (Date.now() < deadline) {
    const detail = await api.getOrganization({
      accessToken,
      organizationId: attempt.organizationId,
    });

    const status = detail.organization.status;

    if (status !== previousStatus) {
      console.log("Backend organization status:", status);
      previousStatus = status;
    }

    if (status === "active") {
      const chain = detail.chainAccount;

      if (
        chain === null ||
        chain.cluster !== "devnet" ||
        chain.programId !== attempt.programId ||
        chain.creatorWallet !== attempt.walletAddress ||
        chain.organizationPda !== expectedOrganization.toBase58() ||
        chain.ownerMemberPda !== expectedOwnerMember.toBase58() ||
        chain.observedCommitment !== "finalized"
      ) {
        throw new Error(
          "Active organization does not have the expected finalized projection"
        );
      }

      console.log("Organization PDA:", chain.organizationPda);
      console.log("Owner member PDA:", chain.ownerMemberPda);
      console.log("Observed commitment:", chain.observedCommitment);
      console.log("Observed slot:", chain.observedSlot);
      console.log();
      console.log("BACKEND DEVNET ORGANIZATION INITIALIZATION PASSED");

      return;
    }

    if (status !== "provisioning") {
      throw new Error(
        `Organization is ${status}, not active. Inspect the submission outcome before creating another attempt.`
      );
    }

    await delay(3_000);
  }

  throw new Error(
    "Activation wait timed out. This does not prove transaction failure. Keep the recovery file and rerun the same command."
  );
}

async function main(): Promise<void> {
  if ((process.env.SOLANA_CLUSTER ?? "devnet") !== "devnet") {
    throw new Error("This script is restricted to Devnet");
  }

  const configuredProgramId = process.env.SOLANA_PROGRAM_ID;

  if (
    configuredProgramId !== undefined &&
    !new PublicKey(configuredProgramId).equals(PROGRAM_ID)
  ) {
    throw new Error("SOLANA_PROGRAM_ID does not match the client IDL");
  }

  const organizationId = requiredU64("ONBOARDING_ORG_ID");
  const ownerMemberId = requiredU64("ONBOARDING_OWNER_MEMBER_ID");

  const wallet = await loadLocalKeypair();
  const walletAddress = wallet.publicKey.toBase58();

  const context: AttemptContext = {
    apiOrigin: new URL(API_BASE_URL).origin,
    cluster: "devnet",
    programId: PROGRAM_ID.toBase58(),
    walletAddress,
    organizationId,
    ownerMemberId,
  };

  const filePath =
    process.env.ONBOARDING_STATE_PATH ??
    join(
      homedir(),
      ".local",
      "state",
      "solana-payout-platform",
      `organization-${organizationId}-initialization.json`
    );

  console.log("INITIALIZE EXISTING DEVNET ORGANIZATION");
  console.log("Organization ID:", organizationId);
  console.log("Owner member ID:", ownerMemberId);
  console.log("Wallet:", walletAddress);
  console.log("Recovery file:", filePath);

  let attempt = await loadAttempt(filePath, context);

  const api = new PayoutApiClient(API_BASE_URL);

  /*
   * Authenticate again on each execution.
   * We do not save bearer tokens in the recovery file.
   */
  const session = await api.authenticateWallet({
    walletAddress,
    signMessage: (message) => nacl.sign.detached(message, wallet.secretKey),
  });

  let reportStatus: "submitted" | "unknown" = "unknown";

  if (attempt === null) {
    const connection = new Connection(RPC_URL, "finalized");

    const genesisHash = await connection.getGenesisHash();

    if (genesisHash !== DEVNET_GENESIS_HASH) {
      throw new Error("Configured RPC is not Solana Devnet");
    }

    const programAccount = await connection.getAccountInfo(
      PROGRAM_ID,
      "finalized"
    );

    if (!programAccount?.executable) {
      throw new Error("Payout program is not executable on Devnet");
    }

    const detail = await api.getOrganization({
      accessToken: session.accessToken,
      organizationId,
    });

    if (
      detail.organization.status !== "draft" ||
      detail.chainAccount !== null
    ) {
      throw new Error(
        "Without a recovery file, initialization requires a draft with no chain projection"
      );
    }

    const organizationPda = findOrganizationPda(
      wallet.publicKey,
      new BN(organizationId, 10)
    );

    /*
     * An existing on-chain organization needs recovery/inspection,
     * not another initialization transaction.
     */
    if (
      (await connection.getAccountInfo(organizationPda, "finalized")) !== null
    ) {
      throw new Error(
        "Organization already exists on-chain. Recover its original submission instead of initializing again."
      );
    }

    /*
     * Build again now to obtain a fresh blockhash.
     * Do not reuse the preview transaction from the previous script.
     */
    const built = await buildInitializeOrganizationTransaction({
      connection,
      creator: wallet.publicKey,
      organizationId,
      ownerMemberId,
    });

    if (
      !Number.isSafeInteger(built.lastValidBlockHeight) ||
      built.lastValidBlockHeight < 0
    ) {
      throw new Error("RPC returned an invalid expiry height");
    }

    built.transaction.sign(wallet);

    const signedBytes = built.transaction.serialize();
    const signatureBytes = built.transaction.signature;

    if (signatureBytes === null || signatureBytes.length !== 64) {
      throw new Error("Signed transaction has no valid payer signature");
    }

    attempt = {
      ...context,
      version: 1,
      idempotencyKey: randomUUID(),
      transactionSignature: bs58.encode(signatureBytes),
      blockhash: built.blockhash,
      lastValidBlockHeight: built.lastValidBlockHeight,
    };

    /*
     * If saving fails, execution stops before broadcasting.
     */
    await saveAttempt(filePath, attempt);

    console.log("ATTEMPT SAVED BEFORE BROADCAST");

    try {
      const returnedSignature = await connection.sendRawTransaction(
        signedBytes,
        {
          skipPreflight: false,
          preflightCommitment: "finalized",
          maxRetries: 3,
        }
      );

      if (returnedSignature !== attempt.transactionSignature) {
        throw new Error(
          "RPC returned a signature different from the signed transaction"
        );
      }

      reportStatus = "submitted";
      console.log("RPC ACKNOWLEDGED SUBMISSION");
    } catch {
      /*
       * Conservatively treat send errors as an uncertain outcome.
       * We still report our locally known signature for reconciliation.
       */
      console.warn(
        "RPC acknowledgement was not obtained. Reporting the saved attempt as unknown."
      );
    }
  } else {
    /*
     * No transaction construction, signing, or broadcasting here.
     * The original attempt is the only one we report.
     */
    console.log("RESUMING SAVED ATTEMPT");
  }

  console.log("Idempotency key:", attempt.idempotencyKey);
  console.log("Transaction signature:", attempt.transactionSignature);
  console.log(
    "Explorer:",
    `https://explorer.solana.com/tx/${attempt.transactionSignature}?cluster=devnet`
  );

  const submission = await api.recordInitializationSubmission({
    accessToken: session.accessToken,
    organizationId,

    request: {
      idempotencyKey: attempt.idempotencyKey,
      transactionSignature: attempt.transactionSignature,
      lastValidBlockHeight: attempt.lastValidBlockHeight,
      submissionStatus: reportStatus,
    },
  });

  if (
    submission.organizationId !== attempt.organizationId ||
    submission.ownerMemberId !== attempt.ownerMemberId ||
    submission.idempotencyKey !== attempt.idempotencyKey ||
    submission.transactionSignature !== attempt.transactionSignature ||
    submission.lastValidBlockHeight !== attempt.lastValidBlockHeight
  ) {
    throw new Error("Recorded submission does not match the saved attempt");
  }

  console.log("Submission ID:", submission.submissionId);
  console.log("Submission status:", submission.submissionStatus);
  console.log("INITIALIZATION ATTEMPT RECORDED");

  if (
    submission.submissionStatus === "failed" ||
    submission.submissionStatus === "expired"
  ) {
    throw new Error(
      `Saved submission is ${submission.submissionStatus}. Inspect it before preparing another attempt.`
    );
  }

  await waitForActivation(api, session.accessToken, attempt);
}

main().catch((error: unknown) => {
  console.error("DEVNET INITIALIZATION DID NOT COMPLETE");

  if (error instanceof PayoutApiError) {
    console.error("HTTP status:", error.status);
    console.error("API error:", error.code);
    console.error(error.message);
  } else {
    const message =
      error instanceof Error ? error.message : "Unexpected failure";

    console.error(message.split(RPC_URL).join("[RPC URL redacted]"));
  }

  console.error(
    "Keep any saved recovery file. Do not delete it to force a new transaction."
  );

  process.exitCode = 1;
});
