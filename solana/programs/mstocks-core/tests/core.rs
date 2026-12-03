//! Integration tests for mstocks-core, run against the mainnet Token-2022 program in LiteSVM.
//!
//! Prerequisites: `cargo build-sbf` (produces target/deploy/mstocks_core.so) and
//! `scripts/fetch-fixtures.sh` (produces tests/fixtures/token2022.so).

use anchor_lang::solana_program::instruction::Instruction;
use anchor_lang::{prelude::Pubkey, AccountDeserialize, InstructionData, ToAccountMetas};
use litesvm::LiteSVM;
use mstocks_core::{
    instructions::MetadataField,
    state::{Config, Role, AUTHORITY_SEED, CONFIG_SEED, CUSTODY_SEED, MANTLE_TOKEN_SEED, MINT_SEED, ROLE_SEED},
};
use solana_clock::Clock;
use solana_keypair::Keypair;
use solana_signer::Signer;
use solana_transaction::Transaction;
use spl_token_2022_interface::{
    extension::{
        default_account_state, metadata_pointer, pausable, scaled_ui_amount, transfer_hook, BaseStateWithExtensions,
        ExtensionType, StateWithExtensions,
    },
    instruction as token_ix,
    state::{Account as TokenAccount, AccountState, Mint},
    ID as TOKEN_2022,
};

const NOW: i64 = 1_800_000_000;
const ONE: u128 = 1_000_000_000_000_000_000;

fn program_so() -> String {
    format!("{}/../../target/deploy/mstocks_core.so", env!("CARGO_MANIFEST_DIR"))
}

fn token2022_so() -> String {
    format!("{}/../../tests/fixtures/token2022.so", env!("CARGO_MANIFEST_DIR"))
}

fn pda(seeds: &[&[u8]]) -> Pubkey {
    Pubkey::find_program_address(seeds, &mstocks_core::ID).0
}

fn role_pda(role: Role, member: &Pubkey) -> Pubkey {
    pda(&[ROLE_SEED, &role.seed(), member.as_ref()])
}

struct Env {
    svm: LiteSVM,
    payer: Keypair,
    admin: Keypair,
    compliance_admin: Keypair,
    hook_admin: Keypair,
    /// The custody wallet clawbacks pay into (set in `new`).
    custody: Keypair,
    config: Pubkey,
    authority: Pubkey,
    /// Holds `MintRegistrar` (granted in `new`).
    registrar: Option<Keypair>,
    /// Each registration gets its own Mantle token: one token maps to one mint.
    next_mantle_token: u8,
}

impl Env {
    /// Loads both programs, makes `payer` the Core upgrade authority and initializes Core.
    fn new() -> Self {
        let mut env = Self::bare();
        let (admin, compliance, hook) = (env.admin.pubkey(), env.compliance_admin.pubkey(), env.hook_admin.pubkey());
        env.initialize(&env.payer.insecure_clone(), admin, compliance, hook).expect("initialize");
        env.registrar = Some(env.operator(Role::MintRegistrar));
        let (compliance, custody) = (env.compliance_admin.insecure_clone(), env.custody.pubkey());
        env.set_custody_as(&compliance, custody).expect("set custody");
        env
    }

    fn bare() -> Self {
        let mut svm = LiteSVM::new();
        svm.add_program_from_file(TOKEN_2022, token2022_so())
            .expect("token2022 fixture missing: run scripts/fetch-fixtures.sh");
        svm.add_program_from_file(mstocks_core::ID, program_so()).expect("program missing: run cargo build-sbf");
        let mut clock: Clock = svm.get_sysvar();
        clock.unix_timestamp = NOW;
        svm.set_sysvar(&clock);

        let payer = Keypair::new();
        svm.airdrop(&payer.pubkey(), 100_000_000_000).unwrap();
        set_upgrade_authority(&mut svm, &payer.pubkey());
        Self {
            svm,
            payer,
            admin: Keypair::new(),
            compliance_admin: Keypair::new(),
            hook_admin: Keypair::new(),
            custody: Keypair::new(),
            config: pda(&[CONFIG_SEED]),
            authority: pda(&[AUTHORITY_SEED]),
            registrar: None,
            next_mantle_token: 1,
        }
    }

    fn send(
        &mut self,
        ixs: &[Instruction],
        signers: &[&Keypair],
    ) -> Result<litesvm::types::TransactionMetadata, String> {
        self.svm.expire_blockhash();
        let mut all: Vec<&Keypair> = vec![&self.payer];
        all.extend_from_slice(signers);
        let tx = Transaction::new_signed_with_payer(ixs, Some(&self.payer.pubkey()), &all, self.svm.latest_blockhash());
        self.svm.send_transaction(tx).map_err(|e| format!("{:?}\n{}", e.err, e.meta.logs.join("\n")))
    }

    fn core_ix(
        &self,
        accounts: impl ToAccountMetas,
        data: impl InstructionData,
        remaining: Vec<anchor_lang::solana_program::instruction::AccountMeta>,
    ) -> Instruction {
        let mut metas = accounts.to_account_metas(None);
        metas.extend(remaining);
        Instruction { program_id: mstocks_core::ID, accounts: metas, data: data.data() }
    }

    fn initialize(
        &mut self,
        signer: &Keypair,
        admin: Pubkey,
        compliance_admin: Pubkey,
        hook_authority: Pubkey,
    ) -> Result<(), String> {
        let program_data = Pubkey::find_program_address(&[mstocks_core::ID.as_ref()], &bpf_loader_upgradeable()).0;
        let ix = self.core_ix(
            mstocks_core::accounts::Initialize {
                payer: signer.pubkey(),
                config: self.config,
                authority: self.authority,
                program: mstocks_core::ID,
                program_data,
                system_program: system_program(),
            },
            mstocks_core::instruction::Initialize { admin, compliance_admin, hook_authority },
            vec![],
        );
        self.svm.airdrop(&signer.pubkey(), 10_000_000_000).unwrap();
        self.svm.expire_blockhash();
        let tx =
            Transaction::new_signed_with_payer(&[ix], Some(&signer.pubkey()), &[signer], self.svm.latest_blockhash());
        self.svm.send_transaction(tx).map(|_| ()).map_err(|e| format!("{:?}\n{}", e.err, e.meta.logs.join("\n")))
    }

    /// Grants `role` signed by the admin that governs it.
    fn grant(&mut self, role: Role, member: &Pubkey) -> Result<(), String> {
        let admin = self.role_admin(role);
        self.grant_as(&admin, role, member)
    }

    fn clawback_ix(
        &self,
        signer: &Keypair,
        mint: &Pubkey,
        source: Pubkey,
        destination: Pubkey,
        amount: u64,
    ) -> Instruction {
        self.core_ix(
            mstocks_core::accounts::Clawback {
                compliance_admin: signer.pubkey(),
                config: self.config,
                custody: pda(&[CUSTODY_SEED]),
                mint: *mint,
                mint_state: pda(&[MINT_SEED, mint.as_ref()]),
                source,
                destination,
                authority: self.authority,
                token_program: TOKEN_2022,
            },
            mstocks_core::instruction::Clawback { amount },
            vec![],
        )
    }

    fn set_custody_as(&mut self, signer: &Keypair, owner: Pubkey) -> Result<(), String> {
        let ix = self.core_ix(
            mstocks_core::accounts::SetCustody {
                payer: self.payer.pubkey(),
                compliance_admin: signer.pubkey(),
                config: self.config,
                custody: pda(&[CUSTODY_SEED]),
                system_program: system_program(),
            },
            mstocks_core::instruction::SetCustody { owner },
            vec![],
        );
        self.send(&[ix], &[signer]).map(|_| ())
    }

    /// A token account of `mint` owned by the custody wallet.
    fn custody_account(&mut self, mint: &Pubkey) -> Pubkey {
        let owner = self.custody.pubkey();
        self.token_account(mint, &owner)
    }

    /// `pause_all` over `(mint, mint_state)` pairs.
    fn pause_all_ix(&self, pauser: &Keypair, pairs: &[(Pubkey, Pubkey)]) -> Instruction {
        use anchor_lang::solana_program::instruction::AccountMeta;
        let remaining =
            pairs.iter().flat_map(|(m, s)| [AccountMeta::new(*m, false), AccountMeta::new_readonly(*s, false)]);
        self.core_ix(
            mstocks_core::accounts::PauseAll {
                operator: pauser.pubkey(),
                config: self.config,
                role_entry: role_pda(Role::Pauser, &pauser.pubkey()),
                authority: self.authority,
                token_program: TOKEN_2022,
            },
            mstocks_core::instruction::PauseAll {},
            remaining.collect(),
        )
    }

    fn role_admin(&self, role: Role) -> Keypair {
        if role.is_compliance() {
            self.compliance_admin.insecure_clone()
        } else {
            self.admin.insecure_clone()
        }
    }

    fn grant_as(&mut self, admin: &Keypair, role: Role, member: &Pubkey) -> Result<(), String> {
        let ix = self.core_ix(
            mstocks_core::accounts::GrantRole {
                payer: self.payer.pubkey(),
                admin: admin.pubkey(),
                config: self.config,
                role_entry: role_pda(role, member),
                system_program: system_program(),
            },
            mstocks_core::instruction::GrantRole { role, member: *member },
            vec![],
        );
        self.send(&[ix], &[admin]).map(|_| ())
    }

