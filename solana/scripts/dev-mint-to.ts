// Local/devnet only: mints to a wallet's ATA while the admin still holds the mint authority, i.e.
// between registration and the CCIP handoff. On mainnet only the CCIP pool mints.
// --mint-authority is the admin: a keypair signs and sends; a Squads multisig gets the action printed
// for the Squads app (its vault pays the ATA's rent).
//   tsx scripts/dev-mint-to.ts [--mint-authority <keypair.json|squads multisig>] [--payer <keypair>]
//     --mint <mint> --owner <wallet> --amount <raw>
import { address, type Instruction } from "@solana/kit";
import {
  findAssociatedTokenPda,
  getCreateAssociatedTokenIdempotentInstruction,
  getMintToCheckedInstruction,
} from "@solana-program/token-2022";
import { adminAddress, optionalPayer, resolveAdmin, sendOrPrint, signerFor } from "./lib/admin.ts";
import { setting } from "./lib/config.ts";
import { TOKEN_2022_PROGRAM_ID } from "./lib/core.ts";
import { parseArgs, required } from "./lib/env.ts";

const args = parseArgs(["mint-authority", "payer", "mint", "owner", "amount"]);
const mintAuthority = await resolveAdmin(setting(args["mint-authority"], "admins.admin", "mint-authority"));
const payer = await optionalPayer(args.payer, mintAuthority);
const mint = address(required(args, "mint"));
const owner = address(required(args, "owner"));
const amount = BigInt(required(args, "amount"));

const signer = signerFor(mintAuthority);
const [ata] = await findAssociatedTokenPda({ owner, mint, tokenProgram: TOKEN_2022_PROGRAM_ID });
const ixs: Instruction[] = [getCreateAssociatedTokenIdempotentInstruction({ payer: payer ?? signer, ata, owner, mint, tokenProgram: TOKEN_2022_PROGRAM_ID })];
if (amount > 0n) ixs.push(getMintToCheckedInstruction({ mint, token: ata, mintAuthority: signer, amount, decimals: 9 }));
await sendOrPrint(payer, mintAuthority, ixs, `mint ${amount} to ${ata} (mint authority ${adminAddress(mintAuthority)})`);
console.log(`ata: ${ata}`);
