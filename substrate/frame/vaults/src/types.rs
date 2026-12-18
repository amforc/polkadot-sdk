//! Types stored or exposed by the Vaults pallet.

use crate::{math, Millis};
use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use frame::{
	arithmetic::{
		ArithmeticError, AtLeast32BitUnsigned, CheckedAdd, CheckedSub, EnsureAdd, EnsureSub,
		FixedPointNumber, FixedPointOperand, FixedU128, One, Permill, Saturating, Zero,
	},
	deps::{frame_support::PalletError, sp_core::U256},
	prelude::ensure,
};
use scale_info::TypeInfo;
pub use stablecoin_primitives::{BranchMode, DebtCollateral, VaultStatus};

/// Identifies a Vaults list for one branch and use case.
///
/// The runtime uses this value as a storage key for its `pallet-linked-list` instance. Each variant
/// identifies one `(collateral, stable)` branch and one list.
#[derive(
	Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo, Clone, PartialEq, Eq, Debug,
)]
pub enum VaultListId<CollateralId, StableId> {
	/// Identifies the borrow-rate index, which sorts vaults by annual rate.
	#[codec(index = 0)]
	Rate(CollateralId, StableId),
	/// Identifies the `FinalRecovery` FIFO.
	#[codec(index = 1)]
	FinalRecovery(CollateralId, StableId),
}

#[cfg(feature = "runtime-benchmarks")]
impl<CollateralId: Default, StableId: Default> Default for VaultListId<CollateralId, StableId> {
	fn default() -> Self {
		Self::Rate(CollateralId::default(), StableId::default())
	}
}

/// Liquidation configuration for one `(collateral, stablecoin)` branch.
#[derive(
	Encode,
	Decode,
	DecodeWithMemTracking,
	MaxEncodedLen,
	TypeInfo,
	Clone,
	Copy,
	PartialEq,
	Eq,
	Debug,
)]
pub struct LiquidationConfig<Balance> {
	/// Extra collateral value seized for debt cancelled by an offset.
	pub offset_penalty: Permill,
	/// Flat keeper compensation, in stablecoin value.
	pub keeper_flat_compensation_value: Balance,
	/// Share of seized collateral added to the flat keeper compensation.
	pub keeper_percent_compensation: Permill,
	/// Maximum keeper compensation, in stablecoin value.
	pub keeper_compensation_cap_value: Balance,
	/// Smallest keeper allowance or funding accepted for a direct contribution.
	///
	/// A smaller keeper-side amount skips JIT without blocking liquidation. The limit does not
	/// bind the residual the waterfall asks for: a smaller system ask still executes.
	pub minimum_jit_contribution: Balance,
	/// Extra collateral assigned to redistributed debt.
	///
	/// Final recovery also uses this as its bonus cap.
	pub redistribution_penalty: Permill,
}

/// Keeper-supplied terms for the direct contribution to one liquidation.
#[derive(Encode, Decode, DecodeWithMemTracking, TypeInfo, Clone, Copy, PartialEq, Eq, Debug)]
pub struct JitTerms<Balance> {
	/// Maximum stable assets the keeper allows the call to burn for a direct contribution.
	///
	/// Zero disables the contribution.
	pub max_stable: Balance,
	/// Minimum collateral allocated to an executed JIT slice, excluding the keeper reward.
	///
	/// This absolute floor is not scaled down for a partial JIT execution. Keepers should set it
	/// for the smallest execution they would accept. A trade that would pay less is skipped and
	/// the liquidation proceeds without the contribution.
	pub min_collateral_out: Balance,
}

/// Complete observable result of one liquidation.
#[derive(Encode, Decode, DecodeWithMemTracking, TypeInfo, Clone, PartialEq, Eq, Debug)]
pub struct LiquidationOutcome<Balance> {
	/// Debt and collateral settled by the active Stability Pool.
	pub active_pool: DebtCollateral<Balance>,
	/// Debt and collateral settled directly by the keeper.
	pub keeper_jit: DebtCollateral<Balance>,
	/// Debt and collateral settled by pending Stability deposits.
	pub pending_pool: DebtCollateral<Balance>,
	/// Debt and collateral redistributed to surviving vaults.
	pub redistribution: DebtCollateral<Balance>,
	/// Collateral paid to the keeper for executing the liquidation.
	pub keeper_reward: Balance,
	/// Collateral returned to the liquidated vault's owner.
	pub owner_surplus: Balance,
	/// What loading the vault realized on it before the waterfall ran.
	pub touch: LiquidationTouch<Balance>,
}

/// Pending changes a liquidation realized on the vault before splitting its debt.
///
/// An ordinary vault update reports these through [`Event::InterestAccrued`] and
/// [`Event::RedistributionApplied`]. A liquidation reports them here instead, inside
/// [`Event::VaultLiquidated`], so it emits one event for the vault rather than three.
///
/// [`Event::InterestAccrued`]: crate::Event::InterestAccrued
/// [`Event::RedistributionApplied`]: crate::Event::RedistributionApplied
/// [`Event::VaultLiquidated`]: crate::Event::VaultLiquidated
#[derive(Encode, Decode, DecodeWithMemTracking, TypeInfo, Clone, Copy, PartialEq, Eq, Debug)]
pub struct LiquidationTouch<Balance> {
	/// Accrued interest added to the vault's debt.
	pub interest: Balance,
	/// The vault's share of earlier liquidations: principal added and collateral credited.
	pub redistribution: DebtCollateral<Balance>,
}

/// Reason a branch is frozen.
///
/// A branch stores one reason. [`Self::Governance`] takes priority so a valid oracle price cannot
/// clear an administrative freeze.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Clone, Copy, PartialEq, Eq, Debug)]
pub enum FrozenReason {
	/// The oracle has no valid price, and no administrator froze the branch.
	OracleFailure,
	/// An authorized origin froze the branch. The oracle may also have no valid price.
	Governance,
}

/// Stored state for a frozen branch.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Clone, Copy, PartialEq, Eq, Debug)]
pub struct FrozenState {
	/// Why the branch is frozen.
	pub reason: FrozenReason,
	/// Time when the freeze began.
	pub entered_at: Millis,
}

/// A debt amount split into principal and interest.
///
/// Vaults store their current debt in this form, and [`Self::cancel`] returns
/// the cancelled amount in the same form.
#[derive(
	Encode,
	Decode,
	DecodeWithMemTracking,
	MaxEncodedLen,
	TypeInfo,
	Clone,
	PartialEq,
	Eq,
	Debug,
	Default,
)]
pub struct DebtBreakdown<Balance> {
	/// Principal portion of the debt amount.
	pub principal: Balance,
	/// Interest and fee portion of the debt amount.
	pub interest: Balance,
}

