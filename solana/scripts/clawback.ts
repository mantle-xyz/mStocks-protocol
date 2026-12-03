// Moves tokens out of a (blacklisted) account into custody as the permanent delegate. Signed by the
// compliance admin: a keypair signs and sends (devnet / local); for the Squads multisig (mainnet) the
// action is printed as a base58 transaction message for the Squads app. The source always ends frozen;
// freeze it first. Core pays only into a token account of the custody wallet named by set_custody
// (set-custody.ts): the destination defaults to the wallet's associated token account, created in
// the same transaction when missing.
//   tsx scripts/clawback.ts [--payer <keypair>] [--compliance-admin <keypair.json|squads multisig>] --mint <mint>
//     --source <token account> [--destination <custody token account>] --amount <raw>
import { address, fetchEncodedAccount, type Instruction } from "@solana/kit";
import { findAssociatedTokenPda, getCreateAssociatedTokenIdempotentInstruction, getTokenDecoder } from "@solana-program/token-2022";
import { adminAddress, optionalPayer, resolveAdmin, sendOrPrint, signerFor } from "./lib/admin.ts";
import { setting } from "./lib/config.ts";
import { TOKEN_2022_PROGRAM_ID, authorityPda, configPda, coreInstruction, custodyPda, encodeU64, fetchCustodyOwner, mintStatePda } from "./lib/core.ts";
import { parseArgs, required, rpc, withRetry } from "./lib/env.ts";

const args = parseArgs(["compliance-admin", "payer", "mint", "source", "destination", "amount"]);
const complianceAdmin = await resolveAdmin(setting(args["compliance-admin"], "admins.compliance_admin", "compliance-admin"));
const payer = await optionalPayer(args.payer, complianceAdmin);
const mint = address(required(args, "mint"));

const custody = await fetchCustodyOwner();
if (!custody) throw new Error("no custody wallet: the compliance admin sets it first (set-custody.ts)");
const [custodyAta] = await findAssociatedTokenPda({ owner: custody, mint, tokenProgram: TOKEN_2022_PROGRAM_ID });
const destination = args.destination ? address(args.destination) : custodyAta;
const ixs: Instruction[] = [];
const existing = await withRetry(() => fetchEncodedAccount(rpc, destination));
if (existing.exists) {
  const owner = getTokenDecoder().decode(existing.data).owner;
  if (owner !== custody) throw new Error(`destination ${destination} belongs to ${owner}, not the custody wallet ${custody}`);
} else if (destination === custodyAta) {
  ixs.push(getCreateAssociatedTokenIdempotentInstruction({ payer: payer ?? signerFor(complianceAdmin), ata: custodyAta, owner: custody, mint, tokenProgram: TOKEN_2022_PROGRAM_ID }));
} else throw new Error(`destination ${destination} does not exist`);
console.log(`custody wallet ${custody}: destination ${destination}`);

ixs.push(coreInstruction(
  "clawback",
  {
    compliance_admin: complianceAdmin,
    config: await configPda(),
    custody: await custodyPda(),
    mint,
    mint_state: await mintStatePda(mint),
    source: address(required(args, "source")),
    destination,
    authority: await authorityPda(),
  },
  encodeU64(BigInt(required(args, "amount"))),
));
await sendOrPrint(payer, complianceAdmin, ixs, `clawback (compliance admin ${adminAddress(complianceAdmin)})`);
