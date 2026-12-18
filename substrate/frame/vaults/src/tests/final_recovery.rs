//! FinalRecovery queue behavior backed by `pallet-linked-list`.

use crate::{
	math::INTEREST_DENOMINATOR as UNIT,
	mock::*,
	tests::{
		assert_event, keeperless_branch, liquidation_outcome, percent, vault_events, vault_status,
		ONE_YEAR_MS,
	},
	UnattributedInterest::{Accrued, Advanced},
};
use frame::prelude::Pays;
use pallet_linked_list::SortedListInterface;
use stablecoin_primitives::VaultInterface;

/// Signs every fixture entry. It has no genesis balance, so its collateral is exactly what
/// recovery entries paid it.
const KEEPER: AccountId = 99;

/// What [`enter_recovery`] pays its keeper, priced as the pool-covered liquidation of the
/// fixture vault: 501 of debt at 5% seizes up to 5_270 at the crash price, so the whole 1_000
/// is seized, and the 10 flat converts to 100 plus 0.1% of the lot. The 260 penalty budget and
/// the cap are both larger.
const ENTRY_REWARD: Balance = 101;

fn low_recovery_price() -> FixedU128 {
	FixedU128::from_rational(1u128, 10u128)
}

fn enter_recovery(who: AccountId, rate: FixedU128) {
	set_price(DOT, DEFAULT_PRICE);
	assert_ok!(open(who, DOT, STABLE, 1_000, 500, rate));
	set_price(DOT, low_recovery_price());
	assert_ok!(enter_final_recovery(KEEPER, DOT, STABLE, who));
}

/// Returns `(owner, keeper, amount)` for every `FinalRecoveryRewardPaid` event of the block.
fn reward_events() -> Vec<(AccountId, AccountId, Balance)> {
	vault_events()
		.into_iter()
		.filter_map(|event| match event {
			crate::Event::FinalRecoveryRewardPaid { owner, keeper, amount, .. } => {
				Some((owner, keeper, amount))
			},
			_ => None,
		})
		.collect()
}

#[test]
fn final_recovery_queue_is_fifo_across_multiple_vaults() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(1));
		enter_recovery(2, percent(2));
		enter_recovery(3, percent(3));

		assert_eq!(
			LinkedList::iter_from_tail(VaultList::FinalRecovery(DOT, STABLE), 10),
			alloc::vec![1, 2, 3]
		);
		assert_eq!(
			<crate::Pallet<Test> as VaultInterface>::next_redemption_target(&DOT, &STABLE, None)
				.map(|(owner, _status)| owner),
			Some(1)
		);
		// The timestamp and cooldown apply to the branch. Thus, only the first entry pays.
		assert_eq!(collateral_balance(DOT, KEEPER), ENTRY_REWARD);
		assert_eq!(market_state(DOT, STABLE).last_final_recovery_entry, Some(Timestamp::get()));
	});
}

#[test]
fn enter_final_recovery_is_an_idempotent_noop() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));
		advance_time(ONE_YEAR_MS);
		assert_ok!(set_governance_frozen(ADMIN, DOT, STABLE, true));

		// Nothing moves, including the keeper reward and the event log, so
		// the caller is neither paid nor excused the fee.
		let post_info;
		assert_storage_noop!(
			post_info = enter_final_recovery(KEEPER, DOT, STABLE, 1).expect("a no-op succeeds")
		);

		assert_eq!(post_info.pays_fee, Pays::Yes);
	});
}

#[test]
fn final_recovery_entry_hands_the_branch_to_the_pool_once() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));
		assert_eq!(RecoveryHeadOffsets::get(), vec![(DOT, STABLE)]);

		assert_ok!(enter_final_recovery(KEEPER, DOT, STABLE, 1));
		set_price(DOT, DEFAULT_PRICE);
		assert_ok!(open(2, DOT, STABLE, 1_000, 500, percent(5)));
		assert_noop!(
			enter_final_recovery(KEEPER, DOT, STABLE, 2),
			crate::Error::<Test>::CollateralizationRatioTooHealthy
		);

		assert_eq!(RecoveryHeadOffsets::get(), vec![(DOT, STABLE)]);
	});
}

// Entering final recovery is the resolution a liquidation could not deliver, so it pays the
// keeper the liquidation reward out of the vault, and the vault keeps only the rest.
#[test]
fn final_recovery_entry_pays_the_keeper_from_the_vault() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		assert_eq!(collateral_balance(DOT, KEEPER), 0, "keeper is fresh");

		enter_recovery(1, percent(5));

		let remaining = 1_000 - ENTRY_REWARD;
		assert_eq!(collateral_balance(DOT, KEEPER), ENTRY_REWARD);
		let vault = vault(DOT, STABLE, 1);
		assert_eq!(vault.collateral, remaining);
		assert_eq!(reward_events(), vec![(1, KEEPER, ENTRY_REWARD)]);
		System::assert_has_event(RuntimeEvent::Vaults(crate::Event::VaultStatusChanged {
			collateral_id: DOT,
			stable_id: STABLE,
			owner: 1,
			old_status: crate::types::VaultStatus::Active,
			new_status: crate::types::VaultStatus::FinalRecovery,
		}));
	});
}

// A keeper that meets `LastVaultCannotBeLiquidated` loses nothing by switching calls: the two
// resolutions of identical vaults pay identical rewards.
#[test]
fn final_recovery_entry_pays_what_liquidation_pays() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		assert_ok!(open(1, DOT, STABLE, 1_000, 500, percent(5)));
		assert_ok!(open(2, DOT, STABLE, 1_000, 500, percent(5)));
		// The pool covers the first liquidation whole, so nothing redistributes onto vault 2.
		ActiveSpCapacity::set(&1_000);
		set_price(DOT, low_recovery_price());
		let liquidator_before = collateral_balance(DOT, 3);
		let entrant_before = collateral_balance(DOT, 4);

		assert_ok!(liquidate(3, DOT, STABLE, 1, 0, 0));
		let post_info =
			enter_final_recovery(4, DOT, STABLE, 2).expect("last vault enters recovery");

		let liquidation_reward = liquidation_outcome().keeper_reward;
		assert_eq!(liquidation_reward, ENTRY_REWARD);
		assert_eq!(collateral_balance(DOT, 3) - liquidator_before, liquidation_reward);
		assert_eq!(collateral_balance(DOT, 4) - entrant_before, liquidation_reward);
		assert_eq!(post_info.pays_fee, Pays::No);
		assert_eq!(reward_events().last(), Some(&(2, 4, ENTRY_REWARD)));
	});
}