impl<Balance: Ord + Saturating + Copy> DebtBreakdown<Balance> {
	/// Returns principal plus interest.
	pub fn total(&self) -> Balance {
		self.principal.saturating_add(self.interest)
	}

	/// Removes up to `amount`, paying interest before principal.
	///
	/// Returns the amount removed from each field.
	pub fn cancel(&mut self, amount: Balance) -> Self {
		let interest = core::cmp::min(amount, self.interest);
		self.interest = self.interest.saturating_sub(interest);
		let remaining = amount.saturating_sub(interest);
		let principal = core::cmp::min(remaining, self.principal);
		self.principal = self.principal.saturating_sub(principal);
		Self { principal, interest }
	}
}

/// Cumulative redistribution amounts per unit of stake.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct RedistributionAccumulators {
	/// Cumulative collateral assigned per unit of stake.
	pub collateral_per_stake: FixedU128,
	/// Cumulative principal assigned per unit of stake, `A = Σ d_k`.
	pub principal_per_stake: FixedU128,
	/// Each principal increment times its branch interest time, `B = Σ d_k · τ_k`, in
	/// [`FixedU128`] inner units times milliseconds.
	///
	/// A vault's share accrued `rate · stake · (τ · ΔA − ΔB)` by branch interest time `τ`, so its
	/// interest is exact whatever order vaults are touched in.
	pub principal_time_per_stake: U256,
}

/// State of one vault.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Clone, PartialEq, Eq, Debug)]
pub struct Vault<Balance> {
	/// Collateral assigned to this branch.
	///
	/// The owner's on-chain hold may also back vaults in other stable-asset branches.
	pub collateral: Balance,
	/// Current principal and interest.
	pub debt: DebtBreakdown<Balance>,
	/// Annual interest rate chosen by the owner.
	pub annual_rate: FixedU128,
	/// Branch interest time of the last vault update.
	pub last_interest_time: Millis,
	/// Interest charged ahead of accrual, below one unit of `math::INTEREST_DENOMINATOR`.
	///
	/// A touch rounds accrued interest up and keeps the excess here, so the next touch charges
	/// only past it. The debt therefore never falls below its exact value, and touching a vault
	/// repeatedly cannot add units.
	pub interest_prepaid: u128,
	/// Wall-clock time of the last rate change.
	pub last_rate_update: Millis,
	/// Collateral used as redistribution stake.
	///
	/// This is zero for a vault in final recovery. Snapshot correction makes later allocations
	/// independent of touch order.
	pub redistribution_stake: Balance,
	/// Redistribution totals applied by the last vault update.
	pub redistribution_checkpoint: RedistributionAccumulators,
}

/// Stored form of one vault: the accounting row and the deposit that pays for it.
///
/// The deposit is kept out of [`Vault`] so accounting code can copy and compare rows freely; a
/// consideration ticket must be moved, never duplicated.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo)]
pub struct VaultRecord<Balance, Deposit> {
	/// Accounting state.
	pub vault: Vault<Balance>,
	/// Refundable storage deposit, released when the row is removed.
	pub deposit: Deposit,
}

/// The part of one vault represented in branch-wide accounting.
///
/// Replacing this value is the single ordinary vault-to-branch accounting
/// primitive. Collateral is intentionally absent: it is managed separately
/// because redistributed collateral is already included in the branch total.
#[derive(Default)]
struct VaultContribution<Balance> {
	principal: Balance,
	interest: Balance,
	accrual_rate: U256,
	stake: Balance,
	stake_accrual_rate: U256,
	eligible_collateral: Balance,
	zero_stake: ZeroStakeDebt<Balance>,
}

impl<Balance: FixedPointOperand + Default + CheckedAdd> VaultContribution<Balance> {
	fn of(vault: Option<&Vault<Balance>>) -> Result<Self, ArithmeticError> {
		let Some(vault) = vault else { return Ok(Self::default()) };
		let accrual_rate = math::accrual_rate(vault.debt.principal, vault.annual_rate);
		let staked = !vault.redistribution_stake.is_zero();
		let zero_stake = if staked {
			ZeroStakeDebt::default()
		} else {
			ZeroStakeDebt {
				debt: vault.debt.principal.ensure_add(vault.debt.interest)?,
				accrual_rate,
				accrual_offset: math::interest_numerator(accrual_rate, vault.last_interest_time)
					.and_then(|clock| clock.checked_add(U256::from(vault.interest_prepaid)))
					.ok_or(ArithmeticError::Overflow)?,
			}
		};
		Ok(Self {
			principal: vault.debt.principal,
			interest: vault.debt.interest,
			accrual_rate,
			stake: vault.redistribution_stake,
			stake_accrual_rate: math::accrual_rate(vault.redistribution_stake, vault.annual_rate),
			eligible_collateral: if staked { vault.collateral } else { Balance::zero() },
			zero_stake,
		})
	}
}

impl<Balance> Vault<Balance> {
	/// Returns whether the rate-change cooldown has passed.
	pub(crate) const fn cooldown_elapsed(
		&self,
		config: &BranchConfig<Balance>,
		now: Millis,
	) -> bool {
		now.saturating_sub(self.last_rate_update) >= config.rate_adjustment_cooldown
	}
}

impl<Balance: Ord + Saturating + Copy> Vault<Balance> {
	/// The debt/collateral pair the CR gates read.
	pub fn position(&self) -> DebtCollateral<Balance> {
		DebtCollateral { debt: self.debt.total(), collateral: self.collateral }
	}
}

impl<Balance: Ord + Saturating + Copy + Zero + One> Vault<Balance> {
	/// Returns the values for one redemption step.
	///
	/// Projection and execution use this snapshot to keep all fields consistent. The branch
	/// parameters it carries are the ones `FinalRecovery` pricing consults.
	pub(crate) fn redemption_snapshot(
		&self,
		status: VaultStatus,
		config: &BranchConfig<Balance>,
	) -> stablecoin_primitives::RedemptionStepSnapshot<Balance> {
		stablecoin_primitives::RedemptionStepSnapshot {
			status,
			debt: self.debt.total(),
			collateral: self.collateral,
			redistribution_penalty: config.liquidation.redistribution_penalty,
			initial_collateralization_ratio: config.initial_collateralization_ratio,
			minimum_debt: config.minimum_debt,
		}
	}
}