    /// Creates a funded keypair holding `role`.
    fn operator(&mut self, role: Role) -> Keypair {
        let kp = Keypair::new();
        self.svm.airdrop(&kp.pubkey(), 1_000_000_000).unwrap();
        self.grant(role, &kp.pubkey()).expect("grant");
        kp
    }

    fn create_mint(&mut self, opts: MintOpts) -> TestMint {
        let mint = Keypair::new();
        let mint_authority = Keypair::new();
        let mut exts = vec![
            ExtensionType::ScaledUiAmount,
            ExtensionType::Pausable,
            ExtensionType::MetadataPointer,
            ExtensionType::DefaultAccountState,
            ExtensionType::TransferHook,
        ];
        if !opts.without_delegate {
            exts.push(ExtensionType::PermanentDelegate);
        }
        if opts.close_authority {
            exts.push(ExtensionType::MintCloseAuthority);
        }
        let space = ExtensionType::try_calculate_account_len::<Mint>(&exts).unwrap();
        // Extra rent for the variable-length token metadata written after InitializeMint2.
        let lamports = self.svm.minimum_balance_for_rent_exemption(space + 512);
        let auth = self.authority;
        let hook_authority = opts.hook_authority.unwrap_or(self.hook_admin.pubkey());
        let freeze = opts.freeze_authority.unwrap_or(auth);
        // The fee payer's key is the mint authority while it writes the metadata (Token-2022 wants
        // its signature), then hands it to the admin in the same transaction, as lib/mint.ts does.
        let mint_auth = opts.mint_authority.unwrap_or(self.admin.pubkey());
        let m = mint.pubkey();
        let mut ixs = vec![
            create_account(&self.payer.pubkey(), &m, lamports, space as u64, &TOKEN_2022),
            scaled_ui_amount::instruction::initialize(
                &TOKEN_2022,
                &m,
                Some(opts.scaled_authority.unwrap_or(auth)),
                opts.multiplier.unwrap_or(1.0),
            )
            .unwrap(),
            pausable::instruction::initialize(&TOKEN_2022, &m, &opts.pausable_authority.unwrap_or(auth)).unwrap(),
            metadata_pointer::instruction::initialize(
                &TOKEN_2022,
                &m,
                Some(opts.pointer_authority.unwrap_or(auth)),
                Some(m),
            )
            .unwrap(),
            default_account_state::instruction::initialize_default_account_state(
                &TOKEN_2022,
                &m,
                if opts.default_frozen { &AccountState::Frozen } else { &AccountState::Initialized },
            )
            .unwrap(),
            transfer_hook::instruction::initialize(&TOKEN_2022, &m, Some(hook_authority), opts.hook_program).unwrap(),
        ];
        if !opts.without_delegate {
            ixs.push(token_ix::initialize_permanent_delegate(&TOKEN_2022, &m, &opts.delegate.unwrap_or(auth)).unwrap());
        }
        if opts.close_authority {
            ixs.push(token_ix::initialize_mint_close_authority(&TOKEN_2022, &m, Some(&Pubkey::new_unique())).unwrap());
        }
        ixs.extend([
            token_ix::initialize_mint2(&TOKEN_2022, &m, &mint_authority.pubkey(), Some(&freeze), opts.decimals)
                .unwrap(),
            spl_token_metadata_interface::instruction::initialize(
                &TOKEN_2022,
                &m,
                &opts.update_authority.unwrap_or(auth),
                &m,
                &mint_authority.pubkey(),
                "Apple mStock".into(),
                "AAPLm".into(),
                "https://example.com".into(),
            ),
        ]);
        ixs.push(
            token_ix::set_authority(
                &TOKEN_2022,
                &m,
                Some(&mint_auth),
                token_ix::AuthorityType::MintTokens,
                &mint_authority.pubkey(),
                &[],
            )
            .unwrap(),
        );
        self.send(&ixs, &[&mint, &mint_authority]).expect("create mint");
        TestMint { mint: m, mint_authority: self.admin.insecure_clone() }
    }

    /// Registers `mint` for a Mantle token no other mint uses, signed by the registrar.
    fn register(&mut self, mint: &Pubkey) -> Result<(), String> {
        let token = [self.next_mantle_token; 20];
        self.next_mantle_token += 1;
        let registrar = self.registrar.as_ref().expect("registrar").insecure_clone();
        self.register_as(&registrar, mint, token)
    }

    fn register_as(&mut self, registrar: &Keypair, mint: &Pubkey, mantle_token: [u8; 20]) -> Result<(), String> {
        let ix = self.core_ix(
            mstocks_core::accounts::RegisterMint {
                payer: self.payer.pubkey(),
                registrar: registrar.pubkey(),
                config: self.config,
                role_entry: role_pda(Role::MintRegistrar, &registrar.pubkey()),
                mint: *mint,
                mint_state: pda(&[MINT_SEED, mint.as_ref()]),
                mantle_index: pda(&[MANTLE_TOKEN_SEED, &mantle_token]),
                authority: self.authority,
                system_program: system_program(),
            },
            mstocks_core::instruction::RegisterMint { mantle_token },
            vec![],
        );
        self.send(&[ix], &[registrar]).map(|_| ())
    }

    fn unregister_as(&mut self, admin: &Keypair, mint: &Pubkey, mantle_token: [u8; 20]) -> Result<(), String> {
        let ix = self.core_ix(
            mstocks_core::accounts::UnregisterMint {
                admin: admin.pubkey(),
                config: self.config,
                mint: *mint,
                mint_state: pda(&[MINT_SEED, mint.as_ref()]),
                mantle_index: pda(&[MANTLE_TOKEN_SEED, &mantle_token]),
            },
            mstocks_core::instruction::UnregisterMint {},
            vec![],
        );
        self.send(&[ix], &[admin]).map(|_| ())
    }

    /// A registered mint configured exactly as the design requires.
    fn registered_mint(&mut self) -> TestMint {
        let m = self.create_mint(MintOpts::valid());
        self.register(&m.mint).expect("register");
        m
    }

    /// Creates a (non-ATA) token account for `owner`, sized for the mint's required account extensions.
    fn token_account(&mut self, mint: &Pubkey, owner: &Pubkey) -> Pubkey {
        let account = Keypair::new();
        let mint_data = self.svm.get_account(mint).unwrap().data;
        let mint_exts = StateWithExtensions::<Mint>::unpack(&mint_data).unwrap().get_extension_types().unwrap();
        let needed = ExtensionType::get_required_init_account_extensions(&mint_exts);
        let space = ExtensionType::try_calculate_account_len::<TokenAccount>(&needed).unwrap();
        let ixs = [
            create_account(
                &self.payer.pubkey(),
                &account.pubkey(),
                self.svm.minimum_balance_for_rent_exemption(space),
                space as u64,
                &TOKEN_2022,
            ),
            token_ix::initialize_account3(&TOKEN_2022, &account.pubkey(), mint, owner).unwrap(),
        ];
        self.send(&ixs, &[&account]).expect("token account");
        account.pubkey()
    }

    fn mint_to(&mut self, m: &TestMint, account: &Pubkey, amount: u64) -> Result<(), String> {
        let ix = token_ix::mint_to_checked(&TOKEN_2022, &m.mint, account, &m.mint_authority.pubkey(), &[], amount, 9)
            .unwrap();
        let ma = m.mint_authority.insecure_clone();
        self.send(&[ix], &[&ma]).map(|_| ())
    }

    /// Plain 4-account transfer_checked — the same shape CCIP Router uses.
    fn transfer(
        &mut self,
        mint: &Pubkey,
        from: &Pubkey,
        owner: &Keypair,
        to: &Pubkey,
        amount: u64,
    ) -> Result<(), String> {
        let ix = token_ix::transfer_checked(&TOKEN_2022, from, mint, to, &owner.pubkey(), &[], amount, 9).unwrap();
        self.send(&[ix], &[owner]).map(|_| ())
    }

    fn token(&self, account: &Pubkey) -> (u64, AccountState) {
        let data = self.svm.get_account(account).unwrap().data;
        let t = StateWithExtensions::<TokenAccount>::unpack(&data).unwrap();
        (t.base.amount, t.base.state)
    }

    /// UI amount Token-2022 itself reports for `amount` at time `ts`.
    fn ui_amount(&mut self, mint: &Pubkey, amount: u64, ts: i64) -> String {
        self.set_time(ts);
        let ix = token_ix::amount_to_ui_amount(&TOKEN_2022, mint, amount).unwrap();
        let meta = self.send(&[ix], &[]).expect("amount_to_ui_amount");
        String::from_utf8(meta.return_data.data).unwrap()
    }

    fn set_time(&mut self, ts: i64) {
        let mut clock: Clock = self.svm.get_sysvar();
        clock.unix_timestamp = ts;
        self.svm.set_sysvar(&clock);
    }

