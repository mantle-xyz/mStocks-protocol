// Final step of TD §6 on its own (ccip-register.ts includes it): the admin, the mint's authority
// since registration, hands it to the 1-of-2 Token-2022 multisig of the CCIP pool signer and the
// admin's vault: the last entry of the pool's frozen lookup table, where the pool finds it. Refused
// unless the supply is still zero: Core registered the mint at zero and only the admin could mint
// since, so anything else is tokens nobody locked on Mantle. A keypair admin signs and sends
// (devnet / local); for a Squads multisig the action is printed for the Squads app.
//   tsx scripts/handoff-mint-authority.ts --mint <mint> [--admin <keypair.json|squads multisig>]
//     [--payer <keypair>] [--pool-program <id>]
import { address, fetchEncodedAccount } from "@solana/kit";
import { AuthorityType, getMintDecoder, getSetAuthorityInstruction } from "@solana-program/token-2022";
import { adminAddress, optionalPayer, resolveAdmin, sendOrPrint, signerFor } from "./lib/admin.ts";
import { SYSTEM_PROGRAM, ccipAccounts, lookupTableAddresses, lookupTableAuthority, mintAuthorityMultisigProblem, registryState } from "./lib/ccip.ts";
import { setting } from "./lib/config.ts";
import { parseArgs, required, rpc, withRetry } from "./lib/env.ts";

const args = parseArgs(["mint", "admin", "payer", "pool-program"]);
const mint = address(required(args, "mint"));
const admin = await resolveAdmin(setting(args.admin, "admins.admin", "admin"));
const adminKey = adminAddress(admin);
const payer = await optionalPayer(args.payer, admin);
// CCIP's shared BurnMint token pool program (the same id on mainnet and devnet) unless --pool-program.
const a = await ccipAccounts(mint, { poolProgram: args["pool-program"] });

// The multisig: the last entry of the pool's lookup table, which must be frozen.
const registry = await registryState(a);
if (!registry || registry.lookupTable === SYSTEM_PROGRAM)
  throw new Error(`mint ${mint} has no CCIP lookup table yet: run ccip-register.ts first`);
if ((await lookupTableAuthority(registry.lookupTable)) !== null)
  throw new Error(`lookup table ${registry.lookupTable} is not frozen: its authority could close it`);
const entries = await lookupTableAddresses(registry.lookupTable);
const multisig = entries[entries.length - 1];
const problem = await mintAuthorityMultisigProblem(multisig, a.poolSigner, adminKey);
if (problem) throw new Error(`the lookup table's last entry: ${problem}`);
console.log(`pool signer ${a.poolSigner}\nmultisig    ${multisig} (1 of: pool signer, admin ${adminKey})`);

const acc = await withRetry(() => fetchEncodedAccount(rpc, mint));
if (!acc.exists) throw new Error(`mint ${mint} not found`);
const m = getMintDecoder().decode(acc.data);
const holder = m.mintAuthority.__option === "Some" ? m.mintAuthority.value : null;
if (holder === multisig) {
  console.log("the multisig already holds the mint authority");
  process.exit(0);
}
if (holder !== adminKey) throw new Error(`mint authority is ${holder}, not the admin ${adminKey}`);
if (m.supply !== 0n) throw new Error(`mint ${mint} has supply ${m.supply}: refusing to hand over the mint authority`);

await sendOrPrint(payer, admin, [
  getSetAuthorityInstruction({ owned: mint, owner: signerFor(admin), authorityType: AuthorityType.MintTokens, newAuthority: multisig }),
], `mint authority → multisig ${multisig} (admin ${adminKey})`);