/// Risk parameters for one branch.
#[derive(
	Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo, Clone, PartialEq, Eq, Debug,
)]
pub struct BranchConfig<Balance> {
	/// Ratio below which a vault may be liquidated or moved into final recovery.
	pub minimum_collateralization_ratio: FixedU128,
	/// Minimum vault ratio after borrowing or withdrawing collateral.
	pub initial_collateralization_ratio: FixedU128,
	/// Branch ratio below which safety mode begins.
	pub safety_collateralization_ratio: FixedU128,
	/// Maximum branch debt.
	pub debt_ceiling: Balance,
	/// Minimum debt for an active vault.
	pub minimum_debt: Balance,
	/// Lowest annual rate allowed for a vault.
	pub minimum_borrow_rate: FixedU128,
	/// Highest annual rate allowed for a vault.
	pub maximum_borrow_rate: FixedU128,
	/// Time period used to calculate upfront fees.
	pub upfront_fee_period: Millis,
	/// Minimum time between rate changes that do not charge an upfront fee.
	pub rate_adjustment_cooldown: Millis,
	/// Minimum time between a paid final-recovery entry and the next paid entry in this branch.
	pub final_recovery_reward_cooldown: Millis,
	/// Penalties, keeper compensation, and direct-JIT limits used during liquidation.
	pub liquidation: LiquidationConfig<Balance>,
}

/// A way one [`BranchConfig`] contradicts itself or the assets it names.
#[derive(Encode, Decode, DecodeWithMemTracking, TypeInfo, PalletError, PartialEq, Eq, Debug)]
pub enum BranchConfigDefect {
	/// The liquidation ratio is above the borrow ratio, so every new vault opens liquidatable.
	LiquidationRatioAboveInitial,
	/// The liquidation ratio is above the safety ratio, so the branch liquidates before it
	/// enters safety mode.
	LiquidationRatioAboveSafety,
	/// The rate band is inverted, so no rate a vault could pick is inside it.
	MinimumBorrowRateAboveMaximum,
	/// The debt floor is zero, so a vault could open owing nothing and never be dormant.
	ZeroMinimumDebt,
	/// The debt floor is under the stablecoin's minimum balance, so the smallest vault could
	/// not be paid what it borrows.
	MinimumDebtBelowStableMinimum,
	/// Offsetting costs the borrower more than redistribution, inverting the waterfall order.
	OffsetPenaltyAboveRedistribution,
	/// The keeper's share of a seizure outgrows the offset penalty funding it.
	KeeperPercentExceedsPenalty,
	/// Keeper compensation is larger than the offset penalty on the smallest vault.
	KeeperCompensationExceedsPenalty,
}

impl<Balance: AtLeast32BitUnsigned + Copy> BranchConfig<Balance> {
	/// Checks this configuration is consistent, returning the first way it contradicts itself.
	///
	/// Every amount here is denominated in the branch's own assets, so its magnitude is the
	/// creator's choice; `stable_minimum` is the one yardstick the stablecoin itself provides.
	/// This rejects only the combinations that contradict each other and so cannot describe a
	/// working branch. Runtime-owned floors live in [`BranchConfigBounds::ensure_within`].
	pub(crate) fn ensure_consistent(
		&self,
		stable_minimum: Balance,
	) -> Result<(), BranchConfigDefect> {
		// A liquidation ratio above the borrow or safety ratio would open
		// vaults that are already liquidatable.
		ensure!(
			self.minimum_collateralization_ratio <= self.initial_collateralization_ratio,
			BranchConfigDefect::LiquidationRatioAboveInitial
		);
		ensure!(
			self.minimum_collateralization_ratio <= self.safety_collateralization_ratio,
			BranchConfigDefect::LiquidationRatioAboveSafety
		);
		// An empty rate band leaves no rate a vault could open or re-rate at, which stops
		// borrowing as surely as a zero debt limit does.
		ensure!(
			self.minimum_borrow_rate <= self.maximum_borrow_rate,
			BranchConfigDefect::MinimumBorrowRateAboveMaximum
		);
		self.ensure_vault_floors(stable_minimum)?;
		// Offsetting must stay the cheaper waterfall step, or liquidators
		// would prefer redistribution.
		ensure!(
			self.liquidation.offset_penalty <= self.liquidation.redistribution_penalty,
			BranchConfigDefect::OffsetPenaltyAboveRedistribution
		);
		self.ensure_keeper_compensation()
	}

	/// Checks the debt floor describes a vault worth carrying.
	///
	/// The floor is all that stands between a branch and unbounded dust vaults. Each vault is
	/// a storage row, a sorted-list node, and a step a redemption may walk, and a vault owing
	/// less than the stablecoin's minimum balance pays for none of it. Measuring against the
	/// stablecoin's own minimum holds every branch to the same rule rather than the same number.
	fn ensure_vault_floors(&self, stable_minimum: Balance) -> Result<(), BranchConfigDefect> {
		// A zero debt floor also makes every husk active, since a vault is dormant exactly
		// while it owes less than the floor.
		ensure!(!self.minimum_debt.is_zero(), BranchConfigDefect::ZeroMinimumDebt);
		ensure!(
			self.minimum_debt >= stable_minimum,
			BranchConfigDefect::MinimumDebtBelowStableMinimum
		);
		Ok(())
	}

	/// Checks keeper compensation is not paid out of the pool's principal cover.
	fn ensure_keeper_compensation(&self) -> Result<(), BranchConfigDefect> {
		let penalty_rate = FixedU128::from(self.liquidation.offset_penalty);
		let keeper_rate = FixedU128::from(self.liquidation.keeper_percent_compensation);
		// Per unit of debt the seizure is `1 + offset_penalty` and the spare part is
		// `offset_penalty`. Both rates convert exactly, so this holds at every vault size.
		let seizure_rate = FixedU128::one().saturating_add(penalty_rate);
		ensure!(
			keeper_rate.saturating_mul(seizure_rate) <= penalty_rate,
			BranchConfigDefect::KeeperPercentExceedsPenalty
		);
		// Mirrors the rounding the waterfall applies: seizure rounds the penalty up, the
		// keeper's percentage share rounds down, and the cap applies to their sum. A cap
		// inside the penalty is what makes the terms payable in full, not what makes them
		// invalid.
		let penalty = self.liquidation.offset_penalty.mul_ceil(self.minimum_debt);
		let seizure = self.minimum_debt.saturating_add(penalty);
		let take = self
			.liquidation
			.keeper_flat_compensation_value
			.saturating_add(self.liquidation.keeper_percent_compensation.mul_floor(seizure))
			.min(self.liquidation.keeper_compensation_cap_value);
		ensure!(take <= penalty, BranchConfigDefect::KeeperCompensationExceedsPenalty);
		Ok(())
	}
}

