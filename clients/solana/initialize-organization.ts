import { BN } from "@anchor-lang/core";
import {
  Connection,
  PublicKey,
  SystemProgram,
  Transaction,
} from "@solana/web3.js";

import {
  findMemberPda,
  findMemberWalletPda,
  findOrganizationPda,
} from "./pdas";
import { createProgram } from "./program";

export type OrganizationInitializationPdas = {
  organization: PublicKey;
  ownerMember: PublicKey;
  ownerMemberWallet: PublicKey;
};

export type BuildInitializeOrganizationTransactionInput = {
  connection: Connection;
  creator: PublicKey;
  organizationId: string;
  ownerMemberId: string;
};

export type BuildInitializeOrganizationTransactionOutput = {
  transaction: Transaction;
  pdas: OrganizationInitializationPdas;
  blockhash: string;
  lastValidBlockHeight: number;
};

/*
 * Database IDs arrive as decimal strings.
 *
 * Convert directly to BN instead of passing through JavaScript Number,
 * which cannot precisely represent every u64.
 *
 * Accept canonical decimal strings only, including "0".
 */
function parseU64(value: string, fieldName: string): BN {
  if (typeof value !== "string" || !/^(0|[1-9][0-9]{0,19})$/.test(value)) {
    throw new Error(`${fieldName} must be an unsigned decimal integer string`);
  }

  const parsed = new BN(value, 10);

  if (parsed.bitLength() > 64) {
    throw new Error(`${fieldName} exceeds the u64 range`);
  }

  return parsed;
}

/*
 * Build an unsigned initialize_organization transaction.
 *
 * Responsibilities:
 * - Validate the two numeric identifiers.
 * - Derive the three PDA addresses.
 * - Build the Anchor instruction.
 * - Attach a recent blockhash and set the fee payer.
 *
 * This function does NOT:
 * - Authenticate with the API.
 * - Access private keys.
 * - Sign or submit the transaction.
 * - Create accounts or change database records.
 */
export async function buildInitializeOrganizationTransaction(
  input: BuildInitializeOrganizationTransactionInput
): Promise<BuildInitializeOrganizationTransactionOutput> {
  let organizationId = parseU64(input.organizationId, "organizationId");
  let ownerMemberId = parseU64(input.ownerMemberId, "ownerMemberId");

  let organization = findOrganizationPda(input.creator, organizationId);
  const pdas: OrganizationInitializationPdas = {
    organization,
    ownerMember: findMemberPda(organization, ownerMemberId),
    ownerMemberWallet: findMemberWalletPda(organization, input.creator),
  };

  const program = createProgram(input.connection);

  const instruction = await program.methods
    .initializeOrganization(organizationId, ownerMemberId)
    .accountsStrict({
      creator: input.creator,
      organization: pdas.organization,
      ownerMember: pdas.ownerMember,
      ownerMemberWallet: pdas.ownerMemberWallet,
      systemProgram: SystemProgram.programId,
    })
    .instruction();

  const { blockhash, lastValidBlockHeight } =
    await input.connection.getLatestBlockhash("finalized");

  const transaction = new Transaction({
    feePayer: input.creator,
    blockhash,
    lastValidBlockHeight,
  }).add(instruction);

  return {
    transaction,
    pdas,
    blockhash,
    lastValidBlockHeight,
  } as BuildInitializeOrganizationTransactionOutput;
}
