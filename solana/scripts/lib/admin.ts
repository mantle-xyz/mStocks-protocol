// Admin actions are signed by a Squads multisig on mainnet. An admin argument is one of:
//   <keypair.json>        signs and sends directly (devnet / local);
//   <multisig address>    a Squads v4 multisig: its vault (index 0) is the signer; the script prints
//                         the action as a base58 transaction message for the Squads app, where a
//                         member imports it and the members approve it with their Ledgers;
//   <any other address>   e.g. the vault itself: the same, printed for that address as signer.
import { address, createNoopSigner, type Address, type Instruction, type KeyPairSigner, type TransactionSigner } from "@solana/kit";
import { asSquadsMultisig, multisigInfo, squadsImport, vaultAddress } from "./squads.ts";
import { describeInstruction } from "./describe.ts";
import { ROLE_NAMES, setting } from "./config.ts";
import { COMPLIANCE_ROLES, concat, configPda, coreInstruction, encodePubkey, encodeU8, roleIndex, rolePda } from "./core.ts";
import { isMainnet, loadKeypair, send, TRANSACTION_SIZE_LIMIT, transactionSize } from "./env.ts";
import type { PublicKey } from "@solana/web3.js";

export type Admin = KeyPairSigner | Address;

const multisigOfVault = new Map<Address, PublicKey>();

export async function resolveAdmin(value: string): Promise<Admin> {
  return value.endsWith(".json") ? loadKeypair(value) : signerAddress(value);
}

/**
 * The address that signs on chain for `value`: a Squads multisig resolves to its vault, any other
 * address is itself. Use it wherever an address is stored as a signer (admins, role members, hook
 * authority): a multisig account cannot sign, so storing one would brick that authority.
 */
export async function signerAddress(value: string): Promise<Address> {
  const given = address(value);
  const multisig = await asSquadsMultisig(given);
  if (!multisig) return given;
  const vault = vaultAddress(multisig);
  if (!multisigOfVault.has(vault)) console.log(`${given} is a Squads multisig; its vault ${vault} signs`);
  multisigOfVault.set(vault, multisig);
  return vault;
}

export const adminAddress = (admin: Admin): Address => (typeof admin === "string" ? admin : admin.address);

/**
 * The admin as an instruction signer: the keypair, or for a multisig a signer that only marks the
 * vault's account as signing (Token-2022 builders otherwise treat a bare address as a multisig
 * owner). Nothing is signed with it: a multisig's instructions are printed for the Squads app.
 */
export const signerFor = (admin: Admin): TransactionSigner => (typeof admin === "string" ? createNoopSigner(admin) : admin);

/**
 * The signing address for an authority that cannot be taken back once set: the program's upgrade
 * authority (handed over without its signature) and Core's admins (set once by initialize). The
 * value must be a Squads multisig on mainnet, whose threshold and time lock are printed for the
 * operator to check: a mistyped address, or a vault given directly, cannot be told from a valid one
 * there and would lose the authority for good. Elsewhere a plain key is accepted (test networks).
 */
export async function permanentAuthority(value: string, label: string): Promise<Address> {
  const given = address(value);
  const multisig = await asSquadsMultisig(given);
  if (!multisig) {
    if (await isMainnet())
      throw new Error(`${label} ${value} is not a Squads multisig account; on mainnet it must be one (the multisig, not its vault)`);
    console.log(`${label}: ${value}, not a Squads multisig (accepted off mainnet)`);
    return given;
  }
  const vault = await signerAddress(value);
  const { threshold, members, timeLock } = await multisigInfo(multisig);
  console.log(`${label}: Squads multisig ${multisig.toBase58()} (vault ${vault}), ${threshold} of ${members}, time lock ${timeLock} s`);
  return vault;
}

/** The admin that governs `role`: --admin, else the config's admin or compliance admin. */
export function roleAdminSetting(role: string, value: string | undefined): string {
  return COMPLIANCE_ROLES.includes(role)
    ? setting(value, "admins.compliance_admin", "admin")
    : setting(value, "admins.admin", "admin");
}

/** --payer when given; else a keypair admin pays itself, and a multisig needs none (its vault pays). */
export async function optionalPayer(value: string | undefined, admin: Admin): Promise<KeyPairSigner | null> {
  if (value) return loadKeypair(value);
  return typeof admin === "string" ? null : admin;
}

/** grant_role. In a Squads proposal only the vault signs, so the vault (admin) also pays the rent. */
export async function grantRoleIx(role: string, member: Address, admin: Admin, payer: KeyPairSigner | null): Promise<Instruction> {
  return coreInstruction(
    "grant_role",
    { payer: typeof admin === "string" ? admin : (payer ?? admin), admin, config: await configPda(), role_entry: await rolePda(role, member) },
    concat(encodeU8(roleIndex(role)), encodePubkey(member)),
  );
}