/// Exact interest a branch accrued, net of the interest its vaults store, over
/// `math::INTEREST_DENOMINATOR`.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnattributedInterest {
	/// Interest the branch accrued that no vault stores yet.
	Accrued(U256),
	/// Interest vaults store ahead of the branch, as their charges round up. Never zero.
	Advanced(U256),
}

impl Default for UnattributedInterest {
	fn default() -> Self {
		Self::Accrued(U256::zero())
	}
}

impl UnattributedInterest {
	/// Returns the signed value plus `add` minus `sub`, or `None` on overflow.
	pub(crate) fn checked_add_sub(self, add: U256, sub: U256) -> Option<Self> {
		let (accrued, advanced) = match self {
			Self::Accrued(amount) => (amount.checked_add(add)?, sub),
			Self::Advanced(amount) => (add, amount.checked_add(sub)?),
		};
		let variant = if accrued >= advanced { Self::Accrued } else { Self::Advanced };
		Some(variant(accrued.abs_diff(advanced)))
	}

	/// Returns the accrued amount, which is zero while vaults run ahead.
	pub(crate) fn accrued(self) -> U256 {
		let Self::Accrued(amount) = self else { return U256::zero() };
		amount
	}

	/// Returns the value modulo one whole unit: the fraction the next accrual builds on.
	pub(crate) fn remainder(self) -> u128 {
		let unit = U256::from(math::INTEREST_DENOMINATOR);
		let Self::Advanced(amount) = self else { return (self.accrued() % unit).low_u128() };
		((unit - amount % unit) % unit).low_u128()
	}
}

/// Debt totals for one branch.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Clone, PartialEq, Eq, Debug, Default)]
pub struct BranchDebt<Balance> {
	/// Principal stored across all vaults.
	pub principal: Balance,
	/// Liquidated principal assigned through the per-stake accumulator but not yet materialized.
	pub pending_redistribution_principal: Balance,
	/// Interest and fees stored across all vaults.
	pub attributed_interest: Balance,
	/// Interest the branch accrued and no vault stores yet, or that vaults store ahead of it.
	pub unattributed_interest: UnattributedInterest,
	/// Exact accrual rate of the branch's principal, `Σ principal · rate-inner`.
	pub accrual_rate: U256,
	/// Pending redistribution's subset of [`Self::accrual_rate`].
	pub pending_redistribution_accrual_rate: U256,
	/// Branch interest time of the last aggregate interest update.
	pub last_interest_time: Millis,
}

impl<Balance: FixedPointOperand + Saturating> BranchDebt<Balance> {
	/// Returns the interest and fees minted by the branch and not yet repaid.
	pub fn interest(&self) -> Balance {
		self.attributed_interest.saturating_add(self.pending_interest_attribution())
	}

	/// Returns the minted aggregate interest not yet attributed to vault debt.
	pub fn pending_interest_attribution(&self) -> Balance {
		let units = math::split_interest(self.unattributed_interest.accrued());
		units.map_or_else(Balance::max_value, |(units, _)| units)
	}

	/// Returns all debt owed by the branch.
	pub fn outstanding(&self) -> Balance {
		self.principal
			.saturating_add(self.pending_redistribution_principal)
			.saturating_add(self.interest())
	}

	/// Returns whether all attributed interest state is zero.
	pub(crate) fn interest_ledger_settled(&self) -> bool {
		self.pending_interest_attribution().is_zero() &&
			self.accrual_rate.is_zero() &&
			self.pending_redistribution_accrual_rate.is_zero()
	}
}

impl<Balance: FixedPointOperand + Saturating + CheckedAdd + CheckedSub> BranchDebt<Balance> {
	/// Records interest the branch `accrued` and a vault was `charged`, which row replacement
	/// then stores. Returns the units to issue: each side first offsets what the other is ahead by.
	pub(crate) fn record_interest(&mut self, accrued: U256, charged: Balance) -> Option<Balance> {
		// Touches within one block and charges covered by prepaid interest move nothing.
		if accrued.is_zero() && charged.is_zero() {
			return Some(Zero::zero());
		}
		let next = self
			.unattributed_interest
			.checked_add_sub(accrued, math::debt_numerator(charged))?;
		let (units, _) = math::split_interest::<Balance>(next.accrued())?;
		let issued = self.attributed_interest.checked_add(&charged)?.checked_add(&units)?;
		let new_interest = issued.checked_sub(&self.interest())?;
		self.unattributed_interest = next;
		Some(new_interest)
	}
}

/// Stablecoin-wide realized debt and projection of unminted aggregate interest.
///
/// Kept in step by `commit_branch` so `accrued_stablecoin_debt` is O(1)
/// instead of a walk over the uncapped branch registry.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, PartialEq, Eq, Debug, Default)]
pub struct StablecoinDebtState<Balance> {
	/// Realized debt summed across every branch issuing the stablecoin.
	pub outstanding: Balance,
	/// Σ `accrual_rate` over the coin's non-frozen branches.
	pub active_accrual_rate: U256,
	/// Interest accrued up to `last_update` but not yet minted anywhere, over
	/// `math::INTEREST_DENOMINATOR`, so every branch's share adds and subtracts exactly.
	pub pending_interest: U256,
	/// Time the projection was last advanced.
	pub last_update: Millis,
}

impl<Balance: Zero> StablecoinDebtState<Balance> {
	/// Returns whether the record carries no debt and no projected interest, so it need not be
	/// stored.
	pub fn is_empty(&self) -> bool {
		self.outstanding.is_zero() &&
			self.active_accrual_rate.is_zero() &&
			self.pending_interest.is_zero()
	}
}

/// Redistribution stake totals for one branch.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Clone, PartialEq, Eq, Debug, Default)]
pub struct RedistributionStakeTotals<Balance> {
	/// Total stake of eligible vaults.
	pub total: Balance,
	/// Exact sum of each eligible vault's `stake · annual_rate`.
	pub accrual_rate: U256,
	/// Eligible vault collateral plus collateral still pending in redistribution custody.
	pub collateral_basis: Balance,
	/// Total stake captured after the latest redistribution.
	pub snapshot_total: Balance,
	/// Stake-bearing collateral captured after the latest redistribution.
	pub snapshot_collateral: Balance,
}

/// Debt of the rows that hold no redistribution stake.
///
/// A liquidation subtracts it from the branch debt to price its recipients without walking the
/// recovery queue. It covers every zero-stake row, not only recovery members: a collateral-free
/// row outside the queue cannot absorb a share either. Pending redistribution belongs entirely
/// to positive stake. Time is the branch interest clock, so a freeze needs no adjustment.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Clone, Default, PartialEq, Eq, Debug)]
pub struct ZeroStakeDebt<Balance> {
	/// Recorded principal and interest, `Σ debt`.
	pub debt: Balance,
	/// `Σ principal · rate-inner`.
	pub accrual_rate: U256,
	/// `Σ (accrual rate · last interest time + interest prepaid)`: what the rows' own clocks and
	/// prepaid excess take off `accrual_rate · time`.
	pub accrual_offset: U256,
}