    fn schedule(
        &mut self,
        op: &Keypair,
        mint: &Pubkey,
        multiplier_1e18: u128,
        effective_at: i64,
    ) -> Result<(), String> {
        let ix = self.core_ix(
            mstocks_core::accounts::ScheduleMultiplier {
                operator: op.pubkey(),
                config: self.config,
                role_entry: role_pda(Role::MultiplierScheduler, &op.pubkey()),
                mint: *mint,
                mint_state: pda(&[MINT_SEED, mint.as_ref()]),
                authority: self.authority,
                token_program: TOKEN_2022,
            },
            mstocks_core::instruction::ScheduleMultiplier { multiplier_1e18, effective_at },
            vec![],
        );
        self.send(&[ix], &[op]).map(|_| ())
    }

    fn set_paused(&mut self, op: &Keypair, mint: &Pubkey, paused: bool) -> Result<(), String> {
        let role = if paused { Role::Pauser } else { Role::Unpauser };
        let ix = if paused {
            self.core_ix(
                mstocks_core::accounts::Pause {
                    operator: op.pubkey(),
                    config: self.config,
                    role_entry: role_pda(role, &op.pubkey()),
                    mint: *mint,
                    mint_state: pda(&[MINT_SEED, mint.as_ref()]),
                    authority: self.authority,
                    token_program: TOKEN_2022,
                },
                mstocks_core::instruction::Pause {},
                vec![],
            )
        } else {
            self.core_ix(
                mstocks_core::accounts::Resume {
                    operator: op.pubkey(),
                    config: self.config,
                    role_entry: role_pda(role, &op.pubkey()),
                    mint: *mint,
                    mint_state: pda(&[MINT_SEED, mint.as_ref()]),
                    authority: self.authority,
                    token_program: TOKEN_2022,
                },
                mstocks_core::instruction::Resume {},
                vec![],
            )
        };
        self.send(&[ix], &[op]).map(|_| ())
    }

    fn set_frozen(&mut self, op: &Keypair, mint: &Pubkey, accounts: &[Pubkey], frozen: bool) -> Result<(), String> {
        let role = if frozen { Role::Freezer } else { Role::Unfreezer };
        let remaining =
            accounts.iter().map(|a| anchor_lang::solana_program::instruction::AccountMeta::new(*a, false)).collect();
        let (config, authority) = (self.config, self.authority);
        let mint_state = pda(&[MINT_SEED, mint.as_ref()]);
        let role_entry = role_pda(role, &op.pubkey());
        let ix = if frozen {
            self.core_ix(
                mstocks_core::accounts::Freeze {
                    operator: op.pubkey(),
                    config,
                    role_entry,
                    mint: *mint,
                    mint_state,
                    authority,
                    token_program: TOKEN_2022,
                },
                mstocks_core::instruction::Freeze {},
                remaining,
            )
        } else {
            self.core_ix(
                mstocks_core::accounts::Thaw {
                    operator: op.pubkey(),
                    config,
                    role_entry,
                    mint: *mint,
                    mint_state,
                    authority,
                    token_program: TOKEN_2022,
                },
                mstocks_core::instruction::Thaw {},
                remaining,
            )
        };
        self.send(&[ix], &[op]).map(|_| ())
    }

    fn config(&self) -> Config {
        let data = self.svm.get_account(&self.config).unwrap().data;
        Config::try_deserialize(&mut &data[..]).unwrap()
    }
}

#[derive(Default)]
struct MintOpts {
    decimals: u8,
    freeze_authority: Option<Pubkey>,
    hook_authority: Option<Pubkey>,
    hook_program: Option<Pubkey>,
    /// The mint authority once created (the admin when None).
    mint_authority: Option<Pubkey>,
    /// The Scaled UI Amount multiplier (1.0 when None).
    multiplier: Option<f64>,
    pointer_authority: Option<Pubkey>,
    close_authority: bool,
    scaled_authority: Option<Pubkey>,
    pausable_authority: Option<Pubkey>,
    update_authority: Option<Pubkey>,
    delegate: Option<Pubkey>,
    default_frozen: bool,
    without_delegate: bool,
}

impl MintOpts {
    fn valid() -> Self {
        Self { decimals: 9, ..Default::default() }
    }
}

struct TestMint {
    mint: Pubkey,
    /// The admin: the mint authority of a registered mint until the CCIP multisig takes it.
    mint_authority: Keypair,
}

fn system_program() -> Pubkey {
    Pubkey::default()
}

fn bpf_loader_upgradeable() -> Pubkey {
    "BPFLoaderUpgradeab1e11111111111111111111111".parse().unwrap()
}

fn create_account(from: &Pubkey, to: &Pubkey, lamports: u64, space: u64, owner: &Pubkey) -> Instruction {
    // System program CreateAccount: discriminator 0, lamports, space, owner.
    let mut data = vec![0u8, 0, 0, 0];
    data.extend_from_slice(&lamports.to_le_bytes());
    data.extend_from_slice(&space.to_le_bytes());
    data.extend_from_slice(owner.as_ref());
    Instruction {
        program_id: system_program(),
        accounts: vec![
            anchor_lang::solana_program::instruction::AccountMeta::new(*from, true),
            anchor_lang::solana_program::instruction::AccountMeta::new(*to, true),
        ],
        data,
    }
}

/// LiteSVM deploys with no upgrade authority; patch the ProgramData header
/// (`u32 tag=3 | u64 slot | u8 Some | [u8; 32] authority`) so `initialize`'s check can pass.
fn set_upgrade_authority(svm: &mut LiteSVM, authority: &Pubkey) {
    let program_data = Pubkey::find_program_address(&[mstocks_core::ID.as_ref()], &bpf_loader_upgradeable()).0;
    let mut account = svm.get_account(&program_data).unwrap();
    account.data[12] = 1;
    account.data[13..45].copy_from_slice(authority.as_ref());
    svm.set_account(program_data, account).unwrap();
}

fn assert_err(result: Result<(), String>, needle: &str) {
    match result {
        Ok(()) => panic!("expected failure containing {needle:?}, got success"),
        Err(e) => assert!(e.contains(needle), "expected {needle:?} in error:\n{e}"),
    }
}

// ---------------------------------------------------------------------------------------------
// initialize / roles
// ---------------------------------------------------------------------------------------------

#[test]
fn initialize_requires_upgrade_authority_and_runs_once() {
    let mut env = Env::bare();
    let stranger = Keypair::new();
    let (admin, compliance, hook) = (env.admin.pubkey(), env.compliance_admin.pubkey(), env.hook_admin.pubkey());
    assert!(env.initialize(&stranger, admin, compliance, hook).is_err(), "non-upgrade-authority must not initialize");
    let payer = env.payer.insecure_clone();
    assert_err(env.initialize(&payer, admin, admin, hook), "AdminsMustDiffer");
    env.initialize(&payer, admin, compliance, hook).unwrap();
    assert!(env.initialize(&payer, admin, compliance, hook).is_err(), "second initialize must fail");
    let config = env.config();
    assert_eq!(config.admin, admin);
    assert_eq!(config.compliance_admin, compliance);
    assert_eq!(config.hook_authority, hook);
    assert_eq!(config.min_notice, 300);
}

#[test]
fn roles_follow_mantle_guards() {
    let mut env = Env::new();
    let admin = env.admin.pubkey();
    assert_err(env.grant(Role::Pauser, &admin), "SelfGrantNotAllowed");

    let not_admin = Keypair::new();
    assert!(env.grant_as(&not_admin, Role::Pauser, &Pubkey::new_unique()).is_err());

    // An admin without a role entry is rejected when the role account fails to load.
    let m = env.registered_mint();
    let admin_kp = env.admin.insecure_clone();
    assert!(env.schedule(&admin_kp, &m.mint, 2 * ONE, NOW + 3600).is_err());

    // A scheduler that later becomes admin keeps its role entry, but the signer guard still stops it.
    let scheduler = env.operator(Role::MultiplierScheduler);
    env.schedule(&scheduler, &m.mint, 2 * ONE, NOW + 3600).unwrap();
    let propose = env.core_ix(
        mstocks_core::accounts::AdminOnly { admin: admin_kp.pubkey(), config: env.config },
        mstocks_core::instruction::ProposeAdmin { new_admin: scheduler.pubkey() },
        vec![],
    );
    env.send(&[propose], &[&admin_kp]).unwrap();
    let accept = env.core_ix(
        mstocks_core::accounts::AcceptAdmin { new_admin: scheduler.pubkey(), config: env.config },
        mstocks_core::instruction::AcceptAdmin {},
        vec![],
    );
    env.send(&[accept], &[&scheduler]).unwrap();
    assert_err(env.schedule(&scheduler, &m.mint, 3 * ONE, NOW + 3600), "AdminCannotOperate");
}

#[test]
fn admin_handover_is_two_step() {
    let mut env = Env::new();
    let new_admin = Keypair::new();
    let admin = env.admin.insecure_clone();
    let propose = env.core_ix(
        mstocks_core::accounts::AdminOnly { admin: admin.pubkey(), config: env.config },
        mstocks_core::instruction::ProposeAdmin { new_admin: new_admin.pubkey() },
        vec![],
    );
    env.send(&[propose], &[&admin]).unwrap();
    assert_eq!(env.config().admin, admin.pubkey(), "admin unchanged until accepted");

    let accept = env.core_ix(
        mstocks_core::accounts::AcceptAdmin { new_admin: new_admin.pubkey(), config: env.config },
        mstocks_core::instruction::AcceptAdmin {},
        vec![],
    );
    env.send(&[accept], &[&new_admin]).unwrap();
    assert_eq!(env.config().admin, new_admin.pubkey());
    assert_eq!(env.config().pending_admin, None);
}