// Exit is permissionless and unpaid. Without a cooldown, a caller can repeatedly move a vault
// across the MCR and collect rewards. Only a paid entry resets the branch cooldown: an unpaid one
// must not push the next honest keeper's reward further out.
#[test]
fn final_recovery_reward_cooldown_blocks_flipping() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));
		assert_eq!(collateral_balance(DOT, KEEPER), ENTRY_REWARD);
		let first_entry = market_state(DOT, STABLE).last_final_recovery_entry.expect("stamped");
		let cooldown = market_config(DOT, STABLE).final_recovery_reward_cooldown;
		let flip = |keeper: AccountId| {
			set_price(DOT, DEFAULT_PRICE);
			assert_ok!(exit_final_recovery(keeper, DOT, STABLE, 1));
			set_price(DOT, low_recovery_price());
			enter_final_recovery(keeper, DOT, STABLE, 1).expect("eligible entry succeeds")
		};

		// Inside the cooldown the flip moves the vault, stays fee-free, pays nothing, and leaves
		// the timestamp where the paid entry put it.
		advance_time(cooldown / 2);
		let post_info = flip(KEEPER);

		assert_eq!(post_info.pays_fee, Pays::No);
		assert!(vault_status(DOT, STABLE, 1).is_final_recovery());
		assert_eq!(reward_events(), vec![(1, KEEPER, ENTRY_REWARD)]);
		assert_eq!(collateral_balance(DOT, KEEPER), ENTRY_REWARD);
		assert_eq!(held(DOT, 1), 1_000 - ENTRY_REWARD);
		assert_eq!(market_state(DOT, STABLE).last_final_recovery_entry, Some(first_entry));

		// One cooldown from the paid entry is sufficient, unpaid flips in between notwithstanding.
		// The re-entry is priced on what the vault still holds: the flat 100 plus 0.1% of 899,
		// which rounds to nothing. This paid entry moves the timestamp.
		advance_time(cooldown / 2);
		flip(KEEPER);

		assert_eq!(reward_events(), vec![(1, KEEPER, ENTRY_REWARD), (1, KEEPER, 100)]);
		assert_eq!(collateral_balance(DOT, KEEPER), ENTRY_REWARD + 100);
		assert_eq!(held(DOT, 1), 1_000 - ENTRY_REWARD - 100);
		assert_eq!(
			market_state(DOT, STABLE).last_final_recovery_entry,
			Some(first_entry + cooldown)
		);

		// A branch may switch the protection off, after which every entry pays.
		assert_ok!(crate::Pallet::<Test>::set_param(
			RuntimeOrigin::signed(ADMIN),
			DOT,
			STABLE,
			crate::types::BranchConfigUpdate::FinalRecoveryRewardCooldown(0)
		));
		flip(KEEPER);

		assert_eq!(collateral_balance(DOT, KEEPER), ENTRY_REWARD + 100 + 100);
	});
}

#[test]
fn last_unsafe_dormant_enters_recovery_and_releases_its_slot() {
	ExtBuilder::default().build_and_execute(|| {
		let config = crate::BranchConfig { upfront_fee_period: 0, ..default_branch_config() };
		register_market_with(DOT, STABLE, DEFAULT_PRICE, config);
		assert_ok!(open(1, DOT, STABLE, 1_040, 500, percent(5)));
		assert_ok!(redeem(DOT, STABLE, 3, 400));
		assert_eq!(vault(DOT, STABLE, 1).debt.total(), 100);
		assert_eq!(vault(DOT, STABLE, 1).collateral, 1_000);
		assert_eq!(market_state(DOT, STABLE).dormant_redemption_target, Some(1));

		// Even the last Dormant vault must be strictly below MCR, not merely at it.
		set_price(DOT, FixedU128::from_rational(11, 100));
		assert_noop!(
			enter_final_recovery(KEEPER, DOT, STABLE, 1),
			crate::Error::<Test>::CollateralizationRatioTooHealthy
		);
		set_price(DOT, FixedU128::from_rational(1, 100));
		assert_noop!(
			liquidate(KEEPER, DOT, STABLE, 1, 0, 0),
			crate::Error::<Test>::LastVaultCannotBeLiquidated
		);

		assert_ok!(enter_final_recovery(KEEPER, DOT, STABLE, 1));

		assert!(vault_status(DOT, STABLE, 1).is_final_recovery());
		assert_eq!(vault(DOT, STABLE, 1).debt.total(), 100);
		assert_eq!(market_state(DOT, STABLE).dormant_redemption_target, None);
		assert_eq!(LinkedList::iter_from_tail(VaultList::FinalRecovery(DOT, STABLE), 10), vec![1]);
		assert_event(crate::Event::VaultStatusChanged {
			collateral_id: DOT,
			stable_id: STABLE,
			owner: 1,
			old_status: crate::VaultStatus::Dormant,
			new_status: crate::VaultStatus::FinalRecovery,
		});
	});
}