impl<Balance: FixedPointOperand + CheckedAdd + CheckedSub> ZeroStakeDebt<Balance> {
	/// Returns the totals with one row's contribution moved from `old` to `new`.
	fn shifted(&self, old: &Self, new: &Self) -> Result<Self, ArithmeticError> {
		Ok(Self {
			debt: shifted(self.debt, old.debt, new.debt)?,
			accrual_rate: shifted(self.accrual_rate, old.accrual_rate, new.accrual_rate)?,
			accrual_offset: shifted(self.accrual_offset, old.accrual_offset, new.accrual_offset)?,
		})
	}

	/// Debt at branch interest time, in interest numerator units. Subtract prepaid
	/// interest from the entire position, even when it exceeds new accrual.
	pub(crate) fn debt_numerator(&self, time: Millis) -> Option<U256> {
		math::debt_numerator(self.debt)
			.checked_add(math::interest_numerator(self.accrual_rate, time)?)?
			.checked_sub(self.accrual_offset)
	}
}

/// Accounting state for one branch.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Clone, PartialEq, Eq, Debug)]
pub struct BranchState<AccountId, Balance> {
	/// Total collateral held by vault owners or waiting for redistribution.
	pub total_collateral: Balance,
	/// Branch debt totals.
	pub debt: BranchDebt<Balance>,
	/// Debt of rows with no eligible stake.
	pub zero_stake: ZeroStakeDebt<Balance>,
	/// Branch redistribution stake totals.
	pub stakes: RedistributionStakeTotals<Balance>,
	/// Current lazy redistribution totals.
	pub redistribution: RedistributionAccumulators,
	/// Redistributed collateral held by the branch account until vaults materialize it.
	pub pending_redistribution_collateral: Balance,
	/// Wall-clock origin used to calculate branch interest time.
	///
	/// Frozen periods move this value forward so interest does not accrue while frozen.
	pub interest_epoch: Millis,
	/// Dormant vault that must be redeemed before the rate list.
	pub dormant_redemption_target: Option<AccountId>,
	/// Time of the latest paid final-recovery entry in this branch.
	pub last_final_recovery_entry: Option<Millis>,
	/// Frozen state, if the branch is frozen.
	pub frozen: Option<FrozenState>,
}

impl<AccountId, Balance: Default + Zero> BranchState<AccountId, Balance> {
	/// Creates empty state for a new branch.
	pub fn fresh(now: Millis) -> Self {
		Self {
			total_collateral: Balance::zero(),
			debt: BranchDebt::default(),
			zero_stake: ZeroStakeDebt::default(),
			stakes: RedistributionStakeTotals::default(),
			redistribution: RedistributionAccumulators::default(),
			pending_redistribution_collateral: Balance::zero(),
			interest_epoch: now,
			dormant_redemption_target: None,
			last_final_recovery_entry: None,
			frozen: None,
		}
	}
}

impl<AccountId, Balance> BranchState<AccountId, Balance> {
	/// Returns why the branch is frozen, or `None` if it is not.
	pub fn frozen_reason(&self) -> Option<FrozenReason> {
		self.frozen.map(|frozen| frozen.reason)
	}

	/// Returns whether a new final-recovery entry pays its keeper at `now`.
	pub(crate) const fn final_recovery_reward_due(
		&self,
		config: &BranchConfig<Balance>,
		now: Millis,
	) -> bool {
		match self.last_final_recovery_entry {
			None => true,
			Some(entered_at) => {
				now.saturating_sub(entered_at) >= config.final_recovery_reward_cooldown
			},
		}
	}

	/// Returns branch interest time at `now`.
	///
	/// Time before branch creation and time spent frozen are excluded.
	pub fn interest_time(&self, now: Millis) -> Millis {
		let current_frozen =
			self.frozen.as_ref().map_or(0, |state| now.saturating_sub(state.entered_at));
		now.saturating_sub(self.interest_epoch).saturating_sub(current_frozen)
	}
}

impl<AccountId: PartialEq, Balance> BranchState<AccountId, Balance> {
	/// Clears the dormant redemption target if it matches `owner`.
	pub(crate) fn release_dormant_target(&mut self, owner: &AccountId) {
		if self.dormant_redemption_target.as_ref() == Some(owner) {
			self.dormant_redemption_target = None;
		}
	}

	/// Sets `owner` as the dormant redemption target.
	///
	/// Returns `false` if another owner already holds the slot.
	pub(crate) fn try_park_dormant_target(&mut self, owner: AccountId) -> bool {
		match &self.dormant_redemption_target {
			Some(existing) if existing != &owner => false,
			_ => {
				self.dormant_redemption_target = Some(owner);
				true
			},
		}
	}
}

