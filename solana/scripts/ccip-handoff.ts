// Hands a mint's CCIP administration to another holder, e.g. a new admin multisig: the router's token
// admin for this mint, which can repoint the mint at another pool, and the BurnMint pool's owner,
// which configures remote chains and rate limits. ccip-register.ts makes the admin both, so this is
// needed only to move them. Both are two-step:
//   1. the current holder (--authority, by default the config's admin) proposes the new holder;
//   2. the new holder (--to) accepts.
// Each step is signed and sent when its signer is a keypair file (devnet / local), and printed as a
// base58 transaction message for the Squads app when it is a Squads multisig (mainnet): execute the
// proposal, then re-run for the next step. Steps already done on chain are left out.
// The mint authority multisig is not changed: its members (the pool signer and the admin's vault
// at registration) are fixed, so the old admin's vault can still mint until the mint is repointed
// at a new multisig and lookup table (TD §6).
//   tsx scripts/ccip-handoff.ts --mint <mint> --to <keypair.json|squads multisig>
//     [--authority <keypair.json|squads multisig>] [--payer <keypair>] [--router <id>] [--pool-program <id>]
import { address } from "@solana/kit";
import { adminAddress, optionalPayer, resolveAdmin, sendOrPrint } from "./lib/admin.ts";
import { ccipAccounts, handoffAccepts, handoffProposals, poolOwnership, registryState } from "./lib/ccip.ts";
import { setting } from "./lib/config.ts";
import { parseArgs, required } from "./lib/env.ts";

const args = parseArgs(["authority", "mint", "to", "payer", "router", "pool-program"]);
const authority = await resolveAdmin(setting(args.authority, "admins.admin", "authority"));
const mint = address(required(args, "mint"));
const target = await resolveAdmin(required(args, "to"));
const targetAddress = adminAddress(target);
if (targetAddress === adminAddress(authority)) throw new Error(`--to is the current holder ${targetAddress}`);
const a = await ccipAccounts(mint, { router: args.router, poolProgram: args["pool-program"] });

async function state() {
  const [reg, pool] = await Promise.all([registryState(a), poolOwnership(a)]);
  if (!reg || !pool) throw new Error(`mint ${mint} has no CCIP registration or pool; run ccip-register.ts first`);
  console.log(`  now: token admin ${reg.admin} (pending ${reg.pending}); pool owner ${pool.owner} (proposed ${pool.proposed})`);
  return { reg, pool };
}

console.log(`mint ${mint}: hand CCIP token admin and pool ownership from ${adminAddress(authority)} to ${targetAddress}`);
let { reg, pool } = await state();

// 1. Proposals by the current holder.
const proposals = handoffProposals(a, authority, targetAddress, reg, pool);
if (proposals.length) {
  await sendOrPrint(await optionalPayer(args.payer, authority), authority, proposals, "propose");
  if (typeof authority === "string") {
    console.log("next: execute the proposal above, then re-run for the acceptance");
    process.exit(0);
  }
  ({ reg, pool } = await state());
} else console.log("propose: nothing to do");

// 2. Acceptance by the new holder.
const accepts = handoffAccepts(a, target, reg, pool);
const accepting = accepts.map((i) => (i.programAddress === a.router ? "token admin" : "pool owner")).join(" + ");
if (accepts.length) await sendOrPrint(await optionalPayer(args.payer, target), target, accepts, `accept (${accepting})`);
else console.log("accept: nothing to do");

({ reg, pool } = await state());
if (typeof target !== "string" && (reg.admin !== targetAddress || pool.owner !== targetAddress))
  throw new Error("handoff incomplete");
