use anchor_lang::prelude::*;

#[error_code]
pub enum ErrorCode {
    #[msg("Not approved")]
    NotApproved,

    #[msg("Input account owner is not the program address")]
    InvalidOwner,

    #[msg("Input token account is empty")]
    EmptySupply,

    #[msg("Invalid input token for swap")]
    InvalidInput,

    #[msg("Address of the provided LP token mint is incorrect")]
    IncorrectLpMint,

    #[msg("Exceeds desired slippage limit")]
    ExceededSlippage,

    #[msg("Given pool token amount results in zero trading tokens")]
    ZeroTradingTokens,

    #[msg("Token-2022 mint extension is not supported")]
    NotSupportMint,

    #[msg("Invalid vault account")]
    InvalidVault,

    #[msg("Initial LP amount is too small (minimum 100 LP tokens required)")]
    InitLpAmountTooLess,

    #[msg("Invalid timestamp conversion")]
    InvalidTimestamp,

    #[msg("Clock sysvar is unavailable")]
    ClockUnavailable,

    #[msg("Arithmetic overflow occurred")]
    Overflow,

    #[msg("This LP is locked permanently and cannot be unlocked")]
    LockIsPermanent,

    #[msg("This LP lock has already been unlocked")]
    LockAlreadyUnlocked,

    #[msg("Unlock time has not yet been reached")]
    UnlockTimeNotReached,

    #[msg("Calculated LP tokens to burn is zero")]
    ZeroLpTokensToBurn,

    #[msg("The provided lock duration exceeds the maximum allowed limit")]
    LockDurationTooLong,

    #[msg("Underflow occurred")]
    UnderflowError,

    #[msg("Zero liquidity in the pool")]
    ZeroLiquidity,

    #[msg("Invalid Luxor mint account")]
    InvalidLuxorMint,

    #[msg("Invalid Stake program account")]
    InvalidStakeProgram,

    #[msg("Stake PDA account already exists")]
    InvalidStakePdaOwner,

    #[msg("Stake PDA account has insufficient rent")]
    InsufficientRent,

    #[msg("Math operation overflowed or underflowed")]
    MathOverflow,

    #[msg("Insufficient vault balance for the operation")]
    InsufficientVault,

    #[msg("Invalid fee model specified")]
    InvalidFeeModel,

    #[msg("No rewards available to claim")]
    NoRewardsToClaim,

    #[msg("Missing remaining account")]
    MissingRemainingAccount,

    #[msg("Invalid parameter provided")]
    InvalidParam,

    #[msg("Purchase functionality is currently disabled")]
    PurchaseDisabled,

    #[msg("Buyback has already been requested")]
    BuybackAlreadyRequested,

    #[msg("No buyback has been requested")]
    NoBuybackRequested,

    #[msg("Invalid stake account data")]
    InvalidStakeAccountData,

    // --- Added for the buyback fix (3-step split/deactivate/execute flow) ---
    // The split stake account exists but is owned by neither the System program
    // (Step 1, not yet created) nor the Stake program (Steps 2/3) — an
    // unexpected state that should never occur in the normal flow.
    #[msg("Split stake account is in an unexpected state")]
    InvalidSplitState,

    // Returned when Step 3 (withdraw + swap) is attempted before the split stake
    // has finished its ~1-epoch deactivation cooldown. The caller must wait one
    // more epoch and retry.
    #[msg("Stake cooldown is still in progress; try again next epoch")]
    CooldownInProgress,

    // --- Added for stake_deposits (delegate new deposits then merge into main) ---
    // The transient deposit-stake account is owned by neither the System program
    // (Step 1, not yet created) nor the Stake program (Step 2) — an unexpected
    // state that should never occur in the normal flow.
    #[msg("Deposit stake account is in an unexpected state")]
    InvalidDepositStakeState,

    // Step 2 (merge) was attempted before the transient deposit stake finished
    // its ~1-epoch warm-up. Wait one more epoch and retry.
    #[msg("Deposit stake is still activating; try again next epoch")]
    DepositStakeNotReady,

    // Step 1 found no un-delegated deposits in the main stake to stake.
    #[msg("No un-delegated deposits available to stake")]
    NoDepositsToStake,

    // --- sell_with_refund (appended; existing error codes keep their numbers) ---
    #[msg("Sell amount must be between 1 and the position's LXR holdings")]
    InvalidSellAmount,

    #[msg("Blacklisted users cannot use sell_with_refund")]
    UserBlacklisted,

    #[msg("Not enough LXR in the wallet for this sale")]
    InsufficientLxr,

    #[msg("Pool, vault, config or oracle account does not match the pinned pool")]
    InvalidPoolAccount,

    #[msg("Price oracle has no usable history yet")]
    OracleNotReady,

    #[msg("Sale proceeds are more than 5% below the oracle price")]
    PriceBelowOracleFloor,