impl<
		AccountId,
		Balance: FixedPointOperand + Saturating + CheckedAdd + CheckedSub + One + Default,
	> BranchState<AccountId, Balance>
{
	/// Replace one vault's complete contribution to the branch totals.
	///
	/// `None` is the zero contribution, so the same checked primitive handles
	/// creation, mutation, and removal. Underflow means the branch/vault
	/// accounting was already inconsistent; it must not be hidden by saturating
	/// arithmetic.
	pub(crate) fn replace_vault(
		&mut self,
		before: Option<&Vault<Balance>>,
		after: Option<&Vault<Balance>>,
	) -> Result<(), ArithmeticError> {
		let before = VaultContribution::of(before)?;
		let after = VaultContribution::of(after)?;
		let principal = shifted(self.debt.principal, before.principal, after.principal)?;
		let attributed_interest =
			shifted(self.debt.attributed_interest, before.interest, after.interest)?;
		let accrual_rate =
			shifted(self.debt.accrual_rate, before.accrual_rate, after.accrual_rate)?;
		let stake = shifted(self.stakes.total, before.stake, after.stake)?;
		let stake_accrual_rate =
			shifted(self.stakes.accrual_rate, before.stake_accrual_rate, after.stake_accrual_rate)?;
		let collateral_basis = shifted(
			self.stakes.collateral_basis,
			before.eligible_collateral,
			after.eligible_collateral,
		)?;
		let zero_stake = self.zero_stake.shifted(&before.zero_stake, &after.zero_stake)?;
		self.zero_stake = zero_stake;
		self.debt.principal = principal;
		self.debt.attributed_interest = attributed_interest;
		self.debt.accrual_rate = accrual_rate;
		self.stakes.total = stake;
		self.stakes.accrual_rate = stake_accrual_rate;
		self.stakes.collateral_basis = collateral_basis;
		Ok(())
	}

	/// Recomputes one vault's stake from the latest redistribution snapshots.
	///
	/// Snapshot correction makes redistribution shares independent of collateral touch order.
	/// Nonzero collateral maps to at least one stake unit. `None` identifies arithmetic overflow.
	pub(crate) fn stake_for(&self, collateral: Balance) -> Option<Balance> {
		if collateral.is_zero() {
			return Some(Balance::zero());
		}
		if self.stakes.snapshot_collateral.is_zero() {
			return Some(collateral);
		}
		let stake = stablecoin_primitives::mul_div_floor(
			collateral,
			self.stakes.snapshot_total,
			self.stakes.snapshot_collateral,
		)?;
		// An eligible vault needs nonzero stake to receive liability and drain the final residue.
		if stake.is_zero() {
			return Some(Balance::one());
		}
		Some(stake)
	}

	/// Removes a materialized redistribution share from the branch-side pending pools.
	pub(crate) fn consume_redistribution(
		&mut self,
		redistribution: DebtCollateral<Balance>,
		accrual_rate: U256,
	) -> Result<(), ArithmeticError> {
		self.move_pending(redistribution, accrual_rate, false)
			.ok_or(ArithmeticError::Underflow)
	}

	/// Posts to (`post`) or takes from the pending redistribution pools.
	///
	/// Recording and consuming a redistribution move the same five fields in opposite directions.
	fn move_pending(
		&mut self,
		amounts: DebtCollateral<Balance>,
		accrual_rate: U256,
		post: bool,
	) -> Option<()> {
		let balance = |current: Balance, amount: Balance| {
			if post {
				current.checked_add(&amount)
			} else {
				current.checked_sub(&amount)
			}
		};
		let rate = |current: U256| {
			if post {
				current.checked_add(accrual_rate)
			} else {
				current.checked_sub(accrual_rate)
			}
		};
		self.debt.pending_redistribution_principal =
			balance(self.debt.pending_redistribution_principal, amounts.debt)?;
		self.pending_redistribution_collateral =
			balance(self.pending_redistribution_collateral, amounts.collateral)?;
		self.stakes.collateral_basis = balance(self.stakes.collateral_basis, amounts.collateral)?;
		self.debt.pending_redistribution_accrual_rate =
			rate(self.debt.pending_redistribution_accrual_rate)?;
		self.debt.accrual_rate = rate(self.debt.accrual_rate)?;
		Some(())
	}

	/// Records one liquidation residual in the per-stake accumulators.
	///
	/// Pending pools retain the complete principal and collateral. Increments round down, so
	/// vaults never claim more than the pools hold, and the final stake bearer receives the
	/// residue.
	///
	/// Returns `None` on overflow, and when no stake exists to receive the residual. Callers rule
	/// the second case out first, so `None` reaching them means overflow.
	pub(crate) fn record_redistribution(
		&mut self,
		redistributed: DebtCollateral<Balance>,
		now: Millis,
	) -> Option<()> {
		if self.stakes.total.is_zero() {
			return None;
		}
		let principal_per_stake =
			FixedU128::checked_from_rational(redistributed.debt, self.stakes.total)?;
		let collateral_per_stake =
			FixedU128::checked_from_rational(redistributed.collateral, self.stakes.total)?;
		// Posted from the stored increment, which is what vaults claim against, and rounded down
		// so the projection never runs ahead of what vaults will owe.
		let increment = U256::from(principal_per_stake.into_inner());
		let posted_accrual_rate =
			math::scale_wide(self.stakes.accrual_rate, increment, math::Direction::Down)?;
		let principal_time = increment.checked_mul(U256::from(self.interest_time(now)))?;

		self.redistribution = RedistributionAccumulators {
			collateral_per_stake: self
				.redistribution
				.collateral_per_stake
				.checked_add(&collateral_per_stake)?,
			principal_per_stake: self
				.redistribution
				.principal_per_stake
				.checked_add(&principal_per_stake)?,
			principal_time_per_stake: self
				.redistribution
				.principal_time_per_stake
				.checked_add(principal_time)?,
		};
		self.move_pending(redistributed, posted_accrual_rate, true)?;
		self.stakes.snapshot_total = self.stakes.total;
		self.stakes.snapshot_collateral = self.stakes.collateral_basis;
		Some(())
	}

	/// Returns whether no vault liability remains.
	///
	/// Interest is paid before principal, so a live branch cannot have interest without principal.
	/// Use [`Self::is_removable`] to also check debt-free vaults, collateral, and stake.
	pub(crate) fn is_empty_of_liability(&self) -> bool {
		self.debt.principal.is_zero() && self.debt.pending_redistribution_principal.is_zero()
	}

	/// Returns whether the branch has no debt, stake, or collateral.
	pub(crate) fn is_removable(&self) -> bool {
		self.debt.outstanding().is_zero() &&
			self.debt.interest_ledger_settled() &&
			self.debt.unattributed_interest == UnattributedInterest::default() &&
			self.stakes.total.is_zero() &&
			self.pending_redistribution_collateral.is_zero() &&
			self.total_collateral.is_zero()
	}
}

/// Update to one branch parameter.
#[derive(Encode, Decode, DecodeWithMemTracking, TypeInfo, Clone, Copy, PartialEq, Eq, Debug)]
pub enum BranchConfigUpdate<Balance> {
	/// Sets the liquidation and final recovery ratio.
	///
	/// Applies to every existing vault at once: raising it makes vaults below the new ratio
	/// liquidatable.
	MinimumCollateralizationRatio(FixedU128),
	/// Sets the ratio required after borrowing or withdrawing collateral.
	///
	/// Existing vaults below the new ratio stay open and keep their status. Only their next
	/// borrow or collateral withdrawal must reach it.
	InitialCollateralizationRatio(FixedU128),
	/// Sets the branch safety-mode ratio.
	SafetyCollateralizationRatio(FixedU128),
	/// Sets the maximum branch debt.
	DebtCeiling(Balance),
	/// Sets the minimum debt for an active vault.
	///
	/// Existing vaults keep their status. An active vault already below the new minimum stays in
	/// the rate list until a redemption lowers its debt or a full repayment clears it. It then
	/// becomes dormant if collateral remains, or closes if empty. Its partial repayments must
	/// leave at least the new minimum, and its borrows must raise the principal to it.
	MinimumDebt(Balance),
	/// Sets the allowed annual rate range.
	BorrowRateBounds {
		/// Lowest allowed rate.
		min: FixedU128,
		/// Highest allowed rate.
		max: FixedU128,
	},
	/// Sets the period used to calculate upfront fees.
	UpfrontFeePeriod(Millis),
	/// Sets the rate-change cooldown.
	RateAdjustmentCooldown(Millis),
	/// Sets the minimum time between a paid final-recovery entry and the next paid entry.
	FinalRecoveryRewardCooldown(Millis),
	/// Sets the extra collateral seized for debt cancelled by an offset.
	OffsetPenalty(Permill),
	/// Sets the flat keeper compensation, in stablecoin value.
	KeeperFlatCompensationValue(Balance),
	/// Sets the share of seized collateral added to the flat keeper compensation.
	KeeperPercentCompensation(Permill),
	/// Sets the maximum keeper compensation, in stablecoin value.
	KeeperCompensationCapValue(Balance),
	/// Sets the smallest direct keeper contribution.
	MinimumJitContribution(Balance),
	/// Sets the extra collateral assigned to redistributed debt.
	RedistributionPenalty(Permill),
}

