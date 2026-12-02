import assert from "node:assert/strict";
import { test } from "node:test";

import { Connection, PublicKey, SystemProgram } from "@solana/web3.js";

import { buildInitializeOrganizationTransaction } from "../initialize-organization";
import { PROGRAM_ID } from "../program";

/*
 * Fixed test values make failures reproducible.
 *
 * These are only public-key-shaped values. We do not load a wallet,
 * use a private key, or submit anything to Solana.
 */
const CREATOR = new PublicKey(new Uint8Array(32).fill(7));

const TEST_BLOCKHASH = new PublicKey(new Uint8Array(32).fill(9)).toBase58();

const TEST_LAST_VALID_BLOCK_HEIGHT = 123_456;

const INITIALIZE_ORGANIZATION_DISCRIMINATOR = Buffer.from([
  21, 20, 253, 138, 250, 160, 119, 87,
]);

/*
 * Keep the real Connection object, but replace its blockhash method
 * with a local function.
 *
 * The builder still runs the real Anchor instruction construction.
 * Only the external RPC lookup is replaced.
 */
function createConnectionStub() {
  const connection = new Connection("http://127.0.0.1:1", "finalized");

  let requestCount = 0;

  connection.getLatestBlockhash = async (commitment) => {
    requestCount += 1;

    assert.equal(commitment, "finalized");

    return {
      blockhash: TEST_BLOCKHASH,
      lastValidBlockHeight: TEST_LAST_VALID_BLOCK_HEIGHT,
    };
  };

  return {
    connection,
    getRequestCount: () => requestCount,
  };
}

test("builds the expected unsigned initialization transaction", async () => {
  const rpc = createConnectionStub();

  const output = await buildInitializeOrganizationTransaction({
    connection: rpc.connection,
    creator: CREATOR,
    organizationId: "42",
    ownerMemberId: "7",
  });

  /*
   * Derive the expected addresses directly from the protocol's seeds.
   *
   * We deliberately do not call the application's PDA helpers here.
   * Otherwise, a mistake shared by the builder and those helpers could
   * produce the same wrong result on both sides of the assertion.
   */
  const organizationIdBytes = Buffer.alloc(8);
  organizationIdBytes.writeBigUInt64LE(42n);

  const ownerMemberIdBytes = Buffer.alloc(8);
  ownerMemberIdBytes.writeBigUInt64LE(7n);

  const [expectedOrganization] = PublicKey.findProgramAddressSync(
    [Buffer.from("organization"), CREATOR.toBuffer(), organizationIdBytes],
    PROGRAM_ID
  );

  const [expectedOwnerMember] = PublicKey.findProgramAddressSync(
    [
      Buffer.from("member"),
      expectedOrganization.toBuffer(),
      ownerMemberIdBytes,
    ],
    PROGRAM_ID
  );

  const [expectedOwnerMemberWallet] = PublicKey.findProgramAddressSync(
    [
      Buffer.from("member_wallet"),
      expectedOrganization.toBuffer(),
      CREATOR.toBuffer(),
    ],
    PROGRAM_ID
  );

  assert.equal(
    output.pdas.organization.toBase58(),
    expectedOrganization.toBase58()
  );

  assert.equal(
    output.pdas.ownerMember.toBase58(),
    expectedOwnerMember.toBase58()
  );

  assert.equal(
    output.pdas.ownerMemberWallet.toBase58(),
    expectedOwnerMemberWallet.toBase58()
  );

  const transaction = output.transaction;

  assert.equal(transaction.feePayer?.toBase58(), CREATOR.toBase58());

  assert.equal(transaction.recentBlockhash, TEST_BLOCKHASH);

  assert.equal(transaction.lastValidBlockHeight, TEST_LAST_VALID_BLOCK_HEIGHT);

  assert.equal(output.blockhash, TEST_BLOCKHASH);

  assert.equal(output.lastValidBlockHeight, TEST_LAST_VALID_BLOCK_HEIGHT);

  assert.equal(rpc.getRequestCount(), 1);

  /*
   * Building must not sign the transaction.
   * Signing belongs to the caller's wallet.
   */
  assert.equal(transaction.signature, null);
  assert.equal(transaction.signatures.length, 0);

  assert.equal(transaction.instructions.length, 1);

  const instruction = transaction.instructions[0];

  assert.equal(instruction.programId.toBase58(), PROGRAM_ID.toBase58());

  /*
   * Anchor expects accounts in a specific order, with the correct
   * signer and writable permissions.
   */
  const actualAccounts = instruction.keys.map((account) => ({
    address: account.pubkey.toBase58(),
    isSigner: account.isSigner,
    isWritable: account.isWritable,
  }));

  assert.deepEqual(actualAccounts, [
    {
      address: CREATOR.toBase58(),
      isSigner: true,
      isWritable: true,
    },
    {
      address: expectedOrganization.toBase58(),
      isSigner: false,
      isWritable: true,
    },
    {
      address: expectedOwnerMember.toBase58(),
      isSigner: false,
      isWritable: true,
    },
    {
      address: expectedOwnerMemberWallet.toBase58(),
      isSigner: false,
      isWritable: true,
    },
    {
      address: SystemProgram.programId.toBase58(),
      isSigner: false,
      isWritable: false,
    },
  ]);

  /*
   * Instruction data:
   *
   * bytes  0..8  : Anchor instruction discriminator
   * bytes  8..16 : organization_id, little-endian u64
   * bytes 16..24 : owner_member_id, little-endian u64
   */
  assert.equal(instruction.data.length, 24);

  assert.deepEqual(
    instruction.data.subarray(0, 8),
    INITIALIZE_ORGANIZATION_DISCRIMINATOR
  );

  assert.equal(instruction.data.readBigUInt64LE(8), 42n);
  assert.equal(instruction.data.readBigUInt64LE(16), 7n);
});