#[test]
fn unsafe_dormant_with_another_stake_bearer_uses_liquidation() {
	ExtBuilder::default().build_and_execute(|| {
		let config = crate::BranchConfig { upfront_fee_period: 0, ..default_branch_config() };
		register_market_with(DOT, STABLE, DEFAULT_PRICE, config);
		assert_ok!(open(1, DOT, STABLE, 1_000, 500, percent(5)));
		assert_ok!(open(2, DOT, STABLE, 1_000, 500, percent(5)));
		assert_ok!(repay(2, DOT, STABLE, 2, None));
		assert_ok!(redeem(DOT, STABLE, 3, 400));
		// The liquidation below must clear a pointer that is really set.
		assert_eq!(market_state(DOT, STABLE).dormant_redemption_target, Some(1));
		set_price(DOT, low_recovery_price());

		// A debt-free husk still counts as another stake bearer.
		assert_noop!(
			enter_final_recovery(KEEPER, DOT, STABLE, 1),
			crate::Error::<Test>::NotLastEligibleVault
		);

		assert_ok!(liquidate(KEEPER, DOT, STABLE, 1, 0, 0));

		assert!(!vault_exists(DOT, STABLE, 1));
		assert_eq!(market_state(DOT, STABLE).dormant_redemption_target, None);
		assert!(LinkedList::iter_from_tail(VaultList::FinalRecovery(DOT, STABLE), 10).is_empty());
	});
}

// A reward that would take every collateral unit is skipped. The vault still enters recovery,
// keeps its collateral, pays no fee, and leaves the reward cooldown untouched.
#[test]
fn exhausting_recovery_reward_is_skipped_and_the_vault_still_enters() {
	ExtBuilder::default().build_and_execute(|| {
		let config = crate::BranchConfig { upfront_fee_period: 0, ..default_branch_config() };
		register_market_with(DOT, STABLE, DEFAULT_PRICE, config.clone());
		assert_ok!(open(1, DOT, STABLE, 1_000, 500, percent(5)));
		let price = FixedU128::from_rational(1, 100);
		set_price(DOT, price);
		assert_eq!(
			crate::liquidation::final_recovery_keeper_reward(
				1_000,
				500,
				price,
				&config.liquidation
			),
			Some(1_000)
		);

		let post_info =
			enter_final_recovery(KEEPER, DOT, STABLE, 1).expect("recovery still enters");

		assert_eq!(post_info.pays_fee, Pays::No);
		assert_eq!(reward_events(), vec![]);
		assert_eq!(collateral_balance(DOT, KEEPER), 0);
		assert_eq!(vault(DOT, STABLE, 1).collateral, 1_000);
		assert_eq!(vault(DOT, STABLE, 1).debt.total(), 500);
		assert!(vault_status(DOT, STABLE, 1).is_final_recovery());
		assert_eq!(market_state(DOT, STABLE).last_final_recovery_entry, None);
		assert_eq!(LinkedList::iter_from_tail(VaultList::FinalRecovery(DOT, STABLE), 10), vec![1]);
	});
}

// A debt-free Dormant vault remains a redistribution recipient. Thus, another vault is not the
// last eligible recipient and cannot enter final recovery.
#[test]
fn debt_free_husk_keeps_the_branch_out_of_final_recovery() {
	keeperless_branch().build_and_execute(|| {
		// The lower rate makes account 1 the first redemption target.
		assert_ok!(open(1, DOT, STABLE, 1_000, 500, percent(1)));
		assert_ok!(open(2, DOT, STABLE, 1_000, 500, percent(2)));
		assert_ok!(redeem(DOT, STABLE, 4, 501));
		let husk_before = vault(DOT, STABLE, 1);
		assert_eq!(husk_before.debt.total(), 0);
		assert_eq!(husk_before.collateral, 950);
		assert!(vault_status(DOT, STABLE, 1).is_dormant());

		set_price(DOT, FixedU128::from_rational(1u128, 2u128));
		assert_noop!(
			enter_final_recovery(99, DOT, STABLE, 2),
			crate::Error::<Test>::NotLastEligibleVault
		);

		assert_ok!(liquidate(99, DOT, STABLE, 2, 0, 0));
		assert_ok!(poke(9, DOT, STABLE, 1));

		// The sole recipient must drain both pending pools.
		let husk = vault(DOT, STABLE, 1);
		assert_eq!(husk.debt.principal, 501);
		assert_eq!(husk.collateral, 950 + 1_000);
		let state = market_state(DOT, STABLE);
		assert_eq!(state.debt.pending_redistribution_principal, 0);
		assert_eq!(state.pending_redistribution_collateral, 0);
		// Redistribution does not reactivate a Dormant vault.
		assert!(vault_status(DOT, STABLE, 1).is_dormant());
		assert!(LinkedList::iter_from_tail(VaultList::FinalRecovery(DOT, STABLE), 10).is_empty());
	});
}

// A healthy Active vault takes neither transition: entry would pay a keeper out of a healthy
// owner's collateral, and the vault is not in the FIFO to exit.
#[test]
fn final_recovery_transitions_reject_a_healthy_active_vault() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		// Price 10 → CR = 1000·10/500 = 2000% ≫ MCR 110%, far too healthy for FR.
		assert_ok!(open(1, DOT, STABLE, 1_000, 500, percent(5)));

		assert_noop!(
			enter_final_recovery(99, DOT, STABLE, 1),
			crate::Error::<Test>::CollateralizationRatioTooHealthy
		);
		assert_noop!(
			exit_final_recovery(99, DOT, STABLE, 1),
			crate::Error::<Test>::InvalidVaultStatus
		);
	});
}

// A governance freeze blocks both recovery transitions, ahead of every status, CR and
// last-eligible check.
#[test]
fn frozen_branch_rejects_final_recovery_transitions() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));
		// At the restored price vault 1 could exit, and the healthy vault 2 would fail entry as
		// too healthy: the freeze must reject both first.
		set_price(DOT, DEFAULT_PRICE);
		assert_ok!(open(2, DOT, STABLE, 1_000, 500, percent(5)));
		assert_ok!(set_governance_frozen(ADMIN, DOT, STABLE, true));

		assert_noop!(enter_final_recovery(99, DOT, STABLE, 2), crate::Error::<Test>::BranchFrozen);
		assert_noop!(exit_final_recovery(99, DOT, STABLE, 1), crate::Error::<Test>::BranchFrozen);
	});
}