impl<Balance: PartialOrd + Copy> BranchConfigUpdate<Balance> {
	/// Applies this update to `config`.
	pub(crate) const fn apply_to(self, config: &mut BranchConfig<Balance>) {
		match self {
			Self::MinimumCollateralizationRatio(v) => config.minimum_collateralization_ratio = v,
			Self::InitialCollateralizationRatio(v) => config.initial_collateralization_ratio = v,
			Self::SafetyCollateralizationRatio(v) => config.safety_collateralization_ratio = v,
			Self::DebtCeiling(v) => config.debt_ceiling = v,
			Self::MinimumDebt(v) => config.minimum_debt = v,
			Self::BorrowRateBounds { min, max } => {
				config.minimum_borrow_rate = min;
				config.maximum_borrow_rate = max;
			},
			Self::UpfrontFeePeriod(v) => config.upfront_fee_period = v,
			Self::RateAdjustmentCooldown(v) => config.rate_adjustment_cooldown = v,
			Self::FinalRecoveryRewardCooldown(v) => config.final_recovery_reward_cooldown = v,
			Self::OffsetPenalty(v) => config.liquidation.offset_penalty = v,
			Self::KeeperFlatCompensationValue(v) => {
				config.liquidation.keeper_flat_compensation_value = v
			},
			Self::KeeperPercentCompensation(v) => {
				config.liquidation.keeper_percent_compensation = v
			},
			Self::KeeperCompensationCapValue(v) => {
				config.liquidation.keeper_compensation_cap_value = v
			},
			Self::MinimumJitContribution(v) => config.liquidation.minimum_jit_contribution = v,
			Self::RedistributionPenalty(v) => config.liquidation.redistribution_penalty = v,
		}
	}

	/// Returns the same parameter carrying the value `config` holds for it.
	///
	/// Read before [`Self::apply_to`], this is the value the update replaces.
	pub(crate) const fn current_in(self, config: &BranchConfig<Balance>) -> Self {
		let liquidation = &config.liquidation;
		match self {
			Self::MinimumCollateralizationRatio(_) => {
				Self::MinimumCollateralizationRatio(config.minimum_collateralization_ratio)
			},
			Self::InitialCollateralizationRatio(_) => {
				Self::InitialCollateralizationRatio(config.initial_collateralization_ratio)
			},
			Self::SafetyCollateralizationRatio(_) => {
				Self::SafetyCollateralizationRatio(config.safety_collateralization_ratio)
			},
			Self::DebtCeiling(_) => Self::DebtCeiling(config.debt_ceiling),
			Self::MinimumDebt(_) => Self::MinimumDebt(config.minimum_debt),
			Self::BorrowRateBounds { .. } => Self::BorrowRateBounds {
				min: config.minimum_borrow_rate,
				max: config.maximum_borrow_rate,
			},
			Self::UpfrontFeePeriod(_) => Self::UpfrontFeePeriod(config.upfront_fee_period),
			Self::RateAdjustmentCooldown(_) => {
				Self::RateAdjustmentCooldown(config.rate_adjustment_cooldown)
			},
			Self::FinalRecoveryRewardCooldown(_) => {
				Self::FinalRecoveryRewardCooldown(config.final_recovery_reward_cooldown)
			},
			Self::OffsetPenalty(_) => Self::OffsetPenalty(liquidation.offset_penalty),
			Self::KeeperFlatCompensationValue(_) => {
				Self::KeeperFlatCompensationValue(liquidation.keeper_flat_compensation_value)
			},
			Self::KeeperPercentCompensation(_) => {
				Self::KeeperPercentCompensation(liquidation.keeper_percent_compensation)
			},
			Self::KeeperCompensationCapValue(_) => {
				Self::KeeperCompensationCapValue(liquidation.keeper_compensation_cap_value)
			},
			Self::MinimumJitContribution(_) => {
				Self::MinimumJitContribution(liquidation.minimum_jit_contribution)
			},
			Self::RedistributionPenalty(_) => {
				Self::RedistributionPenalty(liquidation.redistribution_penalty)
			},
		}
	}

	/// Returns the administrator role required for this update.
	pub(crate) const fn required_level(&self) -> AdminLevel {
		match self {
			Self::MinimumCollateralizationRatio(_) |
			Self::InitialCollateralizationRatio(_) |
			Self::SafetyCollateralizationRatio(_) |
			Self::DebtCeiling(_) |
			Self::BorrowRateBounds { .. } => AdminLevel::Emergency,
			Self::MinimumDebt(_) |
			Self::UpfrontFeePeriod(_) |
			Self::RateAdjustmentCooldown(_) |
			Self::FinalRecoveryRewardCooldown(_) |
			Self::OffsetPenalty(_) |
			Self::KeeperFlatCompensationValue(_) |
			Self::KeeperPercentCompensation(_) |
			Self::KeeperCompensationCapValue(_) |
			Self::MinimumJitContribution(_) |
			Self::RedistributionPenalty(_) => AdminLevel::Full,
		}
	}