// ---------------------------------------------------------------------------------------------
// register_mint
// ---------------------------------------------------------------------------------------------

#[test]
fn register_mint_accepts_designed_configuration() {
    let mut env = Env::new();
    env.registered_mint();
}

#[test]
fn register_mint_rejects_each_misconfiguration() {
    let cases: Vec<(MintOpts, &str)> = vec![
        (MintOpts { decimals: 18, ..MintOpts::valid() }, "WrongDecimals"),
        (MintOpts { freeze_authority: Some(Pubkey::new_unique()), ..MintOpts::valid() }, "WrongFreezeAuthority"),
        (MintOpts { hook_program: Some(Pubkey::new_unique()), ..MintOpts::valid() }, "WrongTransferHook"),
        (MintOpts { hook_authority: Some(Pubkey::new_unique()), ..MintOpts::valid() }, "WrongTransferHook"),
        (MintOpts { mint_authority: Some(pda(&[AUTHORITY_SEED])), ..MintOpts::valid() }, "MintAuthorityNotAdmin"),
        // A plain key could mint, unbacked, until the CCIP handoff: only the admin may hold it.
        (MintOpts { mint_authority: Some(Pubkey::new_unique()), ..MintOpts::valid() }, "MintAuthorityNotAdmin"),
        (MintOpts { multiplier: Some(1e-10), ..MintOpts::valid() }, "MultiplierOutOfRange"),
        (MintOpts { multiplier: Some(2e9), ..MintOpts::valid() }, "MultiplierOutOfRange"),
        (MintOpts { pointer_authority: Some(Pubkey::new_unique()), ..MintOpts::valid() }, "WrongMetadataPointer"),
        (MintOpts { close_authority: true, ..MintOpts::valid() }, "UnexpectedExtension"),
        (MintOpts { scaled_authority: Some(Pubkey::new_unique()), ..MintOpts::valid() }, "WrongScaledUiConfig"),
        (MintOpts { pausable_authority: Some(Pubkey::new_unique()), ..MintOpts::valid() }, "WrongPausableConfig"),
        (MintOpts { update_authority: Some(Pubkey::new_unique()), ..MintOpts::valid() }, "WrongTokenMetadata"),
        (MintOpts { delegate: Some(Pubkey::new_unique()), ..MintOpts::valid() }, "WrongPermanentDelegate"),
        (MintOpts { without_delegate: true, ..MintOpts::valid() }, "WrongPermanentDelegate"),
        (MintOpts { default_frozen: true, ..MintOpts::valid() }, "WrongDefaultAccountState"),
    ];
    for (opts, expected) in cases {
        let mut env = Env::new();
        let m = env.create_mint(opts);
        assert_err(env.register(&m.mint), expected);
    }
}

#[test]
fn register_mint_rejects_a_mint_with_supply() {
    // Tokens minted before registration would be unbacked by any lock on Mantle.
    let mut env = Env::new();
    let m = env.create_mint(MintOpts::valid());
    let holder = env.token_account(&m.mint, &Pubkey::new_unique());
    env.mint_to(&m, &holder, 1).unwrap();
    assert_err(env.register(&m.mint), "MintHasSupply");
}

#[test]
fn a_mint_held_by_a_program_is_never_unregistered() {
    // Once the CCIP pool's signer (a program address) holds the mint authority, the pool could mint
    // into the mint after it left Core.
    let mut env = Env::new();
    let m = env.create_mint(MintOpts::valid());
    let registrar = env.registrar.as_ref().unwrap().insecure_clone();
    env.register_as(&registrar, &m.mint, [30u8; 20]).unwrap();
    let pool_signer =
        Pubkey::find_program_address(&[b"ccip_tokenpool_signer", m.mint.as_ref()], &Pubkey::new_unique()).0;
    let ix = token_ix::set_authority(
        &TOKEN_2022,
        &m.mint,
        Some(&pool_signer),
        token_ix::AuthorityType::MintTokens,
        &m.mint_authority.pubkey(),
        &[],
    )
    .unwrap();
    env.send(&[ix], &[&m.mint_authority]).unwrap();
    let admin = env.admin.insecure_clone();
    assert_err(env.unregister_as(&admin, &m.mint, [30u8; 20]), "MintCanStillBeMinted");
}

#[test]
fn a_mint_held_by_a_token_multisig_is_never_unregistered() {
    // The CCIP setup mStocks uses: a 1-of-2 token multisig of the pool's signer and the admin's
    // vault. Its address is on the curve, but the pool can still mint through it.
    let mut env = Env::new();
    let m = env.create_mint(MintOpts::valid());
    let registrar = env.registrar.as_ref().unwrap().insecure_clone();
    env.register_as(&registrar, &m.mint, [31u8; 20]).unwrap();
    let pool_signer =
        Pubkey::find_program_address(&[b"ccip_tokenpool_signer", m.mint.as_ref()], &Pubkey::new_unique()).0;
    let multisig = Keypair::new();
    // Multisig::LEN: m, n, is_initialized and 11 signer slots.
    let space = 3 + 11 * 32;
    let create = create_account(
        &env.payer.pubkey(),
        &multisig.pubkey(),
        env.svm.minimum_balance_for_rent_exemption(space),
        space as u64,
        &TOKEN_2022,
    );
    let init =
        token_ix::initialize_multisig2(&TOKEN_2022, &multisig.pubkey(), &[&pool_signer, &Pubkey::new_unique()], 1)
            .unwrap();
    let hand_over = token_ix::set_authority(
        &TOKEN_2022,
        &m.mint,
        Some(&multisig.pubkey()),
        token_ix::AuthorityType::MintTokens,
        &m.mint_authority.pubkey(),
        &[],
    )
    .unwrap();
    env.send(&[create, init, hand_over], &[&multisig, &m.mint_authority]).unwrap();
    assert!(multisig.pubkey().is_on_curve(), "a multisig's address is a plain key's");
    let admin = env.admin.insecure_clone();
    assert_err(env.unregister_as(&admin, &m.mint, [31u8; 20]), "MintCanStillBeMinted");
}

/// Only the admin (from registration until the CCIP handoff) or nobody may hold the mint authority
/// of a mint that leaves Core: any other key could mint into it once it is unregistered.
#[test]
fn a_mint_held_by_another_key_is_never_unregistered() {
    let mut env = Env::new();
    let m = env.create_mint(MintOpts::valid());
    let registrar = env.registrar.as_ref().unwrap().insecure_clone();
    env.register_as(&registrar, &m.mint, [32u8; 20]).unwrap();
    let admin = env.admin.insecure_clone();
    let key = Keypair::new();
    let set_minter = |env: &mut Env, current: &Keypair, next: Option<&Pubkey>| {
        let ix = token_ix::set_authority(
            &TOKEN_2022,
            &m.mint,
            next,
            token_ix::AuthorityType::MintTokens,
            &current.pubkey(),
            &[],
        )
        .unwrap();
        env.send(&[ix], &[current]).map(|_| ())
    };
    set_minter(&mut env, &admin, Some(&key.pubkey())).unwrap();
    assert_err(env.unregister_as(&admin, &m.mint, [32u8; 20]), "MintCanStillBeMinted");
    // With no mint authority nobody can mint: the registration can be undone.
    env.svm.airdrop(&key.pubkey(), 1_000_000_000).unwrap();
    set_minter(&mut env, &key, None).unwrap();
    env.unregister_as(&admin, &m.mint, [32u8; 20]).unwrap();
}

#[test]
fn admins_still_differ_when_a_handover_is_accepted() {
    // Each admin proposes the same key while it is not the other admin; the second acceptance fails.
    let mut env = Env::new();
    let (admin, compliance, key) = (env.admin.insecure_clone(), env.compliance_admin.insecure_clone(), Keypair::new());
    let ix = env.core_ix(
        mstocks_core::accounts::AdminOnly { admin: admin.pubkey(), config: env.config },
        mstocks_core::instruction::ProposeAdmin { new_admin: key.pubkey() },
        vec![],
    );
    env.send(&[ix], &[&admin]).unwrap();
    let ix = env.core_ix(
        mstocks_core::accounts::ComplianceAdminOnly { compliance_admin: compliance.pubkey(), config: env.config },
        mstocks_core::instruction::ProposeComplianceAdmin { new_admin: key.pubkey() },
        vec![],
    );
    env.send(&[ix], &[&compliance]).unwrap();
    let ix = env.core_ix(
        mstocks_core::accounts::AcceptComplianceAdmin { new_admin: key.pubkey(), config: env.config },
        mstocks_core::instruction::AcceptComplianceAdmin {},
        vec![],
    );
    env.send(&[ix], &[&key]).unwrap();
    let ix = env.core_ix(
        mstocks_core::accounts::AcceptAdmin { new_admin: key.pubkey(), config: env.config },
        mstocks_core::instruction::AcceptAdmin {},
        vec![],
    );
    assert_err(env.send(&[ix], &[&key]).map(|_| ()), "AdminsMustDiffer");
    assert_eq!(env.config().admin, admin.pubkey());
    assert_eq!(env.config().compliance_admin, key.pubkey());
}

