// TD §6 step 6: registers a Core mint with CCIP using the shared BurnMint token pool, for one remote
// (EVM) chain, and hands the mint authority to the pool's multisig. Core registers a mint only while
// its mint authority is the admin (the admin multisig's vault), so no single key can ever mint; the
// admin, as the mint authority, self-registers the mint with CCIP and so becomes its token admin and
// pool owner.
//   1. The payer (any key; it holds nothing afterwards), one transaction each:
//      a. the 1-of-2 Token-2022 multisig of the pool signer and the admin (the mint authority from
//         the handoff on; lib/ccip.ts) and the pool signer's token account;
//      b. the pool's address lookup table, created, filled and frozen in one transaction, so the
//         payer can never change or close it. The multisig is its last entry: the pool finds it there.
//   2. The admin, in two parts executed in order: (1) token admin (propose + accept) and the pool;
//      (2) the remote chain (token, pool, decimals) and its rate limits, set_pool, then, with the
//      supply still zero, the mint authority → the multisig. All of it in one Squads vault
//      transaction needs about 208,000 compute units, over the 200,000 an execution gets by default.
//      A keypair admin signs and sends (devnet / local); for a Squads multisig each part is printed
//      as a base58 transaction message for the Squads app: import both, approve them, and after the
//      time lock execute part 1, then part 2. The vault pays the rent of the registry, pool and
//      remote chain accounts, so keep a little SOL in it.
// Steps already done on chain are left out, so it can be re-run after a failure or after each
// executed proposal. Until set_pool has executed, a re-run needs --lookup-table with the table of the
// earlier run (printed by it), which the printed proposals use; once the multisig exists the script
// refuses to create a second table unless --new-lookup-table (an earlier run that stopped before
// creating one).
//   NETWORK=mainnet tsx scripts/ccip-register.ts --payer <keypair> --mint <mint>
//     --remote-token <0x..> --remote-pool <0x..> [--remote-selector <u64>] [--remote-decimals 18]
//     [--rate-capacity <units> --rate-per-second <units> | --no-rate-limit]
//        (one of them is required when the remote chain is first configured; a re-run without
//        either leaves the rate limits as they are)
//     [--admin <keypair.json|squads multisig>] [--lookup-table <address> | --new-lookup-table]
//     [--router <id>] [--pool-program <id>] [--fee-quoter <id>]
// --admin defaults to the config's admin, --remote-selector to the config's Mantle selector, the
// program ids to CCIP's (the same on devnet and mainnet).
import {
  AccountRole,
  address,
  fetchEncodedAccount,
  getAddressEncoder,
  getProgramDerivedAddress,
  type Address,
  type Instruction,
} from "@solana/kit";
import {
  AuthorityType,
  getCreateAssociatedTokenIdempotentInstruction,
  getMintDecoder,
  getSetAuthorityInstruction,
} from "@solana-program/token-2022";
import { adminAddress, resolveAdmin, sendOrPrintBatches, signerFor } from "./lib/admin.ts";
import {
  ALT_PROGRAM,
  SYSTEM_PROGRAM,
  accountData,
  anchorIx,
  ccipAccounts,
  chainConfigPda,
  createMintAuthorityMultisigIxs,
  freezeLookupTableIx,
  lookupTableAddresses,
  lookupTableAuthority,
  mintAuthorityMultisig,
  mintAuthorityMultisigProblem,
  poolOwnership,
  registryState,
  type Meta,
} from "./lib/ccip.ts";
import { setting } from "./lib/config.ts";
import { TOKEN_2022_PROGRAM_ID, concat, encodeEvmAddress, encodeU64 } from "./lib/core.ts";
import { loadKeypair, parseArgs, required, rpc, send, withRetry } from "./lib/env.ts";