// Final recovery is the only status that suspends redistribution eligibility. A settlement
// that leaves residual collateral keeps the owner's claim on it as a Dormant vault.
#[test]
fn redemption_zeroing_final_recovery_vault_makes_it_dormant() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));
		// Restore the price so the recipient's collateral payout is affordable.
		set_price(DOT, DEFAULT_PRICE);
		let full = vault(DOT, STABLE, 1).debt.total();

		assert_ok!(redeem_from(DOT, STABLE, 1, 7, full));

		System::assert_has_event(RuntimeEvent::Vaults(crate::Event::VaultStatusChanged {
			collateral_id: DOT,
			stable_id: STABLE,
			owner: 1,
			old_status: crate::types::VaultStatus::FinalRecovery,
			new_status: crate::types::VaultStatus::Dormant,
		}));
		assert!(vault_status(DOT, STABLE, 1).is_dormant());
		assert!(LinkedList::iter_from_tail(VaultList::FinalRecovery(DOT, STABLE), 10).is_empty());
		// The redemption prices the collateral the entry reward left: 501 of debt at 10 takes 50.
		let residual = 1_000 - ENTRY_REWARD - 50;
		let vault = vault(DOT, STABLE, 1);
		assert_eq!(vault.debt.total(), 0);
		assert_eq!(vault.collateral, residual);
		assert_eq!(vault.redistribution_stake, residual);
		assert_eq!(market_state(DOT, STABLE).debt.interest(), 0);
	});
}

// FinalRecovery owns last-vault settlement, so neither the owner nor an ordinary liquidation may
// move the vault while it is queued.
#[test]
fn final_recovery_blocks_borrow_withdraw_rate_change_and_liquidation() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));

		assert_noop!(borrow(1, DOT, STABLE, 100, None), crate::Error::<Test>::VaultInFinalRecovery);
		assert_noop!(
			withdraw_collateral(1, DOT, STABLE, 1, None),
			crate::Error::<Test>::VaultInFinalRecovery
		);
		assert_noop!(
			change_rate(1, DOT, STABLE, percent(7)),
			crate::Error::<Test>::InvalidVaultStatus
		);
		assert_noop!(
			liquidate(9, DOT, STABLE, 1, 0, 0),
			crate::Error::<Test>::VaultInFinalRecovery
		);
	});
}

// Repayment burns stablecoin and can only raise the vault's ratio, the same reason it stays open
// in Safety Mode. A partial payoff leaves the vault queued and outside stake accounting.
#[test]
fn final_recovery_accepts_partial_repayment_and_stays_queued() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));
		let debt_before = vault(DOT, STABLE, 1).debt.total();

		assert_ok!(repay(1, DOT, STABLE, 1, Some(200)));

		let vault = vault(DOT, STABLE, 1);
		assert_eq!(vault.debt.total(), debt_before - 200);
		assert!(vault_status(DOT, STABLE, 1).is_final_recovery());
		assert_eq!(LinkedList::iter_from_tail(VaultList::FinalRecovery(DOT, STABLE), 10), vec![1]);
	});
}

// Repaying enough to clear the MCR is a legitimate rescue: the vault can then exit and rejoin
// the rate index with its stake restored.
#[test]
fn final_recovery_repayment_then_exit_rejoins_rate_index() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));

		// The 899 of collateral left after the entry reward is worth 449 at 0.5 against 501 of
		// debt: still below the 110% MCR.
		set_price(DOT, FixedU128::from_rational(1u128, 2u128));
		assert_noop!(
			exit_final_recovery(99, DOT, STABLE, 1),
			crate::Error::<Test>::CollateralizationRatioTooLow
		);

		// 449 of value over 301 of debt clears the MCR.
		assert_ok!(repay(1, DOT, STABLE, 1, Some(200)));
		assert_ok!(exit_final_recovery(99, DOT, STABLE, 1));

		assert!(vault_status(DOT, STABLE, 1).is_active());
		assert_eq!(vault(DOT, STABLE, 1).redistribution_stake, held(DOT, 1));
		assert!(LinkedList::iter_from_tail(VaultList::FinalRecovery(DOT, STABLE), 10).is_empty());
	});
}

// A full payoff resolves the vault the same way a full redemption does: it leaves the queue as a
// debt-free Dormant husk that keeps its collateral and rejoins stake accounting.
#[test]
fn final_recovery_full_repayment_leaves_dormant_husk() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));
		// Cover the upfront fee that the borrowed principal does not include.
		mint_stable(STABLE, 1, 10);

		assert_ok!(repay(1, DOT, STABLE, 1, None));

		System::assert_has_event(RuntimeEvent::Vaults(crate::Event::VaultStatusChanged {
			collateral_id: DOT,
			stable_id: STABLE,
			owner: 1,
			old_status: crate::types::VaultStatus::FinalRecovery,
			new_status: crate::types::VaultStatus::Dormant,
		}));
		assert!(vault_status(DOT, STABLE, 1).is_dormant());
		assert!(LinkedList::iter_from_tail(VaultList::FinalRecovery(DOT, STABLE), 10).is_empty());
		let residual = 1_000 - ENTRY_REWARD;
		let vault = vault(DOT, STABLE, 1);
		assert_eq!(vault.debt.total(), 0);
		assert_eq!(vault.collateral, residual);
		assert_eq!(vault.redistribution_stake, residual);
		assert!(vault_exists(DOT, STABLE, 1), "a husk with collateral is not closed");
	});
}

