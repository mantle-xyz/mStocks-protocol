// Admin-only: undoes a registration made in error (wrong mint, or the wrong Mantle token) so the
// mint can be registered again correctly. Core only allows it while the mint has zero supply and
// nobody but the admin can mint into it: its mint authority is the admin or none (the key holding it
// hands it to the admin, or removes it, first).
//   tsx scripts/unregister-mint.ts [--payer <keypair>] [--admin <keypair.json|squads multisig>] --mint <mint>
import { address, fetchEncodedAccount } from "@solana/kit";
import { getMintDecoder } from "@solana-program/token-2022";
import { adminAddress, optionalPayer, resolveAdmin, sendOrPrint } from "./lib/admin.ts";
import { setting } from "./lib/config.ts";
import { configPda, coreInstruction, encodeEvmAddress, mantleTokenOf, mantleTokenPda, mintStatePda } from "./lib/core.ts";
import { parseArgs, required, rpc, withRetry } from "./lib/env.ts";

const args = parseArgs(["admin", "payer", "mint"]);
const admin = await resolveAdmin(setting(args.admin, "admins.admin", "admin"));
const payer = await optionalPayer(args.payer, admin);
const mint = address(required(args, "mint"));

const token = await mantleTokenOf(mint);
if (!token) throw new Error(`mint ${mint} is not registered with Core`);
console.log(`mint ${mint} is registered for Mantle token ${token}`);
// Checked here too, so a Squads proposal is not created only to fail when it executes.
const acc = await withRetry(() => fetchEncodedAccount(rpc, mint));
if (!acc.exists) throw new Error(`mint ${mint} not found`);
const m = getMintDecoder().decode(acc.data);
const holder = m.mintAuthority.__option === "Some" ? m.mintAuthority.value : null;
if (m.supply !== 0n) throw new Error(`mint ${mint} has supply ${m.supply}: a mint with tokens stays registered`);
if (holder !== null && holder !== adminAddress(admin))
  throw new Error(`${holder} holds the mint authority, not the admin: it could still mint into the mint after it left Core (unless it is the CCIP pool's, the holder can hand it to the admin first)`);

const ix = coreInstruction(
  "unregister_mint",
  { admin, config: await configPda(), mint, mint_state: await mintStatePda(mint), mantle_index: await mantleTokenPda(encodeEvmAddress(token)) },
  new Uint8Array(),
);
await sendOrPrint(payer, admin, ix, `unregister_mint (admin ${adminAddress(admin)})`);