/// How many times `E` was emitted in a transaction's logs.
fn event_count<E: anchor_lang::Discriminator>(logs: &[String]) -> usize {
    use anchor_lang::__private::base64::{engine::general_purpose::STANDARD, Engine};
    logs.iter()
        .filter_map(|l| l.strip_prefix("Program data: "))
        .filter_map(|d| STANDARD.decode(d).ok())
        .filter(|b| b.starts_with(E::DISCRIMINATOR))
        .count()
}

#[test]
fn clawback_reports_the_freeze_it_leaves() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let source = env.token_account(&m.mint, &Pubkey::new_unique());
    let custody = env.custody_account(&m.mint);
    env.mint_to(&m, &source, 1_000).unwrap();
    let compliance = env.compliance_admin.insecure_clone();
    // From a usable account: it ends frozen, and Frozen says so.
    let ix = env.clawback_ix(&compliance, &m.mint, source, custody, 400);
    let meta = env.send(&[ix], &[&compliance]).unwrap();
    assert_eq!(env.token(&source), (600, AccountState::Frozen));
    assert_eq!(event_count::<mstocks_core::events::Frozen>(&meta.logs), 1);
    assert_eq!(event_count::<mstocks_core::events::ClawedBack>(&meta.logs), 1);
    // From an account that was already frozen: no second Frozen.
    let ix = env.clawback_ix(&compliance, &m.mint, source, custody, 600);
    let meta = env.send(&[ix], &[&compliance]).unwrap();
    assert_eq!(event_count::<mstocks_core::events::Frozen>(&meta.logs), 0);
}

// ---------------------------------------------------------------------------------------------
// multiplier (plan B)
// ---------------------------------------------------------------------------------------------

#[test]
fn schedule_multiplier_enforces_mantle_rules() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let op = env.operator(Role::MultiplierScheduler);

    assert_err(env.schedule(&op, &m.mint, 1_000_000_000 - 1, NOW + 3600), "MultiplierOutOfRange");
    assert_err(env.schedule(&op, &m.mint, 1_000_000_000 * ONE + 1, NOW + 3600), "MultiplierOutOfRange");
    // Token-2022 keeps the multiplier as an f64: more than 15 significant digits would be rounded.
    assert_err(env.schedule(&op, &m.mint, ONE + 1, NOW + 3600), "MultiplierTooPrecise");
    assert_err(env.schedule(&op, &m.mint, 1_234_567_890_123_456_789, NOW + 3600), "MultiplierTooPrecise");
    env.schedule(&op, &m.mint, 1_234_567_890_123_450_000, NOW + 3600).unwrap();
    env.schedule(&op, &m.mint, 1_000_000_000, NOW + 3600).unwrap();
    env.schedule(&op, &m.mint, 1_000_000_000 * ONE, NOW + 3600).unwrap();
    assert_err(env.schedule(&op, &m.mint, 2 * ONE, NOW + 299), "NoticeTooShort");
    assert_err(env.schedule(&op, &m.mint, 2 * ONE, NOW - 10), "NoticeTooShort");
    assert_err(env.schedule(&op, &m.mint, 2 * ONE, NOW + 365 * 86_400 + 1), "EffectiveTooFar");

    let stranger = Keypair::new();
    env.svm.airdrop(&stranger.pubkey(), 1_000_000_000).unwrap();
    assert!(env.schedule(&stranger, &m.mint, 2 * ONE, NOW + 3600).is_err(), "no role, no schedule");

    env.schedule(&op, &m.mint, 2 * ONE, NOW + 300).unwrap();
    assert_eq!(env.ui_amount(&m.mint, 100_000_000_000, NOW + 299), "100");
    assert_eq!(env.ui_amount(&m.mint, 100_000_000_000, NOW + 300), "200");
}

#[test]
fn rescheduling_overwrites_pending_value() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let op = env.operator(Role::MultiplierScheduler);
    env.schedule(&op, &m.mint, 2 * ONE, NOW + 1000).unwrap();
    env.set_time(NOW);
    env.schedule(&op, &m.mint, 5 * ONE / 2, NOW + 2000).unwrap();
    assert_eq!(env.ui_amount(&m.mint, 100_000_000_000, NOW + 1000), "100");
    assert_eq!(env.ui_amount(&m.mint, 100_000_000_000, NOW + 2000), "250");
}

/// A multiplier that is already live stays live while the next one is pending, as on Mantle.
#[test]
fn scheduling_after_a_change_took_effect_keeps_the_live_value() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let op = env.operator(Role::MultiplierScheduler);
    env.schedule(&op, &m.mint, 2 * ONE, NOW + 1000).unwrap();
    env.set_time(NOW + 1001);
    env.schedule(&op, &m.mint, 3 * ONE, NOW + 5000).unwrap();
    assert_eq!(env.ui_amount(&m.mint, 100_000_000_000, NOW + 1002), "200");
    assert_eq!(env.ui_amount(&m.mint, 100_000_000_000, NOW + 4999), "200");
    assert_eq!(env.ui_amount(&m.mint, 100_000_000_000, NOW + 5000), "300");
}

// ---------------------------------------------------------------------------------------------
// pause
// ---------------------------------------------------------------------------------------------

#[test]
fn pause_and_resume_need_separate_roles() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let alice = Keypair::new();
    let bob = Pubkey::new_unique();
    let (a, b) = (env.token_account(&m.mint, &alice.pubkey()), env.token_account(&m.mint, &bob));
    env.mint_to(&m, &a, 1_000).unwrap();

    let pauser = env.operator(Role::Pauser);
    let unpauser = env.operator(Role::Unpauser);
    assert!(env.set_paused(&unpauser, &m.mint, true).is_err(), "unpauser cannot pause");
    env.set_paused(&pauser, &m.mint, true).unwrap();
    assert!(env.transfer(&m.mint, &a, &alice, &b, 1).is_err(), "transfer blocked while paused");
    assert!(env.mint_to(&m, &a, 1).is_err(), "mint (CCIP inbound) blocked while paused");
    assert!(env.set_paused(&pauser, &m.mint, false).is_err(), "pauser cannot resume");
    env.set_paused(&unpauser, &m.mint, false).unwrap();
    env.transfer(&m.mint, &a, &alice, &b, 1).unwrap();
}

// ---------------------------------------------------------------------------------------------
// compliance: freeze / thaw / clawback
// ---------------------------------------------------------------------------------------------

#[test]
fn freezer_freezes_batch_and_only_unfreezer_thaws() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let (blocked, alice) = (Keypair::new(), Keypair::new());
    let blocked_a = env.token_account(&m.mint, &blocked.pubkey());
    let blocked_b = env.token_account(&m.mint, &blocked.pubkey());
    let alice_a = env.token_account(&m.mint, &alice.pubkey());
    env.mint_to(&m, &blocked_a, 1_000).unwrap();
    env.mint_to(&m, &alice_a, 1_000).unwrap();

    let freezer = env.operator(Role::Freezer);
    let unfreezer = env.operator(Role::Unfreezer);
    env.set_frozen(&freezer, &m.mint, &[blocked_a, blocked_b], true).unwrap();
    assert_eq!(env.token(&blocked_a).1, AccountState::Frozen);
    assert_eq!(env.token(&blocked_b).1, AccountState::Frozen);
    // Resending the same batch is a no-op rather than an error.
    env.set_frozen(&freezer, &m.mint, &[blocked_a, blocked_b], true).unwrap();

    assert!(env.transfer(&m.mint, &blocked_a, &blocked, &alice_a, 1).is_err(), "frozen cannot send");
    assert!(env.transfer(&m.mint, &alice_a, &alice, &blocked_a, 1).is_err(), "frozen cannot receive");
    assert!(env.mint_to(&m, &blocked_a, 1).is_err(), "frozen cannot receive CCIP mint");

    assert!(env.set_frozen(&freezer, &m.mint, &[blocked_a], false).is_err(), "freezer cannot thaw");
    env.set_frozen(&unfreezer, &m.mint, &[blocked_a], false).unwrap();
    assert_eq!(env.token(&blocked_a).1, AccountState::Initialized);
}

/// A wallet can close an empty account, or pass off another mint's account, between the backend's
/// lookup and the freeze. Such accounts are left alone and the rest of the batch still freezes.
#[test]
fn freeze_skips_accounts_that_are_not_token_accounts_of_the_mint() {
    let mut env = Env::new();
    let m1 = env.registered_mint();
    let m2 = env.registered_mint();
    let wallet = Keypair::new();
    env.svm.airdrop(&wallet.pubkey(), 1_000_000_000).unwrap();
    let funded = env.token_account(&m1.mint, &wallet.pubkey());
    let closed = env.token_account(&m1.mint, &wallet.pubkey());
    let other_mint = env.token_account(&m2.mint, &wallet.pubkey());
    env.mint_to(&m1, &funded, 1_000).unwrap();
    let close = token_ix::close_account(&TOKEN_2022, &closed, &wallet.pubkey(), &wallet.pubkey(), &[]).unwrap();
    env.send(&[close], &[&wallet]).unwrap();

    let freezer = env.operator(Role::Freezer);
    env.set_frozen(&freezer, &m1.mint, &[closed, other_mint, funded], true).unwrap();
    assert_eq!(env.token(&funded), (1_000, AccountState::Frozen));
    assert_eq!(env.token(&other_mint).1, AccountState::Initialized, "another mint's account is never touched");
    assert!(env.svm.get_account(&closed).is_none_or(|a| a.data.is_empty()));

    // Thaw is equally tolerant, and an empty batch is still rejected.
    let unfreezer = env.operator(Role::Unfreezer);
    env.set_frozen(&unfreezer, &m1.mint, &[closed, other_mint, funded], false).unwrap();
    assert_eq!(env.token(&funded), (1_000, AccountState::Initialized));
    assert_err(env.set_frozen(&freezer, &m1.mint, &[], true), "BadRemainingAccounts");
}