	/// Returns whether this update only reduces risk.
	///
	/// A defensive update raises ratio limits, lowers the debt limit, or narrows the rate range.
	/// Nothing else is defensive: an update that needs a full administrator changes what the
	/// branch charges or seizes, which is a policy decision rather than a risk reduction.
	/// [`required_level`] turns an emergency administrator away from those before this is asked,
	/// so the `false` below is what keeps the answer right if that order ever changes.
	///
	/// [`required_level`]: BranchConfigUpdate::required_level
	pub(crate) fn is_defensive(&self, config: &BranchConfig<Balance>) -> bool {
		match self {
			Self::MinimumCollateralizationRatio(v) => *v >= config.minimum_collateralization_ratio,
			Self::InitialCollateralizationRatio(v) => *v >= config.initial_collateralization_ratio,
			Self::SafetyCollateralizationRatio(v) => *v >= config.safety_collateralization_ratio,
			Self::DebtCeiling(v) => *v <= config.debt_ceiling,
			Self::BorrowRateBounds { min, max } => {
				*max <= config.maximum_borrow_rate && *min >= config.minimum_borrow_rate
			},
			Self::MinimumDebt(_) |
			Self::UpfrontFeePeriod(_) |
			Self::RateAdjustmentCooldown(_) |
			Self::FinalRecoveryRewardCooldown(_) |
			Self::OffsetPenalty(_) |
			Self::KeeperFlatCompensationValue(_) |
			Self::KeeperPercentCompensation(_) |
			Self::KeeperCompensationCapValue(_) |
			Self::MinimumJitContribution(_) |
			Self::RedistributionPenalty(_) => false,
		}
	}
}

/// Limits for branch configuration.
#[derive(Encode, TypeInfo)]
pub struct BranchConfigBounds {
	/// Lowest allowed liquidation and final recovery ratio.
	pub min_minimum_collateralization_ratio: FixedU128,
	/// Lowest allowed ratio after borrowing or withdrawing collateral.
	pub min_initial_collateralization_ratio: FixedU128,
	/// Lowest allowed branch safety-mode ratio.
	pub min_safety_collateralization_ratio: FixedU128,
	/// Highest allowed annual rate.
	pub max_borrow_rate: FixedU128,
}

/// A runtime limit in [`BranchConfigBounds`] that a branch configuration breaches.
///
/// Reported through `Error::ConfigOutsideEnvelope`.
#[derive(Encode, Decode, DecodeWithMemTracking, TypeInfo, PalletError, PartialEq, Eq, Debug)]
pub enum BoundViolation {
	/// The liquidation ratio is below the runtime's floor.
	MinimumCollateralizationRatioTooLow,
	/// The borrow ratio is below the runtime's floor.
	InitialCollateralizationRatioTooLow,
	/// The safety-mode ratio is below the runtime's floor.
	SafetyCollateralizationRatioTooLow,
	/// The annual rate cap is above the runtime's ceiling.
	BorrowRateTooHigh,
}

impl BranchConfigBounds {
	/// Checks `config` is within every limit, returning the first one it breaches.
	pub(crate) fn ensure_within<Balance>(
		&self,
		config: &BranchConfig<Balance>,
	) -> Result<(), BoundViolation> {
		ensure!(
			config.minimum_collateralization_ratio >= self.min_minimum_collateralization_ratio,
			BoundViolation::MinimumCollateralizationRatioTooLow
		);
		ensure!(
			config.initial_collateralization_ratio >= self.min_initial_collateralization_ratio,
			BoundViolation::InitialCollateralizationRatioTooLow
		);
		ensure!(
			config.safety_collateralization_ratio >= self.min_safety_collateralization_ratio,
			BoundViolation::SafetyCollateralizationRatioTooLow
		);
		ensure!(
			config.maximum_borrow_rate <= self.max_borrow_rate,
			BoundViolation::BorrowRateTooHigh
		);
		Ok(())
	}
}

/// Administrator role for one branch.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AdminLevel {
	/// May manage all branch settings and lifecycle actions.
	Full,
	/// May freeze the branch or reduce risk.
	Emergency,
}

impl AdminLevel {
	/// Returns whether this role may act where `required` is needed.
	///
	/// A full administrator holds every emergency power as well.
	pub(crate) const fn satisfies(self, required: Self) -> bool {
		match (self, required) {
			(Self::Full, Self::Full | Self::Emergency) | (Self::Emergency, Self::Emergency) => true,
			(Self::Emergency, Self::Full) => false,
		}
	}

	/// Returns whether this role may only apply updates that reduce risk.
	pub(crate) const fn may_only_reduce_risk(self) -> bool {
		match self {
			Self::Full => false,
			Self::Emergency => true,
		}
	}
}

/// Administrator accounts for one branch.
#[derive(
	Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo, Clone, PartialEq, Eq, Debug,
)]
pub struct BranchAdmins<AccountId> {
	/// Account with full control of the branch.
	pub full_admin: AccountId,
	/// Account allowed to freeze the branch or reduce risk.
	pub emergency_admin: AccountId,
}

impl<AccountId> BranchAdmins<AccountId> {
	/// Maps both accounts with `f` while preserving their roles.
	pub fn try_map<Target, E>(
		self,
		f: impl Fn(AccountId) -> Result<Target, E>,
	) -> Result<BranchAdmins<Target>, E> {
		Ok(BranchAdmins {
			full_admin: f(self.full_admin)?,
			emergency_admin: f(self.emergency_admin)?,
		})
	}
}

/// Complete record for one registered branch.
///
/// It is created and removed as one record.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo)]
pub struct Branch<AccountId, Balance, Consideration> {
	/// Branch risk parameters.
	pub config: BranchConfig<Balance>,
	/// Branch accounting state.
	pub state: BranchState<AccountId, Balance>,
	/// Branch administrator accounts.
	pub admins: BranchAdmins<AccountId>,
	/// Creator and refundable deposit, if one was charged.
	pub deposit: Option<(AccountId, Consideration)>,
}

/// Moves `current` from `old` to `new` without going below zero in between.
fn shifted<N: EnsureAdd + EnsureSub>(current: N, old: N, new: N) -> Result<N, ArithmeticError> {
	current.ensure_sub(old)?.ensure_add(new)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn make_branch_state(principal: u128, accrual_rate: U256) -> BranchState<u64, u128> {
		BranchState {
			debt: BranchDebt { principal, accrual_rate, ..BranchDebt::default() },
			..BranchState::fresh(0)
		}
	}

	#[test]
	fn replace_vault_rejects_inconsistent_preimage_without_partial_update() {
		let rate = FixedU128::from_rational(3u128, 10u128);
		let mut state = make_branch_state(0, U256::zero());
		let before = Vault {
			collateral: 0,
			debt: DebtBreakdown { interest: 0, principal: 1 },
			annual_rate: rate,
			last_interest_time: 0,
			interest_prepaid: 0,
			last_rate_update: 0,
			redistribution_stake: 0,
			redistribution_checkpoint: RedistributionAccumulators::default(),
		};
		let state_before = state.clone();

		assert_eq!(state.replace_vault(Some(&before), None), Err(ArithmeticError::Underflow));
		assert_eq!(state, state_before);
	}
}
