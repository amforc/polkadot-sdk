//! Vault status, index, settlement, and removal transitions.

use super::{Commit, VaultOp};
use crate::{
	liquidation::final_recovery_keeper_reward,
	math,
	pallet::{BalanceOf, Config, Error, Event, Pallet},
	recovery,
	types::{DebtCollateral, Vault, VaultStatus},
};
use frame::{
	arithmetic::{ArithmeticError, EnsureFixedPointNumber},
	deps::sp_core::U256,
	prelude::*,
	traits::DefensiveOption,
};
use linked_list_interface::{Outcome, Position as ListPosition, SortedListInterface};
use stablecoin_primitives::RedemptionStepSnapshot;

/// The stake bearers a redistribution would land on.
pub(crate) struct Recipients<Balance> {
	/// Their debt, with pending redistribution and accrued interest.
	debt: Balance,
	/// The oracle value of their collateral, with pending redistribution.
	value: Balance,
}

impl<T: Config> VaultOp<T> {
	/// Checks whether the touched vault is eligible for ordinary liquidation.
	pub(crate) fn ensure_liquidatable(&self) -> DispatchResult {
		ensure!(!self.status.is_final_recovery(), Error::<T>::VaultInFinalRecovery);
		let cr = self.ctx.collateralization_ratio(&self.vault.position())?;
		ensure!(
			cr < self.ctx.branch.config.minimum_collateralization_ratio,
			Error::<T>::VaultNotLiquidatable
		);
		ensure!(!self.is_only_stake_bearer(), Error::<T>::LastVaultCannotBeLiquidated);
		Ok(())
	}

	/// The branch clock is current and the source has claimed its pending shares.
	/// Remove advances and excluded positions at the same precision before rounding.
	/// Individually touching the recipients can charge up to one extra unit per row
	/// as prepaid interest. Those advances do not count towards exact accrued debt.
	fn recipient_debt_numerator(&self) -> Result<U256, DispatchError> {
		let state = &self.ctx.branch.state;
		let debt = &state.debt;
		let stored = debt.principal.ensure_add(debt.pending_redistribution_principal)?;
		let stored = math::debt_numerator(stored.ensure_add(debt.attributed_interest)?);
		let mut excluded = state
			.zero_stake
			.debt_numerator(debt.last_interest_time)
			.ok_or(ArithmeticError::Overflow)?;
		if !self.vault.redistribution_stake.is_zero() {
			let source = math::debt_numerator(self.vault.debt.total())
				.ensure_sub(U256::from(self.vault.interest_prepaid))?;
			excluded.ensure_add_assign(source)?;
		}
		let recipients = debt.unattributed_interest.checked_add_sub(stored, excluded);
		Ok(recipients.ok_or(ArithmeticError::Overflow)?.accrued())
	}

	/// Returns the recipients only when they cannot absorb the quoted residual.
	/// A full offset skips capacity arithmetic altogether.
	pub(crate) fn refused_redistribution(
		&self,
		transfer: DebtCollateral<BalanceOf<T>>,
	) -> Result<Option<Recipients<BalanceOf<T>>>, DispatchError> {
		if transfer.debt.is_zero() {
			return Ok(None);
		}
		let state = &self.ctx.branch.state;
		let recipients = self.recipient_debt_numerator()?;
		let collateral = state.stakes.collateral_basis.ensure_sub(self.vault.collateral)?;
		// Price each leg separately so their fractional remainders cannot combine.
		let price = self.ctx.price()?;
		let value = price.ensure_mul_int(collateral)?;
		let delivered = price.ensure_mul_int(transfer.collateral)?;
		// Keep both sides in interest numerator units. An overflowing requirement
		// exceeds any representable collateral value.
		let available = math::debt_numerator(value.ensure_add(delivered)?);
		let total = recipients.ensure_add(math::debt_numerator(transfer.debt))?;
		let mcr = self.ctx.branch.config.minimum_collateralization_ratio;
		let required = math::scale_wide(total, U256::from(mcr.into_inner()), math::Direction::Up);
		if required.is_some_and(|minimum| available >= minimum) {
			return Ok(None);
		}
		let debt = math::interest_units_ceil(recipients).ok_or(ArithmeticError::Overflow)?;
		Ok(Some(Recipients { debt, value }))
	}