// A freeze must not lock owners out of the one action that can still rescue a recovery vault.
#[test]
fn frozen_branch_accepts_deposit_into_final_recovery_vault() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));
		assert_ok!(set_governance_frozen(ADMIN, DOT, STABLE, true));

		assert_ok!(deposit_collateral(2, DOT, STABLE, 1, 10_000));

		assert_eq!(held(DOT, 1), 1_000 - ENTRY_REWARD + 10_000);
		assert!(vault_status(DOT, STABLE, 1).is_final_recovery());
	});
}

// A sub-minimum exit parks the vault Dormant without touching the rate index, and the single
// dormant slot it takes cannot be displaced: a second such exit is rejected and that vault stays
// in FinalRecovery.
#[test]
fn exit_final_recovery_below_minimum_parks_dormant_once() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));
		enter_recovery(2, percent(5));
		// Restore price so CR sits comfortably above MCR after partial redemption.
		set_price(DOT, DEFAULT_PRICE);
		// Push both FR vaults below MinimumDebt (200) but non-zero, so they stay in the FR FIFO.
		assert_ok!(redeem_from(DOT, STABLE, 1, 99, 350));
		assert_ok!(redeem_from(DOT, STABLE, 2, 98, 350));
		assert_eq!(vault(DOT, STABLE, 1).debt.total(), 151); // 501 - 350, below MinimumDebt 200
		assert_eq!(vault(DOT, STABLE, 2).debt.total(), 151);

		// The Dormant-exit branch never re-inserts into the rate index, so the
		// hint is ignored. Pass a deliberately invalid one to prove it.
		assert_ok!(crate::Pallet::<Test>::exit_final_recovery(
			RuntimeOrigin::signed(99),
			DOT,
			STABLE,
			1,
			Position::between(999, 998)
		));

		// Vault is no longer in FR FIFO and not in the rate index — it's Dormant.
		assert!(vault_status(DOT, STABLE, 1).is_dormant());
		assert_eq!(
			LinkedList::iter_from_tail(VaultList::FinalRecovery(DOT, STABLE), 10),
			alloc::vec![2]
		);
		assert_eq!(market_state(DOT, STABLE).dormant_redemption_target, Some(1));

		// Vault 2 also needs the slot, but it is held by a different debt-bearing
		// vault → the exit is rejected and vault 2 stays in FinalRecovery.
		assert_noop!(
			exit_final_recovery(99, DOT, STABLE, 2),
			crate::Error::<Test>::DormantTargetOccupied
		);
	});
}

// Leaving the FIFO re-inserts the vault into the rate index, which needs caller-supplied hints,
// so a recovered price alone must not move the vault out on a touch.
#[test]
fn poke_does_not_exit_final_recovery() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));
		set_price(DOT, DEFAULT_PRICE);

		assert_ok!(poke(99, DOT, STABLE, 1));

		assert!(vault_status(DOT, STABLE, 1).is_final_recovery());

		assert_ok!(exit_final_recovery(99, DOT, STABLE, 1));

		assert!(vault_status(DOT, STABLE, 1).is_active());
	});
}

// The final-recovery FIFO blocks the Dormant target and the rate index. The fixture creates the
// Dormant target through the FIFO to preserve the normal lifecycle.
#[test]
fn redemption_queue_gates_on_final_recovery() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(1));
		enter_recovery(2, percent(2));
		enter_recovery(3, percent(3));

		set_price(DOT, DEFAULT_PRICE);
		assert_eq!(redeem(DOT, STABLE, 10, 350).expect("redeemed"), 1);
		assert_ok!(exit_final_recovery(99, DOT, STABLE, 1));
		assert!(vault_status(DOT, STABLE, 1).is_dormant());
		assert_eq!(market_state(DOT, STABLE).dormant_redemption_target, Some(1));

		assert_ok!(open(4, DOT, STABLE, 1_000, 500, percent(2)));
		assert_ok!(open(5, DOT, STABLE, 1_000, 500, percent(4)));

		assert_eq!(crate::Pallet::<Test>::redemption_queue(DOT, STABLE, 10), alloc::vec![2]);
	});
}

#[test]
fn final_recovery_re_entry_queues_behind_with_strict_priorities() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(1));
		enter_recovery(2, percent(2));

		// Exit 1 while priced back up, then push it under again: it re-enters
		// behind 2 — the queue is FIFO by entry time, not by first entry.
		set_price(DOT, DEFAULT_PRICE);
		assert_ok!(exit_final_recovery(42, DOT, STABLE, 1));
		set_price(DOT, low_recovery_price());
		assert_ok!(enter_final_recovery(KEEPER, DOT, STABLE, 1));

		assert_eq!(
			LinkedList::iter_from_tail(VaultList::FinalRecovery(DOT, STABLE), 10),
			alloc::vec![2, 1]
		);

		// The stored priorities stay strictly distinct (newest greatest), so
		// the linked list's permissionless re-anchoring can never legally
		// relocate a member.
		let list = VaultList::FinalRecovery(DOT, STABLE);
		let p1 = <LinkedList as SortedListInterface<VaultList, AccountId>>::priority(&list, &1)
			.expect("member");
		let p2 = <LinkedList as SortedListInterface<VaultList, AccountId>>::priority(&list, &2)
			.expect("member");
		assert!(p1 > p2, "re-entered vault must carry a strictly greater priority");
	});
}

// A settlement that pays out the whole collateral against the whole debt leaves an empty row.
// The pallet closes it: the row is removed, the deposit returns to the owner, and the branch
// forgets the vault. The close skips the mode gate, so it works in the stressed branch a
// recovery settlement usually runs in.
#[test]
fn full_settlement_of_a_final_recovery_vault_closes_it() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		enter_recovery(1, percent(5));
		assert!(vault_deposit_held(DOT, 1) > 0);

		let full =
			<crate::Pallet<Test> as VaultInterface>::project_redemption_snapshot(&DOT, &STABLE, &1)
				.expect("snapshot")
				.debt;
		let all_collateral = vault(DOT, STABLE, 1).collateral;
		assert_ok!(redeem_step(DOT, STABLE, 1, 7, full, all_collateral));

		assert!(!vault_exists(DOT, STABLE, 1));
		assert_eq!(held(DOT, 1), 0);
		assert_eq!(vault_deposit_held(DOT, 1), 0);
		assert!(LinkedList::iter_from_tail(VaultList::FinalRecovery(DOT, STABLE), 10).is_empty());
		assert_eq!(market_state(DOT, STABLE).dormant_redemption_target, None);
		System::assert_has_event(RuntimeEvent::Vaults(crate::Event::VaultClosed {
			collateral_id: DOT,
			stable_id: STABLE,
			owner: 1,
			recipient: 1,
			collateral: 0,
		}));
	});
}