test("preserves both u64 boundaries without losing precision", async () => {
  const boundaries = ["0", "18446744073709551615"];

  for (const value of boundaries) {
    const rpc = createConnectionStub();

    const output = await buildInitializeOrganizationTransaction({
      connection: rpc.connection,
      creator: CREATOR,
      organizationId: value,
      ownerMemberId: value,
    });

    const data = output.transaction.instructions[0].data;

    /*
     * Compare using bigint, not Number.
     *
     * Converting the maximum u64 to a JavaScript Number would lose
     * precision before we even performed the assertion.
     */
    assert.equal(data.readBigUInt64LE(8), BigInt(value));
    assert.equal(data.readBigUInt64LE(16), BigInt(value));

    assert.equal(rpc.getRequestCount(), 1);
  }
});

const INVALID_IDS = [
  "",
  "-1",
  "+1",
  "1.5",
  "1e3",
  "01",
  " 1",
  "1 ",
  "18446744073709551616",
];

test("rejects invalid organization IDs before requesting a blockhash", async () => {
  const rpc = createConnectionStub();

  for (const organizationId of INVALID_IDS) {
    await assert.rejects(
      () =>
        buildInitializeOrganizationTransaction({
          connection: rpc.connection,
          creator: CREATOR,
          organizationId,
          ownerMemberId: "7",
        }),
      /organizationId/,
      `Expected organizationId=${JSON.stringify(organizationId)} to fail`
    );
  }

  assert.equal(rpc.getRequestCount(), 0);
});

test("rejects invalid owner member IDs before requesting a blockhash", async () => {
  const rpc = createConnectionStub();

  for (const ownerMemberId of INVALID_IDS) {
    await assert.rejects(
      () =>
        buildInitializeOrganizationTransaction({
          connection: rpc.connection,
          creator: CREATOR,
          organizationId: "42",
          ownerMemberId,
        }),
      /ownerMemberId/,
      `Expected ownerMemberId=${JSON.stringify(ownerMemberId)} to fail`
    );
  }

  assert.equal(rpc.getRequestCount(), 0);
});

test("propagates a blockhash lookup failure to the caller", async () => {
  const rpc = createConnectionStub();

  const rpcFailure = new Error("RPC temporarily unavailable");

  rpc.connection.getLatestBlockhash = async () => {
    throw rpcFailure;
  };

  /*
   * The builder should reject with the original error.
   *
   * It must not swallow the failure or return an incomplete transaction.
   * This also demonstrates why a catch-and-rethrow block is unnecessary.
   */
  await assert.rejects(
    () =>
      buildInitializeOrganizationTransaction({
        connection: rpc.connection,
        creator: CREATOR,
        organizationId: "42",
        ownerMemberId: "7",
      }),
    (error: unknown) => error === rpcFailure
  );
});