const args = parseArgs(["payer", "mint", "remote-token", "remote-pool", "remote-selector", "remote-decimals", "rate-capacity", "rate-per-second", "no-rate-limit", "admin", "lookup-table", "new-lookup-table", "router", "pool-program", "fee-quoter"]);
const payer = await loadKeypair(required(args, "payer"));
const mint = address(required(args, "mint"));
const resolved = await resolveAdmin(setting(args.admin, "admins.admin", "admin"));
// The same key loaded twice is two signer objects, which @solana/kit rejects in one transaction.
const admin = typeof resolved !== "string" && resolved.address === payer.address ? payer : resolved;
const adminKey = adminAddress(admin);
const remoteSelector = BigInt(setting(args["remote-selector"], "mantle.chain_selector", "remote-selector"));
const remoteToken = encodeEvmAddress(required(args, "remote-token"));
const remotePool = encodeEvmAddress(required(args, "remote-pool"));
const remoteDecimals = Number(args["remote-decimals"] ?? 18);
// Rate limits are set only when given: a re-run without them must not switch them off.
const rateLimit =
  args["no-rate-limit"] === "true"
    ? { enabled: false, capacity: 0n, rate: 0n }
    : args["rate-capacity"] !== undefined
      ? { enabled: true, capacity: BigInt(args["rate-capacity"]), rate: BigInt(required(args, "rate-per-second")) }
      : undefined;

const a = await ccipAccounts(mint, { router: args.router, poolProgram: args["pool-program"], feeQuoter: args["fee-quoter"] });
const chainConfig = await chainConfigPda(a, remoteSelector);
if (!rateLimit && (await accountData(chainConfig)) === null)
  throw new Error("the remote chain is not configured yet: set --rate-capacity and --rate-per-second, or --no-rate-limit");
const enc = getAddressEncoder();

// --- encoding ---
const u32 = (v: number) => {
  const b = new Uint8Array(4);
  new DataView(b.buffer).setUint32(0, v, true);
  return b;
};
const bytesVec = (b: Uint8Array) => concat(u32(b.length), b);
/** RemoteAddress { address: Vec<u8> } */
const remoteAddress = (b: Uint8Array) => bytesVec(b);
const rateLimitConfig = (c: NonNullable<typeof rateLimit>) => concat(Uint8Array.of(c.enabled ? 1 : 0), encodeU64(c.capacity), encodeU64(c.rate));
/** The remote EVM token is an ABI-style 32-byte left-padded address; remote EVM pools stay 20 bytes. */
const leftPad32 = (b: Uint8Array) => concat(new Uint8Array(32 - b.length), b);

async function mintState() {
  const acc = await withRetry(() => fetchEncodedAccount(rpc, mint));
  if (!acc.exists) throw new Error(`mint ${mint} not found`);
  const m = getMintDecoder().decode(acc.data);
  return { holder: m.mintAuthority.__option === "Some" ? m.mintAuthority.value : null, supply: m.supply };
}

console.log(`mint ${mint}\npool state ${a.poolState}\npool signer ${a.poolSigner}\npool token account ${a.poolAta}\nadmin ${adminKey}`);

// The lookup table: the registry's, else --lookup-table, else a new one. It lists exactly the
// accounts the router expects, in its order, then the mint authority multisig.
const reg0 = await registryState(a);
let table: Address | undefined =
  reg0 && reg0.lookupTable !== SYSTEM_PROGRAM ? reg0.lookupTable : args["lookup-table"] ? address(args["lookup-table"]) : undefined;
const routerEntries = (lut: Address) => [lut, a.tokenAdminRegistry, a.poolProgram, a.poolState, a.poolAta, a.poolSigner, TOKEN_2022_PROGRAM_ID, mint, a.feeBillingTokenConfig, a.externalPoolsSigner];
let multisig: Address;
if (table) {
  const entries = await lookupTableAddresses(table);
  const expected = routerEntries(table);
  if (entries.length !== expected.length + 1 || expected.some((e, i) => entries[i] !== e))
    throw new Error(`lookup table ${table} does not hold this mint's CCIP accounts and multisig`);
  multisig = entries[expected.length];
} else {
  multisig = await mintAuthorityMultisig(payer.address, mint);
  // The multisig and the table are created by consecutive transactions of the same run: a multisig
  // means a table exists too, and the proposals printed then point at it.
  if (args["new-lookup-table"] !== "true" && (await mintAuthorityMultisigProblem(multisig, a.poolSigner, adminKey)) === null)
    throw new Error(`the mint authority multisig ${multisig} exists, so an earlier run created a lookup table: pass its --lookup-table (printed by that run), or --new-lookup-table if that run stopped before creating one`);
}
console.log(`mint authority multisig ${multisig} (1 of: pool signer, admin ${adminKey})`);