// `try_state` rebuilds the zero-stake totals from recovery members and other collateral-free
// rows, so a total that drifts from its rows is caught wherever the drift came from.
#[test]
fn try_state_rejects_zero_stake_totals_that_drift_from_their_rows() {
	ExtBuilder::default().branch(DOT, STABLE).build_and_execute(|| {
		// given
		enter_recovery(1, percent(5));

		hypothetically!({
			// when
			mutate_branch_state(DOT, STABLE, |state| state.zero_stake.debt += 1);

			// then
			assert_eq!(
				crate::try_state::do_try_state::<Test>(),
				Err("zero-stake totals != Σ zero-stake rows".into())
			);
		});
	});
}

#[test]
fn refusal_keeps_collateral_on_a_frozen_asset_account() {
	ExtBuilder::default().branch(TOKEN_X, STABLE).build_and_execute(|| {
		set_price(TOKEN_X, DEFAULT_PRICE);
		for owner in [1, 2] {
			assert_ok!(open(owner, TOKEN_X, STABLE, 1_000, 500, percent(5)));
		}
		assert_ok!(Assets::freeze(RuntimeOrigin::signed(1), TOKEN_X_ID, 2));
		set_price(TOKEN_X, low_recovery_price());
		assert_ok!(liquidate(KEEPER, TOKEN_X, STABLE, 2, 0, 0));
		assert!(vault_status(TOKEN_X, STABLE, 2).is_final_recovery());
		assert_eq!(held(TOKEN_X, 2), 1_000 - ENTRY_REWARD);
	});
}

/// A branch at a 150% MCR with a 10% redistribution penalty, no upfront fee and no keeper
/// compensation cap value, so the capacity boundary lands on round numbers.
fn capacity_branch() -> ExtBuilder {
	let mut config = default_branch_config();
	config.upfront_fee_period = 0;
	config.minimum_collateralization_ratio = percent(150);
	config.initial_collateralization_ratio = percent(160);
	config.safety_collateralization_ratio = percent(170);
	config.liquidation.redistribution_penalty = Permill::from_percent(10);
	config.liquidation.keeper_compensation_cap_value = 0;
	ExtBuilder::default().branch_with(DOT, STABLE, config)
}

/// Opens vault 1 on `source` and vault 2 on `peer` collateral, each owing 1_000, at par.
///
/// The fixture needs an active pool capacity of 500. With the keeper's 200 of JIT and 100 of
/// pending capacity, the offsets cancel 800 at a 5% penalty and seize 840. That leaves 200 of
/// debt and 220 of collateral to redistribute.
fn open_pair_with_offsets(source: Balance, peer: Balance) {
	assert_ok!(open(1, DOT, STABLE, source, 1_000, percent(5)));
	assert_ok!(open(2, DOT, STABLE, peer, 1_000, percent(5)));
	mint_stable(STABLE, KEEPER, 300);
	PendingSpCapacity::set(&100);
	set_price(DOT, percent(100));
}

/// The peer collateral that lands the recipients of [`open_pair_with_offsets`] exactly on MCR:
/// with the 220 delivered it must cover the peer's 1_000 and the 200 transferred.
fn peer_at_mcr() -> Balance {
	market_config(DOT, STABLE)
		.minimum_collateralization_ratio
		.saturating_mul_int(1_000 + 200) -
		220
}

#[test]
fn redistribution_is_admitted_when_recipients_land_exactly_on_mcr() {
	capacity_branch().active_sp_capacity(500).build_and_execute(|| {
		// given
		open_pair_with_offsets(1_200, peer_at_mcr());

		// when
		assert_ok!(liquidate(KEEPER, DOT, STABLE, 1, 200, 0));

		// then
		let outcome = liquidation_outcome();
		assert!(!vault_exists(DOT, STABLE, 1));
		assert_eq!(outcome.redistribution, crate::DebtCollateral { debt: 200, collateral: 220 });
		assert_eq!(outcome.owner_surplus, 140);
	});
}