#[test]
fn clawback_moves_frozen_balance_to_custody_and_refreezes() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let blocked = Keypair::new();
    let source = env.token_account(&m.mint, &blocked.pubkey());
    let custody = env.custody_account(&m.mint);
    env.mint_to(&m, &source, 1_000).unwrap();
    let freezer = env.operator(Role::Freezer);
    env.set_frozen(&freezer, &m.mint, &[source], true).unwrap();

    let compliance = env.compliance_admin.insecure_clone();
    let ix = env.clawback_ix(&compliance, &m.mint, source, custody, 1_000);
    env.send(&[ix], &[&compliance]).unwrap();
    assert_eq!(env.token(&source), (0, AccountState::Frozen));
    assert_eq!(env.token(&custody).0, 1_000);
}

// ---------------------------------------------------------------------------------------------
// metadata / CCIP compatibility
// ---------------------------------------------------------------------------------------------

#[test]
fn metadata_ops_updates_name() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let op = env.operator(Role::MetadataOps);
    let ix = env.core_ix(
        mstocks_core::accounts::UpdateMetadata {
            operator: op.pubkey(),
            config: env.config,
            role_entry: role_pda(Role::MetadataOps, &op.pubkey()),
            mint: m.mint,
            mint_state: pda(&[MINT_SEED, m.mint.as_ref()]),
            authority: env.authority,
            token_program: TOKEN_2022,
        },
        mstocks_core::instruction::UpdateMetadata { field: MetadataField::Name, value: "Apple Inc mStock".into() },
        vec![],
    );
    env.send(&[ix], &[&op]).unwrap();
    let data = env.svm.get_account(&m.mint).unwrap().data;
    let state = StateWithExtensions::<Mint>::unpack(&data).unwrap();
    let md = state.get_variable_len_extension::<spl_token_metadata_interface::state::TokenMetadata>().unwrap();
    assert_eq!(md.name, "Apple Inc mStock");
}

#[test]
fn dormant_hook_keeps_ccip_style_transfers_working() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let alice = Keypair::new();
    let a = env.token_account(&m.mint, &alice.pubkey());
    let pool = env.token_account(&m.mint, &Pubkey::new_unique());
    env.mint_to(&m, &a, 1_000).unwrap();
    env.transfer(&m.mint, &a, &alice, &pool, 400).unwrap();
    assert_eq!(env.token(&pool).0, 400);
}

#[test]
fn pause_all_pauses_every_given_mint() {
    let mut env = Env::new();
    let m1 = env.registered_mint();
    let m2 = env.registered_mint();
    let pauser = env.operator(Role::Pauser);
    let pairs = [m1.mint, m2.mint].map(|m| (m, pda(&[MINT_SEED, m.as_ref()])));
    let ix = env.pause_all_ix(&pauser, &pairs);
    env.send(&[ix], &[&pauser]).unwrap();
    for m in [&m1, &m2] {
        let a = env.token_account(&m.mint, &Pubkey::new_unique());
        assert!(env.mint_to(m, &a, 1).is_err(), "every listed mint is paused");
    }
}

#[test]
fn revoked_and_renounced_roles_stop_working() {
    let mut env = Env::new();
    let m = env.registered_mint();

    let revoked = env.operator(Role::MultiplierScheduler);
    let admin = env.admin.insecure_clone();
    let revoke = env.core_ix(
        mstocks_core::accounts::RevokeRole {
            admin: admin.pubkey(),
            config: env.config,
            role_entry: role_pda(Role::MultiplierScheduler, &revoked.pubkey()),
        },
        mstocks_core::instruction::RevokeRole { role: Role::MultiplierScheduler, member: revoked.pubkey() },
        vec![],
    );
    env.send(&[revoke], &[&admin]).unwrap();
    assert!(env.schedule(&revoked, &m.mint, 2 * ONE, NOW + 3600).is_err(), "revoked role must not schedule");

    let renouncer = env.operator(Role::MultiplierScheduler);
    let renounce = env.core_ix(
        mstocks_core::accounts::RenounceRole {
            member: renouncer.pubkey(),
            role_entry: role_pda(Role::MultiplierScheduler, &renouncer.pubkey()),
        },
        mstocks_core::instruction::RenounceRole { role: Role::MultiplierScheduler },
        vec![],
    );
    env.send(&[renounce], &[&renouncer]).unwrap();
    assert!(env.schedule(&renouncer, &m.mint, 2 * ONE, NOW + 3600).is_err(), "renounced role must not schedule");
}

#[test]
fn a_mint_registers_only_once() {
    let mut env = Env::new();
    let m = env.registered_mint();
    assert!(env.register(&m.mint).is_err());
}

#[test]
fn registration_needs_the_registrar_role_and_never_the_admin() {
    let mut env = Env::new();
    let m = env.create_mint(MintOpts::valid());
    let stranger = Keypair::new();
    env.svm.airdrop(&stranger.pubkey(), 1_000_000_000).unwrap();
    assert!(env.register_as(&stranger, &m.mint, [1u8; 20]).is_err(), "no role, no registration");
    let admin = env.admin.insecure_clone();
    assert!(env.register_as(&admin, &m.mint, [1u8; 20]).is_err(), "the admin holds no registrar role");
    let pauser = env.operator(Role::Pauser);
    assert!(env.register_as(&pauser, &m.mint, [1u8; 20]).is_err(), "another role does not register");
    let registrar = env.registrar.as_ref().unwrap().insecure_clone();
    env.register_as(&registrar, &m.mint, [1u8; 20]).unwrap();

    // A registrar that becomes the admin keeps its role account but can no longer register.
    let ix = env.core_ix(
        mstocks_core::accounts::AdminOnly { admin: admin.pubkey(), config: env.config },
        mstocks_core::instruction::ProposeAdmin { new_admin: registrar.pubkey() },
        vec![],
    );
    env.send(&[ix], &[&admin]).unwrap();
    let ix = env.core_ix(
        mstocks_core::accounts::AcceptAdmin { new_admin: registrar.pubkey(), config: env.config },
        mstocks_core::instruction::AcceptAdmin {},
        vec![],
    );
    env.send(&[ix], &[&registrar]).unwrap();
    let next = env.create_mint(MintOpts::valid());
    assert_err(env.register_as(&registrar, &next.mint, [2u8; 20]), "AdminCannotOperate");
}

#[test]
fn one_mantle_token_maps_to_one_mint() {
    let mut env = Env::new();
    let registrar = env.registrar.as_ref().unwrap().insecure_clone();
    let (a, b) = (env.create_mint(MintOpts::valid()), env.create_mint(MintOpts::valid()));
    env.register_as(&registrar, &a.mint, [9u8; 20]).unwrap();
    assert!(env.register_as(&registrar, &b.mint, [9u8; 20]).is_err(), "token already has a mint");
    assert_err(env.register_as(&registrar, &b.mint, [0u8; 20]), "ZeroMantleToken");
    env.register_as(&registrar, &b.mint, [10u8; 20]).unwrap();
}

/// A registration made in error can be undone while the mint is empty, then redone correctly;
/// once the mint has supply it stays registered.
#[test]
fn admin_unregisters_only_an_empty_mint() {
    let mut env = Env::new();
    let registrar = env.registrar.as_ref().unwrap().insecure_clone();
    let admin = env.admin.insecure_clone();
    let m = env.create_mint(MintOpts::valid());
    env.register_as(&registrar, &m.mint, [20u8; 20]).unwrap();

    assert!(env.unregister_as(&registrar, &m.mint, [20u8; 20]).is_err(), "only the admin unregisters");
    env.unregister_as(&admin, &m.mint, [20u8; 20]).unwrap();
    assert!(env.svm.get_account(&pda(&[MINT_SEED, m.mint.as_ref()])).is_none_or(|a| a.data.is_empty()));
    let pauser = env.operator(Role::Pauser);
    assert!(env.set_paused(&pauser, &m.mint, true).is_err(), "an unregistered mint cannot be operated");

    // Registered again for the right token; the wrong token is free for another mint.
    env.register_as(&registrar, &m.mint, [21u8; 20]).unwrap();
    let other = env.create_mint(MintOpts::valid());
    env.register_as(&registrar, &other.mint, [20u8; 20]).unwrap();
    env.set_paused(&pauser, &m.mint, true).unwrap();
    let unpauser = env.operator(Role::Unpauser);
    env.set_paused(&unpauser, &m.mint, false).unwrap();

    let account = env.token_account(&m.mint, &Pubkey::new_unique());
    env.mint_to(&m, &account, 1).unwrap();
    assert_err(env.unregister_as(&admin, &m.mint, [21u8; 20]), "MintHasSupply");
}