// Core registered the mint with the admin as its mint authority; after the handoff it is the multisig.
const start = await mintState();
if (start.holder !== adminKey && start.holder !== multisig)
  throw new Error(`mint authority is ${start.holder}, neither the admin ${adminKey} nor the multisig ${multisig}`);

/** Sends the payer's instructions as one transaction, unless there are none. */
async function payerSends(label: string, ixs: Instruction[]) {
  if (!ixs.length) return console.log(`${label}: already done`);
  console.log(`${label}: ${await send(payer, ixs)}`);
}

// 1a. The multisig and the pool signer's token account.
await payerSends("payer: mint authority multisig and pool token account", [
  ...(table ? [] : await createMintAuthorityMultisigIxs(payer, mint, a.poolSigner, adminKey)),
  ...((await accountData(a.poolAta)) ? [] : [
    getCreateAssociatedTokenIdempotentInstruction({ payer, ata: a.poolAta, owner: a.poolSigner, mint, tokenProgram: TOKEN_2022_PROGRAM_ID }),
  ]),
]);
const multisigProblem = await mintAuthorityMultisigProblem(multisig, a.poolSigner, adminKey);
if (multisigProblem) throw new Error(multisigProblem);

// 1b. The lookup table, created, filled and frozen at once: its authority, the payer, could
// otherwise close it and stop every transfer of the mint.
if (!table) {
  const slot = await withRetry(() => rpc.getSlot({ commitment: "finalized" }).send());
  const [lut, bump] = await getProgramDerivedAddress({
    programAddress: ALT_PROGRAM,
    seeds: [new Uint8Array(enc.encode(payer.address)), encodeU64(slot)],
  });
  const entries = [...routerEntries(lut), multisig];
  const altMetas = [
    { address: lut, role: AccountRole.WRITABLE },
    { address: payer.address, role: AccountRole.READONLY_SIGNER, signer: payer },
    { address: payer.address, role: AccountRole.WRITABLE_SIGNER, signer: payer },
    { address: SYSTEM_PROGRAM, role: AccountRole.READONLY },
  ];
  const altIx = (variant: number, data: Uint8Array): Instruction => ({ programAddress: ALT_PROGRAM, accounts: altMetas, data: concat(u32(variant), data) });
  await payerSends(`payer: lookup table ${lut} (created, filled, frozen)`, [
    altIx(0, concat(encodeU64(slot), Uint8Array.of(bump))),
    altIx(2, concat(encodeU64(BigInt(entries.length)), ...entries.map((e) => new Uint8Array(enc.encode(e))))),
    freezeLookupTableIx(lut, payer),
  ]);
  table = lut;
  console.log(`  (a re-run before set_pool executes: --lookup-table ${lut})`);
} else if ((await lookupTableAuthority(table)) !== null) {
  throw new Error(`lookup table ${table} is not frozen: its authority could close it`);
}

