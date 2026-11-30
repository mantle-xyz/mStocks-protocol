// Compliance admin: names the custody wallet, the only owner a clawback may pay into (Core's
// set_custody); changing it is the same decision. The wallet defaults to the config's
// compliance.custody; a Squads multisig is stored as its vault, which holds its tokens. A keypair
// compliance admin signs and sends (devnet / local); for its Squads multisig (mainnet) the action is
// printed for the Squads app, the vault paying the account's rent.
//   tsx scripts/set-custody.ts [--compliance-admin <keypair.json|squads multisig>] [--owner <wallet|squads multisig>]
//     [--payer <keypair>]
import { adminAddress, optionalPayer, resolveAdmin, sendOrPrint, signerAddress } from "./lib/admin.ts";
import { setting } from "./lib/config.ts";
import { configPda, coreInstruction, custodyPda, encodePubkey, fetchCustodyOwner } from "./lib/core.ts";
import { parseArgs } from "./lib/env.ts";

const args = parseArgs(["compliance-admin", "owner", "payer"]);
const complianceAdmin = await resolveAdmin(setting(args["compliance-admin"], "admins.compliance_admin", "compliance-admin"));
const payer = await optionalPayer(args.payer, complianceAdmin);
const owner = await signerAddress(setting(args.owner, "compliance.custody", "owner"));

const current = await fetchCustodyOwner();
if (current === owner) {
  console.log(`custody wallet is already ${owner}`);
  process.exit(0);
}
console.log(`custody wallet: ${current ?? "not set"} → ${owner}`);
const ix = coreInstruction(
  "set_custody",
  {
    // In a Squads proposal only the vault signs, so it also pays the rent.
    payer: typeof complianceAdmin === "string" ? complianceAdmin : (payer ?? complianceAdmin),
    compliance_admin: complianceAdmin,
    config: await configPda(),
    custody: await custodyPda(),
  },
  encodePubkey(owner),
);
await sendOrPrint(payer, complianceAdmin, ix, `set_custody ${owner} (compliance admin ${adminAddress(complianceAdmin)})`);