// One unit under the boundary refuses the whole transfer. The offsets settle as usual, and the
// vault keeps the 200 of debt with everything they did not seize, quoted surplus included: safe
// again on 360 of collateral, still unsafe on 280.
#[test]
fn refused_redistribution_leaves_the_residual_and_surplus_on_the_vault() {
	let entered = crate::Event::VaultStatusChanged {
		collateral_id: DOT,
		stable_id: STABLE,
		owner: 1,
		old_status: crate::VaultStatus::Active,
		new_status: crate::VaultStatus::FinalRecovery,
	};
	for (source, status, transition) in [
		(1_200, crate::VaultStatus::Active, None),
		(1_120, crate::VaultStatus::FinalRecovery, Some(entered)),
	] {
		capacity_branch().active_sp_capacity(500).build_and_execute(|| {
			// given
			let under_mcr = peer_at_mcr() - 1;
			open_pair_with_offsets(source, under_mcr);
			let owner_free = collateral_balance(DOT, 1);
			System::reset_events();

			// when
			assert_ok!(liquidate(KEEPER, DOT, STABLE, 1, 200, 0));

			// then
			let outcome = liquidation_outcome();
			assert_eq!(outcome.active_pool.debt, 500);
			assert_eq!(outcome.keeper_jit.debt, 200);
			assert_eq!(outcome.pending_pool.debt, 100);
			assert_eq!(stable_balance(STABLE, KEEPER), 100);
			assert!(outcome.redistribution.is_zero());
			assert_eq!(outcome.owner_surplus, 0);
			assert_eq!(collateral_balance(DOT, 1), owner_free);
			assert_eq!(held(DOT, 1), source - 840);
			// No keeper compensation was paid, so neither outcome starts the reward cooldown.
			assert_eq!(market_state(DOT, STABLE).last_final_recovery_entry, None);
			assert_eq!(vault_status(DOT, STABLE, 1), status);
			let refused = crate::Event::RedistributionRefused {
				collateral_id: DOT,
				stable_id: STABLE,
				owner: 1,
				retained: crate::DebtCollateral { debt: 200, collateral: source - 840 },
				recipient_debt: 1_000,
				recipient_value: under_mcr,
				status,
			};
			let liquidated = crate::Event::VaultLiquidated {
				collateral_id: DOT,
				stable_id: STABLE,
				owner: 1,
				keeper: KEEPER,
				outcome,
			};
			assert_eq!(
				vault_events(),
				transition.into_iter().chain([refused, liquidated]).collect::<Vec<_>>()
			);
		});
	}
}

// The capacity test is an aggregate, so it can pass while one recipient ends below MCR. That
// recipient meets the same test at its own liquidation, priced from state in the same block
// with its lazy share included.
#[test]
fn recipient_left_unsafe_by_an_admitted_transfer_is_refused_in_the_same_block() {
	capacity_branch().build_and_execute(|| {
		// given
		for (owner, collateral) in [(1, 1_000), (2, 1_504), (3, 2_100)] {
			assert_ok!(open(owner, DOT, STABLE, collateral, 1_000, percent(5)));
		}
		set_price(DOT, percent(100));

		// when: the recipients' aggregate 4_604 / 3_000 passes.
		assert_ok!(liquidate(KEEPER, DOT, STABLE, 1, 0, 0));

		// then
		assert!(!vault_exists(DOT, STABLE, 1));
		assert_eq!(liquidation_outcome().redistribution.debt, 1_000);

		// when: vault 2 fell from 150.4% to 1_921 / 1_417, and its transfer would leave vault 3
		// below MCR.
		assert_ok!(liquidate(KEEPER, DOT, STABLE, 2, 0, 0));

		// then
		assert_eq!(held(DOT, 2), 1_921);
		assert_event(crate::Event::RedistributionRefused {
			collateral_id: DOT,
			stable_id: STABLE,
			owner: 2,
			retained: crate::DebtCollateral { debt: 1_417, collateral: 1_921 },
			recipient_debt: 1_583,
			recipient_value: 2_683,
			status: crate::VaultStatus::FinalRecovery,
		});
	});
}

/// Vault 1 offsets 900 of its 1_000 and is refused the rest, which leaves it safe on 100 of
/// dust debt. When `occupied`, vault 3 already holds the dormant redemption slot.
///
/// The fixture needs an active pool capacity of 900.
fn refuse_into_dust(occupied: bool) {
	if occupied {
		assert_ok!(open(3, DOT, STABLE, 200, 500, percent(1)));
		assert_ok!(redeem(DOT, STABLE, 4, 400));
	}
	assert_ok!(open(1, DOT, STABLE, 1_100, 1_000, percent(5)));
	assert_ok!(open(2, DOT, STABLE, 500, 1_000, percent(5)));
	set_price(DOT, percent(100));
	assert_ok!(liquidate(KEEPER, DOT, STABLE, 1, 0, 0));
	assert_eq!(vault(DOT, STABLE, 1).debt.total(), 100);
}

#[test]
fn refused_dust_parks_in_the_vacant_redemption_slot() {
	capacity_branch().active_sp_capacity(900).build_and_execute(|| {
		refuse_into_dust(false);

		assert!(vault_status(DOT, STABLE, 1).is_dormant());
		assert_eq!(market_state(DOT, STABLE).dormant_redemption_target, Some(1));
	});
}

// A busy slot must neither fail the liquidation nor lose its occupant.
#[test]
fn refused_dust_stays_active_beside_an_occupied_redemption_slot() {
	capacity_branch().active_sp_capacity(900).build_and_execute(|| {
		refuse_into_dust(true);

		assert!(vault_status(DOT, STABLE, 1).is_active());
		assert_eq!(market_state(DOT, STABLE).dormant_redemption_target, Some(3));
	});
}

// A redemption can take all of a vault's collateral and leave it Active with debt and no
// stake. It absorbs nothing, so its debt is no more recipient debt than a queued vault's.
#[test]
fn collateral_free_debt_outside_the_queue_is_not_recipient_debt() {
	capacity_branch().build_and_execute(|| {
		// given
		for (owner, collateral) in [(1, 1_000), (2, 2_000), (3, 500)] {
			assert_ok!(open(owner, DOT, STABLE, collateral, 1_000, percent(5)));
		}
		assert_ok!(redeem_step(DOT, STABLE, 3, 7, 100, 500));
		assert!(vault_status(DOT, STABLE, 3).is_active());
		set_price(DOT, percent(100));

		// when: without vault 3's 900 the only recipient lands exactly on MCR.
		assert_ok!(liquidate(KEEPER, DOT, STABLE, 1, 0, 0));

		// then
		assert!(!vault_exists(DOT, STABLE, 1));

		// when
		assert_ok!(liquidate(KEEPER, DOT, STABLE, 3, 0, 0));

		// then
		assert_event(crate::Event::RedistributionRefused {
			collateral_id: DOT,
			stable_id: STABLE,
			owner: 3,
			retained: crate::DebtCollateral { debt: 900, collateral: 0 },
			recipient_debt: 2_000,
			recipient_value: 3_000,
			status: crate::VaultStatus::FinalRecovery,
		});
	});
}