	/// Commits a liquidation whose residual stays on the vault.
	///
	/// `retained` is everything the offsets left, quoted surplus included. A vault still below
	/// MCR joins the recovery queue whatever the reward cooldown, and only a paid `keeper_reward`
	/// resets it. A busy redemption slot must never block the liquidation or displace its
	/// occupant.
	pub(crate) fn finish_refusal(
		mut self,
		retained: DebtCollateral<BalanceOf<T>>,
		recipients: &Recipients<BalanceOf<T>>,
		keeper_reward: BalanceOf<T>,
	) -> DispatchResult {
		debug_assert!(!retained.debt.is_zero());
		self.cancel_debt(self.vault.debt.total().ensure_sub(retained.debt)?)?;
		self.remove_collateral(self.vault.collateral.ensure_sub(retained.collateral)?)?;
		debug_assert_eq!(self.vault.position(), retained);
		let ratio = self.ctx.collateralization_ratio(&retained)?;
		if ratio < self.ctx.branch.config.minimum_collateralization_ratio {
			self.join_recovery_queue()?;
			debug_assert!(self.vault.redistribution_stake.is_zero());
			if !keeper_reward.is_zero() {
				self.ctx.branch.state.last_final_recovery_entry = Some(self.ctx.now);
			}
		} else if self.status.is_active() &&
			self.ctx.branch.state.dormant_redemption_target.is_none()
		{
			self.reconcile_after_debt_reduction()?;
		}
		Pallet::<T>::deposit_event(Event::RedistributionRefused {
			collateral_id: self.collateral_id().clone(),
			stable_id: self.stable_id().clone(),
			owner: self.owner.clone(),
			retained,
			recipient_debt: recipients.debt,
			recipient_value: recipients.value,
			status: self.status,
		});
		self.persist(false)
	}

	/// Returns the current values needed for one redemption step.
	pub(crate) fn redemption_snapshot(&self) -> RedemptionStepSnapshot<BalanceOf<T>> {
		self.vault.redemption_snapshot(self.status, &self.ctx.branch.config)
	}

	/// Exposes a dormant vault's redemption dust without displacing another slot holder.
	///
	/// The loaded vault already includes pending redistribution and interest. At or above the
	/// debt minimum it must be activated instead; below par it needs liquidation or recovery.
	pub(crate) fn nominate_dormant(&mut self) -> DispatchResult {
		ensure!(self.status.is_dormant(), Error::<T>::InvalidVaultStatus);
		let debt = self.vault.debt.total();
		ensure!(!debt.is_zero(), Error::<T>::DebtNotDust);
		ensure!(debt < self.ctx.branch.config.minimum_debt, Error::<T>::DebtNotDust);
		let cr = self.ctx.collateralization_ratio(&self.vault.position())?;
		ensure!(cr >= FixedU128::one(), Error::<T>::UnsafeCollateralizationRatio);
		self.sync_dormant_target()
	}

	/// Moves a dormant vault back to the rate list.
	pub(crate) fn activate(&mut self, hint: ListPosition<T::AccountId>) -> DispatchResult {
		ensure!(self.status.is_dormant(), Error::<T>::InvalidVaultStatus);
		ensure!(
			self.vault.debt.total() >= self.ctx.branch.config.minimum_debt,
			Error::<T>::DebtBelowMinimum
		);
		self.join_rate_index(hint)
	}

	pub(super) fn join_rate_index(&mut self, hint: ListPosition<T::AccountId>) -> DispatchResult {
		self.leave_position()?;
		self.index_insert(hint)?;
		self.set_status(VaultStatus::Active)
	}

	fn go_dormant(&mut self) -> DispatchResult {
		self.leave_position()?;
		self.sync_dormant_target()?;
		self.set_status(VaultStatus::Dormant)
	}

	fn join_recovery_queue(&mut self) -> DispatchResult {
		self.leave_position()?;
		recovery::append::<T>(self.collateral_id(), self.stable_id(), self.owner.clone())?;
		self.set_status(VaultStatus::FinalRecovery)
	}

	fn set_status(&mut self, new_status: VaultStatus) -> DispatchResult {
		let old_status = core::mem::replace(&mut self.status, new_status);
		if old_status == new_status {
			return Ok(());
		}
		self.sync_stake()?;
		Pallet::<T>::deposit_event(Event::VaultStatusChanged {
			collateral_id: self.ctx.collateral_id.clone(),
			stable_id: self.ctx.stable_id.clone(),
			owner: self.owner.clone(),
			old_status,
			new_status,
		});
		Ok(())
	}

	fn leave_position(&mut self) -> DispatchResult {
		match self.status {
			VaultStatus::Active => self.index_remove(),
			VaultStatus::FinalRecovery => {
				recovery::remove::<T>(self.collateral_id(), self.stable_id(), &self.owner)
			},
			VaultStatus::Dormant => {
				self.ctx.branch.state.release_dormant_target(&self.owner);
				Ok(())
			},
		}
	}

