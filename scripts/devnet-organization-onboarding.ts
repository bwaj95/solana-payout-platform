import { Connection, LAMPORTS_PER_SOL, PublicKey } from "@solana/web3.js";
import nacl from "tweetnacl";

import { PayoutApiClient, PayoutApiError } from "../clients/api/payout-api";
import { DEVNET_GENESIS_HASH, DEVNET_RPC_URL } from "../clients/solana/network";
import { PROGRAM_ID } from "../clients/solana/program";
import { readDevnetScriptConfig } from "./lib/devnet-config";
import { loadLocalKeypair } from "./lib/load-local-keypair";
import { buildInitializeOrganizationTransaction } from "../clients/solana/initialize-organization";

const {
  apiBaseUrl: API_BASE_URL,
  rpcUrl: RPC_URL,
} = readDevnetScriptConfig();

function validateConfiguration(): void {
  let cluster = process.env.SOLANA_CLUSTER ?? "devnet";

  if (!cluster || cluster !== "devnet") {
    throw new Error("This onboarding script is restricted to Solana Devnet");
  }

  let configuredProgramId = process.env.SOLANA_PROGRAM_ID;

  if (
    configuredProgramId !== undefined &&
    !new PublicKey(configuredProgramId).equals(PROGRAM_ID)
  ) {
    throw new Error(
      "SOLANA_PROGRAM_ID does not match the program address in the client IDL"
    );
  }
}

async function verifyDevnetDeployment(connection: Connection): Promise<void> {
  const genesisHash = await connection.getGenesisHash();

  if (genesisHash !== DEVNET_GENESIS_HASH) {
    throw new Error(
      `Configured RPC is not Solana Devnet. Genesis hash: ${genesisHash}`
    );
  }

  let programAccount = await connection.getAccountInfo(PROGRAM_ID, "finalized");

  if (programAccount === null || !programAccount.executable) {
    throw new Error(
      "The configured payout program is not executable on Devnet"
    );
  }
}

async function main(): Promise<void> {
  validateConfiguration();

  const connection = new Connection(RPC_URL, "finalized");

  const wallet = await loadLocalKeypair();
  const walletAddress = wallet.publicKey.toBase58();

  const api = new PayoutApiClient(API_BASE_URL);

  console.log("DEVNET ORGANIZATION ONBOARDING");
  console.log("Checkpoint: draft creation and transaction building");
  console.log();

  /*
   * Print the RPC hostname, not the complete URL.
   * Provider URLs can contain API keys.
   */
  console.log("API origin:", new URL(API_BASE_URL).origin);
  console.log("RPC host:", new URL(RPC_URL).hostname);
  console.log("Program:", PROGRAM_ID.toBase58());
  console.log("Wallet:", walletAddress);

  await verifyDevnetDeployment(connection);

  console.log("DEVNET DEPLOYMENT VERIFIED");

  const balance = await connection.getBalance(wallet.publicKey, "finalized");

  console.log("Wallet balance:", `${balance / LAMPORTS_PER_SOL} Devnet SOL`);

  /*
   * The API client handles:
   *
   * 1. Requesting a challenge.
   * 2. Asking this callback to sign its exact message.
   * 3. Sending the signature for verification.
   * 4. Returning the authenticated session.
   *
   * The private key stays here in the local Node process.
   * Only the message signature is sent to the backend.
   */
  const session = await api.authenticateWallet({
    walletAddress,

    signMessage: (message) => nacl.sign.detached(message, wallet.secretKey),
  });

  console.log("Authenticated wallet:", session.walletAddress);
  console.log("Session ID:", session.sessionId);
  console.log("Session expires:", session.expiresAt);

  /*
   * Never print or persist the bearer token in our demonstration log.
   */
  console.log();
  console.log("STARTUP AND WALLET AUTHENTICATION PASSED");

  /*
   * Create the application Organization and its initial Owner Member.
   *
   * The backend:
   * - obtains the owner's wallet from the authenticated session;
   * - allocates both IDs;
   * - inserts both records in one PostgreSQL transaction;
   * - leaves both records in draft.
   *
   * This API request does not create any Solana accounts.
   */
  const createdOrganization = await api.createOrganization({
    accessToken: session.accessToken,
    request: {
      name: `Organization Onborading ${Date.now()}`,
      ownerDisplayName: `Onnoarding Owner`,
    },
  });

  const { organization, ownerMember } = createdOrganization;

  if (ownerMember.organizationId !== organization.organizationId) {
    throw new Error("Created owner member belongs to a different organization");
  }

  if (ownerMember.requestedAuthorizedWallet !== walletAddress) {
    throw new Error(
      "Created owner wallet does not match the authenticated wallet"
    );
  }

  if (
    organization.status !== "draft" ||
    ownerMember.lifecycleStatus !== "draft"
  ) {
    throw new Error("New organization and owner member must both be drafts");
  }

  console.log();
  console.log("DATABASE DRAFTS CREATED");
  console.log("Organization ID:", organization.organizationId);
  console.log("Organization status:", organization.status);
  console.log("Owner member ID:", ownerMember.memberId);
  console.log("Owner member status:", ownerMember.lifecycleStatus);
  console.log("Owner wallet:", ownerMember.requestedAuthorizedWallet);

  /*
   * Exercise the protected detail endpoint using the same session.
   *
   * The bootstrap owner should be allowed to read its draft.
   * There should not be a chain projection yet.
   */
  const detail = await api.getOrganization({
    accessToken: session.accessToken,
    organizationId: organization.organizationId,
  });

  if (detail.organization.organizationId !== organization.organizationId) {
    throw new Error(
      "Organization detail endpoint returned a different organization"
    );
  }

  if (detail.organization.status !== "draft") {
    throw new Error("Organization should still be a draft before submission");
  }

  if (detail.chainAccount !== null) {
    throw new Error(
      "New draft unexpectedly has an organization chain projection"
    );
  }

  console.log("AUTHENTICATED DRAFT READ PASSED");

  /*
   * Use the database-issued IDs exactly as returned.
   *
   * Do not generate replacement IDs or convert these strings to Number:
   * they become the u64 arguments and PDA seeds on Solana.
   */

  const built = await buildInitializeOrganizationTransaction({
    connection,
    creator: wallet.publicKey,
    organizationId: organization.organizationId,
    ownerMemberId: ownerMember.memberId,
  });

  console.log();
  console.log("UNSIGNED INITIALIZATION TRANSACTION BUILT");
  console.log("Organization PDA:", built.pdas.organization.toBase58());
  console.log("Owner member PDA:", built.pdas.ownerMember.toBase58());
  console.log(
    "Owner member wallet PDA:",
    built.pdas.ownerMemberWallet.toBase58()
  );
  console.log("Instruction count:", built.transaction.instructions.length);
  console.log("Blockhash:", built.blockhash);
  console.log("Last valid block height:", built.lastValidBlockHeight);

  console.log();
  console.log("DRAFT CREATION AND TRANSACTION BUILDING PASSED");
  console.log("No Solana transaction signed or submitted.");
}

main().catch((error: unknown) => {
  if (error instanceof PayoutApiError) {
    console.error("HTTP status:", error.status);
    console.error("API error:", error.code);
    console.error(error.message);
  } else {
    const message =
      error instanceof Error ? error.message : "Unexpected failure";

    /*
     * Avoid exposing the configured RPC URL if an error includes it.
     */
    console.error(message.split(RPC_URL).join("[RPC URL redacted]"));
  }

  process.exit(1);
});