// The delivered collateral is priced net of the keeper's compensation, and separately from the
// recipients' own: after the 21 paid out, the transfer is worth floor(1_029 / 2) = 514. Pricing
// the two half units together would admit the smaller peer as well.
#[test]
fn capacity_prices_the_delivered_collateral_net_of_compensation() {
	for (peer, delivered) in [(1_171, 0), (1_172, 1_029)] {
		let config = crate::BranchConfig { upfront_fee_period: 0, ..default_branch_config() };
		ExtBuilder::default().branch_with(DOT, STABLE, config).build_and_execute(|| {
			// given
			assert_ok!(open(1, DOT, STABLE, 1_050, 500, percent(5)));
			assert_ok!(open(2, DOT, STABLE, peer, 500, percent(5)));
			set_price(DOT, percent(50));

			// when
			assert_ok!(liquidate(KEEPER, DOT, STABLE, 1, 0, 0));

			// then
			assert_eq!(collateral_balance(DOT, KEEPER), 21);
			assert_eq!(liquidation_outcome().redistribution.collateral, delivered);
			assert_eq!(held(DOT, 1), 1_029 - delivered);
		});
	}
}

#[test]
fn closed_vault_rounding_must_not_fund_redistribution() {
	capacity_branch().build_and_execute(|| {
		for (owner, collateral) in [(1, 1_000), (2, 2_149), (3, 1_000), (4, 1_000), (5, 1_000)] {
			mint_collateral(DOT, owner, 5_000);
			assert_ok!(open(owner, DOT, STABLE, collateral, 1_000, percent(5)));
		}
		advance_time(1);
		for owner in 3..=5 {
			mint_stable(STABLE, owner, 100);
			assert_ok!(repay(owner, DOT, STABLE, owner, None));
			assert_ok!(close_vault(owner, DOT, STABLE, None));
		}
		assert!(matches!(market_state(DOT, STABLE).debt.unattributed_interest, Accrued(_)));

		// Both survivors owe exactly 1_050 after a year. Neither carries prepaid interest.
		advance_time(ONE_YEAR_MS - 1);
		set_price(DOT, percent(100));
		for owner in [1, 2] {
			let (row, _) = Vaults::vault_after_touch(DOT, STABLE, owner).expect("open vault");
			assert_eq!(row.debt.total(), 1_050);
			assert_eq!(row.interest_prepaid, 0);
		}

		let state = market_state(DOT, STABLE);
		assert_eq!(Vaults::accrued_branch_debt(&state, Timestamp::get()), 2_100);
		// 3_149 collateral falls one unit short of 150% of 2_100.
		assert_ok!(liquidate(KEEPER, DOT, STABLE, 1, 0, 0));
		assert!(liquidation_outcome().redistribution.is_zero());
		assert_event(crate::Event::RedistributionRefused {
			collateral_id: DOT,
			stable_id: STABLE,
			owner: 1,
			retained: crate::DebtCollateral { debt: 1_050, collateral: 1_000 },
			recipient_debt: 1_050,
			recipient_value: 2_149,
			status: crate::VaultStatus::FinalRecovery,
		});
	});
}

#[test]
fn recipient_poke_does_not_change_fractional_mcr_boundary() {
	for poked in [false, true] {
		// The source transfers 1_001. A peer owing 1_000 plus a tiny fraction
		// requires 3_002 at 150%. At half a unit of interest it requires 3_003.
		for (elapsed, peer, admitted) in [
			(1, 2_001, false),
			(1, 2_002, true),
			(ONE_YEAR_MS / 100, 2_002, false),
			(ONE_YEAR_MS / 100, 2_003, true),
		] {
			capacity_branch().build_and_execute(|| {
				assert_ok!(open(1, DOT, STABLE, 1_000, 1_000, percent(5)));
				assert_ok!(open(2, DOT, STABLE, peer, 1_000, percent(5)));
				advance_time(elapsed);
				if poked {
					assert_ok!(poke(KEEPER, DOT, STABLE, 2));
				}
				set_price(DOT, percent(100));
				assert_ok!(liquidate(KEEPER, DOT, STABLE, 1, 0, 0));
				assert_eq!(vault_exists(DOT, STABLE, 1), !admitted);
				if admitted {
					let debt = market_state(DOT, STABLE).debt;
					match debt.unattributed_interest {
						Accrued(_) => assert!(!poked),
						Advanced(ahead) => assert!(poked && ahead <= UNIT.into()),
					}
					assert_eq!(debt.pending_redistribution_principal, 1_001);
				}
			});
		}
	}
}

#[test]
fn queued_advances_cannot_lower_recipient_debt() {
	capacity_branch().build_and_execute(|| {
		for (owner, collateral) in [(1, 1_000), (2, 2_149), (3, 1_000), (4, 1_000), (5, 1_000)] {
			mint_collateral(DOT, owner, 5_000);
			assert_ok!(open(owner, DOT, STABLE, collateral, 1_000, percent(5)));
		}
		advance_time(ONE_YEAR_MS + 1);
		set_price(DOT, low_recovery_price());
		for owner in 3..=5 {
			assert_ok!(liquidate(KEEPER, DOT, STABLE, owner, 0, 0));
			assert!(vault_status(DOT, STABLE, owner).is_final_recovery());
		}
		assert_eq!(market_state(DOT, STABLE).zero_stake.debt, 3 * 1_051);
		set_price(DOT, percent(100));
		assert_ok!(liquidate(KEEPER, DOT, STABLE, 1, 0, 0));
		assert_event(crate::Event::RedistributionRefused {
			collateral_id: DOT,
			stable_id: STABLE,
			owner: 1,
			retained: crate::DebtCollateral { debt: 1_051, collateral: 1_000 },
			recipient_debt: 1_051,
			recipient_value: 2_149,
			status: crate::VaultStatus::FinalRecovery,
		});
	});
}