/** revoke_role; the role account's rent returns to the admin. */
export async function revokeRoleIx(role: string, member: Address, admin: Admin): Promise<Instruction> {
  return coreInstruction(
    "revoke_role",
    { admin, config: await configPda(), role_entry: await rolePda(role, member) },
    concat(encodeU8(roleIndex(role)), encodePubkey(member)),
  );
}

/** The config's role holders by Core role name, multisig accounts resolved to their vaults. */
export async function configuredRoles(roles: Record<string, string[]>): Promise<Map<string, Set<Address>>> {
  const out = new Map<string, Set<Address>>(Object.values(ROLE_NAMES).map((r) => [r, new Set<Address>()]));
  for (const [key, members] of Object.entries(roles)) {
    const role = ROLE_NAMES[key];
    if (!role || role === "Clawback") throw new Error(`roles.${key}: unknown or retired role`);
    for (const m of members) out.get(role)!.add(await signerAddress(m));
  }
  return out;
}

/**
 * Keypair admin: signs and sends (`payer` pays, or the admin when there is no payer). Multisig
 * (Squads vault): prints the action for the Squads app, see printSquadsImport.
 */
export async function sendOrPrint(
  payer: KeyPairSigner | null,
  admin: Admin,
  instructions: Instruction | Instruction[],
  label: string,
) {
  const ixs = Array.isArray(instructions) ? instructions : [instructions];
  if (typeof admin !== "string") {
    console.log(`${label}: ${await send(payer ?? admin, ixs)}`);
    return;
  }
  await printSquadsImport(admin, ixs, label);
}

/**
 * sendOrPrint for a list of independent instructions that may not fit one transaction: splits them,
 * in order, into as few transactions (keypair admin) or Squads transaction messages (multisig) as
 * fit Solana's transaction size, labelled "<label> 1/n", "<label> 2/n", ….
 */
export async function sendOrPrintBatches(payer: KeyPairSigner | null, admin: Admin, ixs: Instruction[], label: string) {
  const fits = async (group: Instruction[]) =>
    typeof admin === "string"
      ? importFits(await squadsImport(admin, group, multisigOfVault.get(admin), PLACEHOLDER_BLOCKHASH))
      : (await transactionSize(payer ?? admin, group)) <= TRANSACTION_SIZE_LIMIT;
  const batches: Instruction[][] = [];
  for (const ix of ixs) {
    const last = batches.at(-1);
    if (last && (await fits([...last, ix]))) last.push(ix);
    else batches.push([ix]);
  }
  for (const [i, batch] of batches.entries())
    await sendOrPrint(payer, admin, batch, batches.length > 1 ? `${label} ${i + 1}/${batches.length}` : label);
}

// Sizes do not depend on the blockhash; measuring with a placeholder saves a request per try.
const PLACEHOLDER_BLOCKHASH = "11111111111111111111111111111111";
/** Whether the Squads app can create the proposal: about 315 bytes are added to the message, so without the multisig, stay well clear. */
const importFits = ({ messageSize, wrapperSize }: { messageSize: number; wrapperSize?: number }) =>
  wrapperSize !== undefined ? wrapperSize <= TRANSACTION_SIZE_LIMIT : messageSize <= 900;

const tooLarge = ({ messageSize }: { messageSize: number }) =>
  new Error(`creating this proposal would exceed Solana's ${TRANSACTION_SIZE_LIMIT}-byte transaction (message ${Number.isFinite(messageSize) ? `${messageSize} bytes` : "over the limit by itself"}); split the action`);

/** Throws unless `ixs`, signed by `vault`, can be imported as one Squads proposal (checked before spending anything). */
export async function assertImportFits(vault: Address, ixs: Instruction[]) {
  const sizes = await squadsImport(vault, ixs, multisigOfVault.get(vault), PLACEHOLDER_BLOCKHASH);
  if (!importFits(sizes)) throw tooLarge(sizes);
}

/**
 * Prints a multisig action: a readable list of the instructions (what the members approve) and the
 * base58 transaction message a member imports into the Squads app (TX Builder → Create transaction →
 * Add instruction → Import base58 encoded tx; Squads' open-source client: Import Transaction); the
 * members then approve it with their Ledgers and execute it after the time lock. The last line is
 * "<label> base58: <message>".
 */
export async function printSquadsImport(vault: Address, ixs: Instruction[], label: string) {
  const multisig = multisigOfVault.get(vault);
  const sizes = await squadsImport(vault, ixs, multisig);
  console.log(`${label}: signed by ${multisig ? `the Squads multisig ${multisig.toBase58()} (vault ${vault})` : `the vault ${vault}`};`);
  console.log(`  import the base58 transaction message below into the Squads app (TX Builder → Create transaction → Add instruction → Import base58 encoded tx), ${ixs.length} instruction(s):`);
  ixs.forEach((ix, i) => console.log(`  ${i + 1}. ${describeInstruction(ix)}`));
  if (!importFits(sizes)) throw tooLarge(sizes);
  console.log(`${label} base58: ${sizes.base58}`);
}