	/// Moves an active vault to its new rate-list position.
	pub(super) fn reindex(&mut self, hint: ListPosition<T::AccountId>) -> DispatchResult {
		ensure!(self.status.is_active(), Error::<T>::InvalidVaultStatus);
		let outcome = T::VaultLists::re_insert(
			self.ctx.rate_list(),
			self.owner.clone(),
			self.vault.annual_rate,
			hint,
		)
		.map_err(Pallet::<T>::map_error)?;
		if let Outcome::Relocated { steps } = outcome {
			self.hint_repair_steps.saturating_accrue(steps);
		}
		Ok(())
	}

	/// Moves the last unsafe eligible vault into final recovery and returns the reward paid.
	///
	/// Only a paid reward resets the cooldown.
	pub(crate) fn enter_final_recovery(
		&mut self,
		keeper: &T::AccountId,
	) -> Result<BalanceOf<T>, DispatchError> {
		let price = self.ctx.price()?;
		ensure!(
			matches!(self.status, VaultStatus::Active | VaultStatus::Dormant),
			Error::<T>::InvalidVaultStatus
		);
		self.ctx.ensure_below_mcr(&self.vault.position())?;
		ensure!(self.is_only_stake_bearer(), Error::<T>::NotLastEligibleVault);
		let reward_due = self
			.ctx
			.branch
			.state
			.final_recovery_reward_due(&self.ctx.branch.config, self.ctx.now);
		self.join_recovery_queue()?;
		debug_assert!(self.vault.redistribution_stake.is_zero());
		if !reward_due {
			return Ok(BalanceOf::<T>::zero());
		}
		let reward = self.pay_final_recovery_reward(keeper, price)?;
		if !reward.is_zero() {
			self.ctx.branch.state.last_final_recovery_entry = Some(self.ctx.now);
		}
		Ok(reward)
	}

	/// Pays the keeper unless the reward would take all collateral or the keeper cannot receive it.
	fn pay_final_recovery_reward(
		&mut self,
		keeper: &T::AccountId,
		price: FixedU128,
	) -> Result<BalanceOf<T>, DispatchError> {
		let reward = final_recovery_keeper_reward(
			self.vault.collateral,
			self.vault.debt.total(),
			price,
			&self.ctx.branch.config.liquidation,
		)
		.ok_or(ArithmeticError::Overflow)?;
		debug_assert!(reward <= self.vault.collateral);
		if reward.is_zero() || reward >= self.vault.collateral {
			return Ok(BalanceOf::<T>::zero());
		}
		if !Pallet::<T>::keeper_can_be_paid(self.collateral_id(), keeper, reward) {
			return Ok(BalanceOf::<T>::zero());
		}
		self.release_collateral(keeper, reward)?;
		self.remove_collateral(reward)?;
		Ok(reward)
	}

	/// Removes a safe vault from final recovery.
	pub(crate) fn exit_final_recovery(
		&mut self,
		hint: ListPosition<T::AccountId>,
	) -> DispatchResult {
		ensure!(self.status.is_final_recovery(), Error::<T>::InvalidVaultStatus);
		self.ctx.ensure_at_or_above_mcr(&self.vault.position())?;
		if self.vault.debt.total() >= self.ctx.branch.config.minimum_debt {
			self.join_rate_index(hint)
		} else {
			self.go_dormant()
		}
	}

	/// FinalRecovery debt stays available for recovery redemption, even below the debt minimum.
	pub(crate) fn reconcile_after_debt_reduction(&mut self) -> DispatchResult {
		let total = self.vault.debt.total();
		let dormant = match self.status {
			VaultStatus::Active | VaultStatus::Dormant => {
				total < self.ctx.branch.config.minimum_debt
			},
			VaultStatus::FinalRecovery => total.is_zero(),
		};
		if dormant {
			self.go_dormant()
		} else {
			Ok(())
		}
	}

	/// Parks a dormant vault that still owes debt as the redemption target and releases a
	/// debt-free one, which has nothing left to redeem.
	fn sync_dormant_target(&mut self) -> DispatchResult {
		if self.vault.debt.total().is_zero() {
			self.ctx.branch.state.release_dormant_target(&self.owner);
		} else {
			ensure!(
				self.ctx.branch.state.try_park_dormant_target(self.owner.clone()),
				Error::<T>::DormantTargetOccupied
			);
		}
		Ok(())
	}

	fn is_only_stake_bearer(&self) -> bool {
		self.ctx.branch.state.stakes.total == self.vault.redistribution_stake
	}