/// A role's seed is its enum index; new roles are appended so existing role accounts keep their
/// addresses across upgrades.
#[test]
fn role_seeds_are_stable() {
    let seeds: Vec<u8> = [
        Role::MultiplierScheduler,
        Role::Pauser,
        Role::Unpauser,
        Role::Freezer,
        Role::Unfreezer,
        Role::Clawback,
        Role::MetadataOps,
        Role::MintRegistrar,
    ]
    .iter()
    .map(|r| r.seed()[0])
    .collect();
    assert_eq!(seeds, (0..8).collect::<Vec<u8>>());
}

#[test]
fn pause_all_rejects_unpaired_remaining_accounts() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let pauser = env.operator(Role::Pauser);
    let ix = env.core_ix(
        mstocks_core::accounts::PauseAll {
            operator: pauser.pubkey(),
            config: env.config,
            role_entry: role_pda(Role::Pauser, &pauser.pubkey()),
            authority: env.authority,
            token_program: TOKEN_2022,
        },
        mstocks_core::instruction::PauseAll {},
        vec![anchor_lang::solana_program::instruction::AccountMeta::new(m.mint, false)],
    );
    assert_err(env.send(&[ix], &[&pauser]).map(|_| ()), "BadRemainingAccounts");
}

/// Anchor does not check remaining accounts, so `pause_all` checks each pair itself: a Token-2022
/// mint and that mint's own MintState. One bad pair fails the whole batch, the good pairs included.
#[test]
fn pause_all_rejects_a_pair_that_is_not_a_registered_mint() {
    let mut env = Env::new();
    let (m1, m2) = (env.registered_mint(), env.registered_mint());
    let unregistered = env.create_mint(MintOpts::valid());
    let not_a_mint = Pubkey::new_unique();
    let state = |m: &Pubkey| pda(&[MINT_SEED, m.as_ref()]);
    let pauser = env.operator(Role::Pauser);
    let cases = [
        ((m1.mint, state(&m2.mint)), "BadRemainingAccounts", "another mint's MintState"),
        ((unregistered.mint, state(&unregistered.mint)), "BadRemainingAccounts", "a mint with no MintState"),
        ((not_a_mint, state(&not_a_mint)), "NotToken2022", "an account that is not a mint"),
    ];
    for (bad, expected, what) in cases {
        let ix = env.pause_all_ix(&pauser, &[(m2.mint, state(&m2.mint)), bad]);
        let result = env.send(&[ix], &[&pauser]).map(|_| ());
        assert!(result.as_ref().is_err_and(|e| e.contains(expected)), "{what}: expected {expected}, got {result:?}");
    }
    for m in [&m1, &m2] {
        let account = env.token_account(&m.mint, &Pubkey::new_unique());
        env.mint_to(m, &account, 1).expect("a failed batch pauses nothing");
    }
}

#[test]
fn clawback_from_unfrozen_account_still_ends_frozen() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let source = env.token_account(&m.mint, &Pubkey::new_unique());
    let custody = env.custody_account(&m.mint);
    env.mint_to(&m, &source, 500).unwrap();
    let compliance = env.compliance_admin.insecure_clone();
    let ix = env.clawback_ix(&compliance, &m.mint, source, custody, 200);
    env.send(&[ix], &[&compliance]).unwrap();
    assert_eq!(env.token(&source), (300, AccountState::Frozen));
    assert_eq!(env.token(&custody).0, 200);
}

/// Batch sizes used by the scripts must fit the default 200k CU budget and the 1232-byte packet.
#[test]
fn batch_operations_fit_transaction_limits() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let accounts: Vec<Pubkey> = (0..20).map(|_| env.token_account(&m.mint, &Pubkey::new_unique())).collect();
    let freezer = env.operator(Role::Freezer);
    let remaining =
        accounts.iter().map(|a| anchor_lang::solana_program::instruction::AccountMeta::new(*a, false)).collect();
    let ix = env.core_ix(
        mstocks_core::accounts::Freeze {
            operator: freezer.pubkey(),
            config: env.config,
            role_entry: role_pda(Role::Freezer, &freezer.pubkey()),
            mint: m.mint,
            mint_state: pda(&[MINT_SEED, m.mint.as_ref()]),
            authority: env.authority,
            token_program: TOKEN_2022,
        },
        mstocks_core::instruction::Freeze {},
        remaining,
    );
    let size = tx_size(&env, std::slice::from_ref(&ix), &[&freezer]);
    let cu = env.send(&[ix], &[&freezer]).unwrap().compute_units_consumed;
    println!("freeze 20 accounts: {cu} CU, {size} bytes");
    assert!(cu < 200_000 && size <= 1232, "freeze batch of 20: {cu} CU, {size} bytes");

    let mints: Vec<Pubkey> = (0..8).map(|_| env.registered_mint().mint).collect();
    let pauser = env.operator(Role::Pauser);
    let pairs: Vec<(Pubkey, Pubkey)> = mints.iter().map(|m| (*m, pda(&[MINT_SEED, m.as_ref()]))).collect();
    let ix = env.pause_all_ix(&pauser, &pairs);
    let size = tx_size(&env, std::slice::from_ref(&ix), &[&pauser]);
    let cu = env.send(&[ix], &[&pauser]).unwrap().compute_units_consumed;
    println!("pause_all 8 mints: {cu} CU, {size} bytes");
    assert!(cu < 200_000 && size <= 1232, "pause_all batch of 8: {cu} CU, {size} bytes");
}

fn tx_size(env: &Env, ixs: &[Instruction], signers: &[&Keypair]) -> usize {
    let mut all: Vec<&Keypair> = vec![&env.payer];
    all.extend_from_slice(signers);
    let tx = Transaction::new_signed_with_payer(ixs, Some(&env.payer.pubkey()), &all, env.svm.latest_blockhash());
    1 + 64 * tx.signatures.len() + tx.message.serialize().len()
}

#[test]
fn admin_switches_default_account_state() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let set = |env: &Env, signer: &Keypair, frozen: bool| {
        env.core_ix(
            mstocks_core::accounts::SetDefaultAccountState {
                admin: signer.pubkey(),
                config: env.config,
                mint: m.mint,
                mint_state: pda(&[MINT_SEED, m.mint.as_ref()]),
                authority: env.authority,
                token_program: TOKEN_2022,
            },
            mstocks_core::instruction::SetDefaultAccountState { frozen },
            vec![],
        )
    };

    let stranger = env.operator(Role::Freezer);
    let ix = set(&env, &stranger, true);
    assert!(env.send(&[ix], &[&stranger]).is_err(), "only the admin switches the policy");

    let admin = env.admin.insecure_clone();
    let ix = set(&env, &admin, true);
    env.send(&[ix], &[&admin]).unwrap();
    let frozen_new = env.token_account(&m.mint, &Pubkey::new_unique());
    assert_eq!(env.token(&frozen_new).1, AccountState::Frozen, "new accounts start frozen");

    let ix = set(&env, &admin, false);
    env.send(&[ix], &[&admin]).unwrap();
    let usable_new = env.token_account(&m.mint, &Pubkey::new_unique());
    assert_eq!(env.token(&usable_new).1, AccountState::Initialized, "new accounts start usable again");
}

/// The backend indexes transfers by looking up transactions that touch the mint. That only works if
/// every transfer has to carry the mint account, i.e. the legacy mint-less `Transfer` is rejected.
#[test]
fn transfers_must_carry_the_mint_account() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let alice = Keypair::new();
    let a = env.token_account(&m.mint, &alice.pubkey());
    let b = env.token_account(&m.mint, &Pubkey::new_unique());
    env.mint_to(&m, &a, 1_000).unwrap();
    #[allow(deprecated)]
    let legacy = token_ix::transfer(&TOKEN_2022, &a, &b, &alice.pubkey(), &[], 100).unwrap();
    let result = env.send(&[legacy], &[&alice]).map(|_| ());
    println!("legacy Transfer without mint: {result:?}");
    assert!(result.is_err(), "legacy Transfer without the mint must be rejected");
    assert_eq!(env.token(&b).0, 0);
}

// ---------------------------------------------------------------------------------------------
// split admins (Mantle: token / factory admin vs compliance and pause registries' admin)
// ---------------------------------------------------------------------------------------------