    #[msg("Refund would be below the minimum the user accepts")]
    RefundBelowMinimum,

    #[msg("Position is not registered; call register_position first")]
    PositionNotRegistered,

    #[msg("Position changed since registration; call register_position again")]
    PositionChanged,

    #[msg("Position is still locked; try again after the lock period")]
    LockNotExpired,

    #[msg("Price oracle is too old; do a small swap in the pool first")]
    OracleStale,

    #[msg("No refill due: reserve debt and orphan principal must each reach 1 SOL")]
    NothingToRefill,

    #[msg("Refill would leave the main stake below the minimum delegation")]
    RefillTooLarge,

    #[msg("Rewards are too small to run a buyback yet (the Stake program needs a 1 SOL piece)")]
    BuybackTooSmall,

    #[msg("Nothing to claim")]
    NothingToClaim,

    #[msg("Contribution is below the minimum (0.01 SOL worth at the pool price)")]
    ContributionTooSmall,

    #[msg("Not eligible: swap enough SOL for LXR and keep the stake active")]
    NotEligible,

    #[msg("The treasury cannot hold more than 5,000,000 LXR")]
    TreasuryCapExceeded,

    #[msg("The target has not sold enough of its LXR to be proposed")]
    NotBlacklistable,

    #[msg("A proposal for this target is open, passed, or still in its cooldown")]
    ProposalNotAllowed,

    #[msg("Voting is closed")]
    VotingClosed,

    #[msg("Voting is still open")]
    VotingOpen,

    #[msg("The proposal has not passed")]
    NotPassed,

    #[msg("The timelock has not ended")]
    TimelockActive,

    #[msg("Too many shares were handed over in this epoch; try again next epoch")]
    EpochCapExceeded,

    #[msg("An open vote keeps this position locked")]
    VoteLocked,

    #[msg("You cannot target yourself")]
    SelfTarget,

    #[msg("The main stake is too small for this split; try again later")]
    StakeTooSmallForSplit,

    #[msg("The target holds LXR again; the case cannot be executed")]
    TargetCured,

    #[msg("The execution window has passed")]
    ExecutionExpired,

    #[msg("A buyback cycle is running; contribute after it ends")]
    CycleActive,

    #[msg("The new deposits are below the 1 SOL minimum delegation; try again later")]
    DepositsBelowMinimum,

    #[msg("The refund queue is full; sell a smaller amount or wait for the reserve to refill")]
    RefundQueueFull,

    #[msg("Wrong refund ticket account")]
    InvalidTicket,

    #[msg("The partner is not approved by the stakers (yet)")]
    PartnerNotApproved,

    #[msg("The partner position is paused")]
    PartnerPaused,

    #[msg("The inbox holds less than the minimum deposit")]
    PartnerNothingToSweep,

    #[msg("Pause the position and wait the quiet period after the last deposit before leaving")]
    PartnerExitLocked,

    #[msg("The rest that would have to wait is below 0.001 SOL; choose a slightly different amount")]
    PartnerExitDust,

    #[msg("Partner name must be 1 to 32 bytes")]
    InvalidPartnerName,

    #[msg("Only the beneficiary of this partner position may do this")]
    NotBeneficiary,

    #[msg("The beneficiary change is not ready yet")]
    BeneficiaryChangeNotReady,

    #[msg("No exit buyback is due, or the reserve has no free SOL for it right now")]
    ExitBuybackNothing,

    #[msg("The treasury waiting line is empty or the treasury is full")]
    TreasuryQueueNothingToMove,

    #[msg("The reserve state already has the current size")]
    NothingToMigrate,

    #[msg("This queued contribution has not entered the treasury yet")]
    ContributionNotArrived,

    #[msg("This wallet already has a contribution waiting in the queue")]
    QueuedContributionPending,

    #[msg("Only USDC or USDT can be used to buy")]
    StableNotAccepted,

    #[msg("The stablecoin swap returned less SOL than needed")]
    StableSwapShort,

    #[msg("An upgrade proposal is already open")]
    UpgradeOpen,

    #[msg("There is no open upgrade proposal")]
    NoUpgradeProposal,

    #[msg("The buffer is not a program buffer owned by the upgrade authority PDA")]
    InvalidUpgradeBuffer,

    #[msg("The stakers vetoed this upgrade")]
    UpgradeVetoed,

    #[msg("The execution window of this upgrade has passed")]
    UpgradeExpired,

    #[msg("This upgrade can not be closed now")]
    UpgradeNotClosable,

    #[msg("An upgrade proposal must declare the code hash and the source commit")]
    MissingCodeHash,

    #[msg("The admin deposit is still in its holding period")]
    AdminDepositLocked,

    #[msg("Amount must be between 1 and the admin deposit still open")]
    AdminDepositAmount,

    #[msg("The fee wallet is not the protocol fee wallet")]
    InvalidFeeWallet,
}