	/// Removes the vault from its index and takes its contribution out of every branch total.
	///
	/// `collateral_out` is the collateral that leaves the branch with the vault.
	fn detach(&mut self, collateral_out: BalanceOf<T>) -> DispatchResult {
		self.leave_position()?;
		self.ctx.realize_prepaid(self.vault.interest_prepaid)?;
		self.ctx.branch.state.replace_vault(Some(&self.vault), None)?;
		self.ctx.branch.state.total_collateral.ensure_sub_assign(collateral_out)?;
		Ok(())
	}

	/// Commits a liquidation and records the residual for redistribution.
	pub(crate) fn finish_liquidation(
		mut self,
		redistribution: DebtCollateral<BalanceOf<T>>,
	) -> DispatchResult {
		ensure!(redistribution.debt <= self.vault.debt.total(), Error::<T>::InvalidLiquidationPlan);
		let collateral_out = self
			.vault
			.collateral
			.checked_sub(&redistribution.collateral)
			.ok_or(Error::<T>::InvalidLiquidationPlan)?;
		self.detach(collateral_out)?;
		if !redistribution.is_zero() {
			// The liquidation gate refuses the only stake bearer, so another stake is left to
			// absorb the residual. A zero total here is corruption, not an overflow.
			let has_recipients = !self.ctx.branch.state.stakes.total.is_zero();
			has_recipients.then_some(()).defensive_ok_or(DispatchError::Corruption)?;
			self.ctx
				.branch
				.state
				.record_redistribution(redistribution, self.ctx.now)
				.ok_or(Error::<T>::RedistributionWouldOverflow)?;
		}
		self.persist(true)
	}

	/// Closes a debt-free vault and commits its collateral release.
	///
	/// A redemption settlement commits exempt: it answers to no collateralization gate and
	/// carries no oracle price. It closes only a vault with neither debt nor collateral, so the
	/// branch ratio cannot move.
	pub(crate) fn finish_close(
		mut self,
		recipient: &T::AccountId,
		commit: Commit,
	) -> DispatchResult {
		let collateral = self.vault.collateral;
		// Only collateral-releasing exits need an unfrozen branch and a price. Empty-row
		// cleanup cannot worsen collateralization.
		if !collateral.is_zero() {
			self.ctx.ensure_not_frozen()?;
			if matches!(commit, Commit::Checked) {
				self.ctx.load_price()?;
			}
		}
		ensure!(self.vault.debt.total().is_zero(), Error::<T>::DebtOutstanding);
		self.detach(collateral)?;
		let branch_empties = self.ctx.branch.state.is_empty_of_liability();
		if branch_empties {
			let debt = &mut self.ctx.branch.state.debt;
			ensure!(debt.attributed_interest.is_zero(), DispatchError::Corruption);
			ensure!(debt.interest_ledger_settled(), DispatchError::Corruption);
			// An empty branch has no owner for a fraction of a unit or for charges ahead of it.
			debt.unattributed_interest = Default::default();
		}
		if !collateral.is_zero() {
			self.release_collateral(recipient, collateral)?;
		}

		Pallet::<T>::deposit_event(Event::VaultClosed {
			collateral_id: self.collateral_id().clone(),
			stable_id: self.stable_id().clone(),
			owner: self.owner.clone(),
			recipient: recipient.clone(),
			collateral,
		});
		// An empty branch has no collateralization ratio to protect.
		match commit {
			Commit::Checked if !collateral.is_zero() && !branch_empties => {
				self.ctx.ensure_mode_rules()?
			},
			Commit::Checked | Commit::Exempt => {},
		}
		self.persist(true)
	}

	/// Recomputes redistribution stake from the latest liquidation snapshot.
	///
	/// A debt-free Dormant vault remains eligible because redistribution can give it debt again.
	pub(super) fn sync_stake(&mut self) -> DispatchResult {
		let before = self.vault.clone();
		self.sync_stake_from(before)
	}

	/// Recomputes stake and replaces the specified accounting contribution.
	pub(super) fn sync_stake_from(&mut self, before: Vault<BalanceOf<T>>) -> DispatchResult {
		let target = if self.status.is_final_recovery() {
			BalanceOf::<T>::zero()
		} else {
			self.ctx
				.branch
				.state
				.stake_for(self.vault.collateral)
				.ok_or(ArithmeticError::Overflow)?
		};
		if before != self.vault || self.vault.redistribution_stake != target {
			self.vault.redistribution_stake = target;
			self.ctx.branch.state.replace_vault(Some(&before), Some(&self.vault))?;
		}
		Ok(())
	}
}