#[test]
fn each_admin_governs_only_its_own_roles() {
    let mut env = Env::new();
    let (admin, compliance) = (env.admin.insecure_clone(), env.compliance_admin.insecure_clone());
    let member = Pubkey::new_unique();
    for role in [Role::Pauser, Role::Unpauser, Role::Freezer, Role::Unfreezer] {
        assert_err(env.grant_as(&admin, role, &member), "NotRoleAdmin");
        env.grant_as(&compliance, role, &member).unwrap();
    }
    assert_err(env.grant_as(&compliance, Role::Clawback, &member), "RoleRetired");
    for role in [Role::MultiplierScheduler, Role::MetadataOps, Role::MintRegistrar] {
        assert_err(env.grant_as(&compliance, role, &member), "NotRoleAdmin");
        env.grant_as(&admin, role, &member).unwrap();
    }
    // Revoking follows the same split.
    let revoke = |env: &Env, signer: &Keypair, role: Role| {
        env.core_ix(
            mstocks_core::accounts::RevokeRole {
                admin: signer.pubkey(),
                config: env.config,
                role_entry: role_pda(role, &member),
            },
            mstocks_core::instruction::RevokeRole { role, member },
            vec![],
        )
    };
    let ix = revoke(&env, &admin, Role::Freezer);
    assert_err(env.send(&[ix], &[&admin]).map(|_| ()), "NotRoleAdmin");
    let ix = revoke(&env, &compliance, Role::Freezer);
    env.send(&[ix], &[&compliance]).unwrap();
    let ix = revoke(&env, &compliance, Role::MetadataOps);
    assert_err(env.send(&[ix], &[&compliance]).map(|_| ()), "NotRoleAdmin");
    // Neither admin can be given any role.
    assert_err(env.grant(Role::Freezer, &admin.pubkey()), "SelfGrantNotAllowed");
    assert_err(env.grant(Role::MultiplierScheduler, &compliance.pubkey()), "SelfGrantNotAllowed");
}

#[test]
fn compliance_admin_handover_is_two_step_and_never_operates() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let compliance = env.compliance_admin.insecure_clone();
    let freezer = env.operator(Role::Freezer);
    let account = env.token_account(&m.mint, &Pubkey::new_unique());
    let propose = |env: &Env, signer: &Keypair, new_admin: Pubkey| {
        env.core_ix(
            mstocks_core::accounts::ComplianceAdminOnly { compliance_admin: signer.pubkey(), config: env.config },
            mstocks_core::instruction::ProposeComplianceAdmin { new_admin },
            vec![],
        )
    };
    let accept = |env: &Env, signer: &Keypair| {
        env.core_ix(
            mstocks_core::accounts::AcceptComplianceAdmin { new_admin: signer.pubkey(), config: env.config },
            mstocks_core::instruction::AcceptComplianceAdmin {},
            vec![],
        )
    };
    let admin = env.admin.insecure_clone();
    let ix = propose(&env, &admin, freezer.pubkey());
    assert!(env.send(&[ix], &[&admin]).is_err(), "only the compliance admin proposes");
    let ix = propose(&env, &compliance, admin.pubkey());
    assert_err(env.send(&[ix], &[&compliance]).map(|_| ()), "AdminsMustDiffer");
    let ix = accept(&env, &freezer);
    assert_err(env.send(&[ix], &[&freezer]).map(|_| ()), "NotPendingAdmin");

    // The freezer becomes compliance admin: its role entry stays, but it can no longer freeze.
    let ix = propose(&env, &compliance, freezer.pubkey());
    env.send(&[ix], &[&compliance]).unwrap();
    let ix = accept(&env, &freezer);
    env.send(&[ix], &[&freezer]).unwrap();
    assert_eq!(env.config().compliance_admin, freezer.pubkey());
    assert_eq!(env.config().pending_compliance_admin, None);
    assert_err(env.set_frozen(&freezer, &m.mint, &[account], true), "AdminCannotOperate");
    // The former compliance admin has lost its powers.
    assert_err(env.grant_as(&compliance, Role::Freezer, &Pubkey::new_unique()), "NotRoleAdmin");
}

/// Clawback is signed by the compliance admin directly; nobody else can, whatever role they hold.
#[test]
fn only_the_compliance_admin_claws_back() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let source = env.token_account(&m.mint, &Pubkey::new_unique());
    let custody = env.custody_account(&m.mint);
    env.mint_to(&m, &source, 1_000).unwrap();
    let admin = env.admin.insecure_clone();
    let freezer = env.operator(Role::Freezer);
    for signer in [&admin, &freezer] {
        let ix = env.clawback_ix(signer, &m.mint, source, custody, 100);
        assert_err(env.send(&[ix], &[signer]).map(|_| ()), "NotComplianceAdmin");
    }
    let compliance = env.compliance_admin.insecure_clone();
    let ix = env.clawback_ix(&compliance, &m.mint, source, custody, 100);
    env.send(&[ix], &[&compliance]).unwrap();
    assert_eq!(env.token(&source), (900, AccountState::Frozen));
}

/// Clawback moves tokens only between two different token accounts of the mint it names, and not
/// while the mint is paused: the runbook's "freeze now, claw back after resuming" relies on it.
#[test]
fn clawback_rejects_wrong_accounts_and_a_paused_mint() {
    let mut env = Env::new();
    let (m, other) = (env.registered_mint(), env.registered_mint());
    let source = env.token_account(&m.mint, &Pubkey::new_unique());
    let custody = env.custody_account(&m.mint);
    let foreign = env.token_account(&other.mint, &Pubkey::new_unique());
    env.mint_to(&m, &source, 1_000).unwrap();
    env.mint_to(&other, &foreign, 1_000).unwrap();
    let compliance = env.compliance_admin.insecure_clone();
    let claw = |env: &mut Env, from: Pubkey, to: Pubkey| {
        let ix = env.clawback_ix(&compliance, &m.mint, from, to, 100);
        env.send(&[ix], &[&compliance]).map(|_| ())
    };
    assert_err(claw(&mut env, source, source), "SameAccount");
    assert_err(claw(&mut env, source, foreign), "MintMismatch");
    assert_err(claw(&mut env, foreign, custody), "MintMismatch");
    assert_eq!(env.token(&foreign), (1_000, AccountState::Initialized));

    let freezer = env.operator(Role::Freezer);
    env.set_frozen(&freezer, &m.mint, &[source], true).unwrap();
    let (pauser, unpauser) = (env.operator(Role::Pauser), env.operator(Role::Unpauser));
    env.set_paused(&pauser, &m.mint, true).unwrap();
    // Token-2022's TokenError::MintPaused (67): the permanent delegate is stopped like anyone else.
    assert_err(claw(&mut env, source, custody), "Custom(67)");
    assert_eq!(env.token(&source), (1_000, AccountState::Frozen), "the failed clawback changed nothing");
    assert_eq!(env.token(&custody).0, 0);
    env.set_paused(&unpauser, &m.mint, false).unwrap();
    claw(&mut env, source, custody).unwrap();
    assert_eq!(env.token(&source), (900, AccountState::Frozen));
}

/// The compliance admin alone names the custody wallet, and can change it.
#[test]
fn custody_is_set_by_the_compliance_admin() {
    let mut env = Env::new();
    let (admin, compliance) = (env.admin.insecure_clone(), env.compliance_admin.insecure_clone());
    let next = Pubkey::new_unique();
    assert_err(env.set_custody_as(&admin, next), "NotComplianceAdmin");
    assert_err(env.set_custody_as(&compliance, Pubkey::default()), "ZeroCustodyOwner");
    env.set_custody_as(&compliance, next).unwrap();
    let data = env.svm.get_account(&pda(&[CUSTODY_SEED])).unwrap().data;
    let custody = mstocks_core::state::Custody::try_deserialize(&mut &data[..]).unwrap();
    assert_eq!(custody.owner, next);
}

/// A clawback pays only into a token account of the custody wallet: an approved proposal with a
/// mistyped destination fails instead of sending the tokens elsewhere.
#[test]
fn clawback_pays_only_into_custody() {
    let mut env = Env::new();
    let m = env.registered_mint();
    let source = env.token_account(&m.mint, &Pubkey::new_unique());
    let elsewhere = env.token_account(&m.mint, &Pubkey::new_unique());
    let custody = env.custody_account(&m.mint);
    env.mint_to(&m, &source, 1_000).unwrap();
    let compliance = env.compliance_admin.insecure_clone();
    let ix = env.clawback_ix(&compliance, &m.mint, source, elsewhere, 100);
    assert_err(env.send(&[ix], &[&compliance]).map(|_| ()), "NotCustody");
    assert_eq!(env.token(&source), (1_000, AccountState::Initialized), "the failed clawback changed nothing");
    let ix = env.clawback_ix(&compliance, &m.mint, source, custody, 100);
    env.send(&[ix], &[&compliance]).unwrap();
    assert_eq!(env.token(&custody).0, 100);
}

/// Without a custody wallet no clawback can run.
#[test]
fn clawback_needs_a_custody_wallet() {
    let mut env = Env::bare();
    let (admin, compliance, hook) = (env.admin.pubkey(), env.compliance_admin.pubkey(), env.hook_admin.pubkey());
    env.initialize(&env.payer.insecure_clone(), admin, compliance, hook).unwrap();
    env.registrar = Some(env.operator(Role::MintRegistrar));
    let m = env.registered_mint();
    let source = env.token_account(&m.mint, &Pubkey::new_unique());
    let custody = env.custody_account(&m.mint);
    env.mint_to(&m, &source, 1_000).unwrap();
    let compliance = env.compliance_admin.insecure_clone();
    let ix = env.clawback_ix(&compliance, &m.mint, source, custody, 100);
    assert_err(env.send(&[ix], &[&compliance]).map(|_| ()), "AccountNotInitialized");
}