// 2. The admin's steps, in order, in two parts (a Squads multisig executes its proposals in the printed order).
const reg = await registryState(a);
const pool = await poolOwnership(a);
const chainExists = (await accountData(chainConfig)) !== null;
if (reg && reg.admin !== adminKey && reg.pending !== adminKey) throw new Error(`token admin is ${reg.admin}, not the admin ${adminKey}`);
if (pool && pool.owner !== adminKey) throw new Error(`pool owner is ${pool.owner}, not the admin ${adminKey}`);
const tokenAdminMetas: Meta[] = [[a.routerConfig, "r"], [a.tokenAdminRegistry, "w"], [mint, "r"], [admin, "sw"]];
const chainArgs = concat(encodeU64(remoteSelector), new Uint8Array(enc.encode(mint)));
const chainMetas: Meta[] = [[a.poolState, "r"], [chainConfig, "w"], [admin, "sw"], [SYSTEM_PROGRAM, "r"]];
const steps: [string, Instruction[]][] = [
  ["propose token admin", reg ? [] : [
    anchorIx(a.router, "owner_propose_administrator", [...tokenAdminMetas, [SYSTEM_PROGRAM, "r"]], new Uint8Array(enc.encode(adminKey))),
  ]],
  ["accept token admin", !reg || (reg.admin !== adminKey && reg.pending === adminKey) ? [
    anchorIx(a.router, "accept_admin_role_token_admin_registry", tokenAdminMetas, new Uint8Array()),
  ] : []],
  ["initialize pool", pool ? [] : [
    anchorIx(a.poolProgram, "initialize",
      [[a.poolState, "w"], [mint, "r"], [admin, "sw"], [SYSTEM_PROGRAM, "r"], [a.poolProgram, "r"], [a.poolProgramData, "r"], [a.poolGlobalConfig, "r"]],
      new Uint8Array()),
  ]],
  ["remote chain config and pool address", chainExists ? [] : [
    anchorIx(a.poolProgram, "init_chain_remote_config", chainMetas,
      concat(chainArgs, u32(0), remoteAddress(leftPad32(remoteToken)), Uint8Array.of(remoteDecimals))),
    anchorIx(a.poolProgram, "append_remote_pool_addresses", chainMetas, concat(chainArgs, u32(1), remoteAddress(remotePool))),
  ]],
  [`rate limits (${!rateLimit ? "unchanged" : rateLimit.enabled ? `${rateLimit.capacity} cap, ${rateLimit.rate}/s` : "off"})`, rateLimit ? [
    anchorIx(a.poolProgram, "set_chain_rate_limit", chainMetas.slice(0, 3), concat(chainArgs, rateLimitConfig(rateLimit), rateLimitConfig(rateLimit))),
  ] : []],
  [`set_pool (lookup table ${table})`, reg?.lookupTable === table ? [] : [
    // Indexes 3 (pool state), 4 (pool token account) and 7 (mint) of the lookup table are writable.
    anchorIx(a.router, "set_pool", [...tokenAdminMetas.slice(0, 3), [table, "r"], [admin, "sw"]], bytesVec(Uint8Array.of(3, 4, 7))),
  ]],
];
if (start.holder === adminKey) {
  // Core registered the mint at zero supply and only the admin could mint since: anything else
  // means tokens nobody locked on Mantle.
  if (start.supply !== 0n) throw new Error(`mint ${mint} has supply ${start.supply}: refusing to hand over the mint authority`);
  steps.push([`mint authority → multisig ${multisig}`, [
    getSetAuthorityInstruction({ owned: mint, owner: signerFor(admin), authorityType: AuthorityType.MintTokens, newAuthority: multisig }),
  ]]);
}
for (const [name, ixs] of steps) console.log(`  admin: ${name}${ixs.length ? "" : ": already done"}`);
// Each part stays well within the default compute budget of a Squads execution (part 1 about
// 58,000 compute units in CCIP's programs, part 2 about 77,000, plus Squads' own).
const parts = ([
  ["CCIP registration", steps.slice(0, 3)],
  ["remote chain, set_pool, mint authority", steps.slice(3)],
] as const)
  .map(([name, part]) => [name, part.flatMap(([, ixs]) => ixs)] as const)
  .filter(([, ixs]) => ixs.length);
for (const [i, [name, ixs]] of parts.entries())
  await sendOrPrintBatches(payer, admin, ixs, `admin steps ${i + 1}/${parts.length} (${name})`);
if (!parts.length) console.log("admin steps: nothing to do");

const [r, p, m] = [await registryState(a), await poolOwnership(a), await mintState()];
console.log(`  now: token admin ${r?.admin ?? "-"} (pending ${r?.pending ?? "-"}); pool owner ${p?.owner ?? "-"}; lookup table ${r?.lookupTable ?? "-"}; mint authority ${m.holder}`);
console.log(m.holder === multisig ? "done" : typeof admin === "string" ? "next: the multisig members execute the proposals above in order; then re-run to confirm" : "done");
