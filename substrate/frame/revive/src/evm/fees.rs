// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// 	http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Contains the fee types that need to be configured for `pallet-transaction-payment`.

use crate::weights::WeightInfo;
use crate::{
	BalanceOf, CallOf, Config, DispatchErrorWithPostInfo, DispatchResultWithPostInfo, Error,
	LOG_TARGET, PostDispatchInfo,
	evm::{
		OnChargeTransactionBalanceOf,
		runtime::{EthExtra, SetWeightLimit},
	},
};
use codec::Encode;
use core::marker::PhantomData;
use frame_support::{
	dispatch::{DispatchClass, DispatchInfo, GetDispatchInfo},
	pallet_prelude::Weight,
	traits::{Get, SuppressedDrop, fungible::Credit, tokens::Balance},
	weights::WeightToFee,
};
use frame_system::Config as SysConfig;
use num_traits::{One, Zero};
use pallet_transaction_payment::{
	Config as TxConfig, MultiplierUpdate, NextFeeMultiplier, Pallet as TxPallet, TxCreditHold,
};
use sp_arithmetic::{FixedPointOperand, SignedRounding};
use sp_runtime::{
	FixedPointNumber, FixedU128, SaturatedConversion, Saturating,
	generic::UncheckedExtrinsic,
	traits::{
		Block as BlockT, Dispatchable, ExtensionPostDispatchWeightHandler, TransactionExtension,
	},
};

type CreditOf<T> = Credit<<T as frame_system::Config>::AccountId, <T as Config>::Currency>;

/// The only [`WeightToFee`] implementation that is supported by this pallet.
///
/// `P,Q`: Rational number that defines the ref_time to fee mapping.
///
/// This enforces a ratio of ref_time and proof_time that is proportional
/// to their distribution in the block limits. We enforce the usage of this fee
/// structure because our gas mapping depends on it.
///
/// # Panics
///
/// If either `P` or `Q` is zero.
pub struct BlockRatioFee<const P: u128, const Q: u128, T, B>(PhantomData<(T, B)>);

/// 按执行资源收费的 [`InfoT`] 实现；原生制度使用 [`NativeInfo`]。 / Implementation of [`InfoT`] charged according to the execution resources; the native system uses [`NativeInfo`].
///
/// The reason for this type is to avoid coupling the rest of pallet_revive to
/// pallet_transaction_payment. This way we bundle all the trait bounds in once place.
pub struct Info<Address, Signature, Extra>(PhantomData<(Address, Signature, Extra)>);

/// Runtime 提供的现有收费入口；SDK 不持有费率、分类、付款账户或分账公式。 / The existing fee entry provided by Runtime; SDK does not hold rates, classifications, payment accounts or split account formulas.
///
/// 报价与余额校验必须只读，并与交易扩展实际调用的收费器使用同一条路由。 / The quotation and balance verification must be read-only and use the same route as the toller actually called by the transaction extension.
/// 模拟扣款仅在调用方必定回滚的存储事务中执行，也必须复用该收费器。 / Simulated deductions may run only within a caller-owned storage transaction guaranteed to roll back, and must reuse this same fee charger.
pub trait NativeFee<T: Config + TxConfig>
where
	<T as SysConfig>::RuntimeCall: Dispatchable<Info = DispatchInfo, PostInfo = PostDispatchInfo>,
{
	/// 必须与 Runtime 交易支付扩展的实际收费器为同一类型。 / It must be the same type as the actual charger of the Runtime transaction payment extension.
	type Charger: pallet_transaction_payment::OnChargeTransaction<T, Balance = BalanceOf<T>>;
	/// 返回现有路由决定的费用；免费为零，未知或未授权业务必须拒绝。 / Return the fee selected by the existing route: zero for free operations; reject unknown or unauthorized business operations.
	fn quote(
		who: &T::AccountId,
		call: &CallOf<T>,
	) -> Result<BalanceOf<T>, sp_runtime::transaction_validity::InvalidTransaction>;
	/// 检查现有路由指定的确切付款账户，不得默认改为 Ethereum 签名者。 / Check the exact payer account selected by the existing route; do not silently substitute the Ethereum signer.
	fn validate(
		who: &T::AccountId,
		call: &CallOf<T>,
	) -> Result<(), sp_runtime::transaction_validity::InvalidTransaction>;
	/// 在模拟事务内复用现有扣款入口；不得铸币模拟费用。 / Reuse the existing deduction entry point inside the simulation transaction; do not mint currency to simulate fees.
	fn simulate_charge(
		who: &T::AccountId,
		call: &CallOf<T>,
	) -> Result<(), sp_runtime::transaction_validity::InvalidTransaction> {
		use pallet_transaction_payment::OnChargeTransaction;
		let info = call.get_dispatch_info();
		let runtime_call: <T as SysConfig>::RuntimeCall = call.clone().into();
		let error = |err| match err {
			sp_runtime::transaction_validity::TransactionValidityError::Invalid(reason) => reason,
			_ => sp_runtime::transaction_validity::InvalidTransaction::Payment,
		};
		let credit =
			Self::Charger::withdraw_fee(who, &runtime_call, &info, Zero::zero(), Zero::zero())
				.map_err(error)?;
		Self::Charger::correct_and_deposit_fee(
			who,
			&info,
			&Default::default(),
			Zero::zero(),
			Zero::zero(),
			credit,
		)
		.map_err(error)
	}
}

/// 使用 Runtime 原生费用路由的生产接口，不依赖按 Weight 定价或费用 hold。 / The production interface using Runtime native cost routing does not rely on Weight pricing or fee hold.
///
/// `E` 的交易扩展必须包含 Runtime 现有收费器，实际扣款只发生在 pre_dispatch。 / The transaction extension of `E` must include the existing collector of Runtime, and the actual deduction only occurs in pre_dispatch.
pub struct NativeInfo<Address, Signature, Extra, Fee>(
	PhantomData<(Address, Signature, Extra, Fee)>,
);

/// A trait that exposes all the transaction payment details to `pallet_revive`.
///
/// This trait is sealed. Use [`Info`] or [`NativeInfo`].
pub trait InfoT<T: Config>: seal::Sealed {
	/// 是否已配置独立于执行资源的原生收费接口；空实现不能打开生产入口。 / Whether a native fee interface independent of execution resources is configured; an empty implementation must not enable the production entry point.
	fn native_fee_enabled() -> bool {
		false
	}

	/// 复用 Runtime 现有只读报价。 / Reuse the existing read-only quotation of Runtime.
	fn native_quote(
		_who: &T::AccountId,
		_call: &CallOf<T>,
	) -> Result<BalanceOf<T>, sp_runtime::transaction_validity::InvalidTransaction> {
		Err(sp_runtime::transaction_validity::InvalidTransaction::Payment)
	}

	/// 只读检查现有付款规则。 / Read-only check the existing payment rules.
	fn native_validate(
		_who: &T::AccountId,
		_call: &CallOf<T>,
	) -> Result<(), sp_runtime::transaction_validity::InvalidTransaction> {
		Err(sp_runtime::transaction_validity::InvalidTransaction::Payment)
	}

	/// 仅供必定回滚的模拟事务使用。 / Only for simulated transactions that must be rolled back.
	fn native_simulate_charge(
		_who: &T::AccountId,
		_call: &CallOf<T>,
	) -> Result<(), sp_runtime::transaction_validity::InvalidTransaction> {
		Err(sp_runtime::transaction_validity::InvalidTransaction::Payment)
	}
	/// Check that the fee configuration of the chain is valid.
	///
	/// This is being called by the pallets `integrity_check`.
	fn integrity_test() {}

	/// Exposes the current fee multiplier of the chain.
	fn next_fee_multiplier() -> FixedU128 {
		FixedU128::from_rational(1, 1)
	}

	/// The reciprocal of the next fee multiplier.
	///
	/// Needed when dividing a fee by the multiplier before presenting
	/// it to the eth wallet as gas. Needed because the wallet will multiply
	/// it with the gas_price which includes this multiplicator.
	fn next_fee_multiplier_reciprocal() -> FixedU128 {
		Self::next_fee_multiplier()
			.reciprocal()
			.expect("The minimum multiplier is not 0. We check that in `integrity_test`; qed")
	}

	/// Calculate the fee of a transaction including the next fee multiplier adjustment.
	fn tx_fee(_len: u32, _call: &CallOf<T>) -> BalanceOf<T> {
		Zero::zero()
	}

	/// Calculate the fee using the weight instead of a dispatch info.
	fn tx_fee_from_weight(_encoded_len: u32, _weight: &Weight) -> BalanceOf<T> {
		Zero::zero()
	}

	/// The base extrinsic and len fee.
	fn fixed_fee(_encoded_len: u32) -> BalanceOf<T> {
		Zero::zero()
	}

	/// Makes sure that not too much storage deposit was withdrawn.
	fn ensure_not_overdrawn(
		_fee: BalanceOf<T>,
		result: DispatchResultWithPostInfo,
	) -> DispatchResultWithPostInfo {
		result
	}

	/// Get the dispatch info of a call with the proper extension weight set.
	fn dispatch_info(_call: &CallOf<T>) -> DispatchInfo {
		Default::default()
	}

	/// The dispatch info with the weight argument set to `0`.
	fn base_dispatch_info(_call: &mut CallOf<T>) -> DispatchInfo {
		Default::default()
	}

	/// Calculate the encoded length of a call.
	fn encoded_len(_eth_transact_call: CallOf<T>) -> u32 {
		0
	}

	/// Convert a weight to an unadjusted fee.
	fn weight_to_fee(_weight: &Weight) -> BalanceOf<T> {
		Zero::zero()
	}

	/// Convert a weight to an unadjusted fee using an average instead of maximum.
	fn weight_to_fee_average(_weight: &Weight) -> BalanceOf<T> {
		Zero::zero()
	}

	/// Convert an unadjusted fee back to a weight.
	fn fee_to_weight(_fee: BalanceOf<T>) -> Weight {
		Zero::zero()
	}

	/// Convert the length of a transaction to an unadjusted weight.
	fn length_to_fee(_len: u32) -> BalanceOf<T> {
		Zero::zero()
	}

	/// Add some additional fee to the `pallet_transaction_payment` credit.
	fn deposit_txfee(_credit: CreditOf<T>) {}

	/// Withdraw some fee to pay for storage deposits.
	fn withdraw_txfee(_amount: BalanceOf<T>) -> Option<CreditOf<T>> {
		Default::default()
	}

	/// Return the remaining transaction fee.
	fn remaining_txfee() -> BalanceOf<T> {
		Default::default()
	}

	/// Compute the actual post_dispatch fee
	fn compute_actual_fee(
		_encoded_len: u32,
		_info: &DispatchInfo,
		_result: &DispatchResultWithPostInfo,
	) -> BalanceOf<T> {
		Default::default()
	}
}

impl<const P: u128, const Q: u128, T: SysConfig, B> BlockRatioFee<P, Q, T, B> {
	const REF_TIME_TO_FEE: FixedU128 = {
		assert!(P > 0 && Q > 0);
		FixedU128::from_rational(P, Q)
	};

	/// The proof_size to fee coefficient.
	fn proof_size_to_fee() -> FixedU128 {
		let max_weight = <T as SysConfig>::BlockWeights::get().max_block;
		let ratio =
			FixedU128::from_rational(max_weight.ref_time().into(), max_weight.proof_size().into());
		Self::REF_TIME_TO_FEE.saturating_mul(ratio)
	}
}

impl<const P: u128, const Q: u128, T, B> WeightToFee for BlockRatioFee<P, Q, T, B>
where
	T: SysConfig,
	B: Balance,
{
	type Balance = B;

	fn weight_to_fee(weight: &Weight) -> Self::Balance {
		let ref_time_fee = Self::REF_TIME_TO_FEE
			.saturating_mul_int(Self::Balance::saturated_from(weight.ref_time()));
		let proof_size_fee = Self::proof_size_to_fee()
			.saturating_mul_int(Self::Balance::saturated_from(weight.proof_size()));
		ref_time_fee.max(proof_size_fee)
	}
}

impl<const P: u128, const Q: u128, Address, Signature, E: EthExtra> InfoT<E::Config>
	for Info<Address, Signature, E>
where
	E::Config: TxConfig<WeightToFee = BlockRatioFee<P, Q, E::Config, BalanceOf<E::Config>>>,
	BalanceOf<E::Config>: From<OnChargeTransactionBalanceOf<E::Config>>,
	<E::Config as frame_system::Config>::RuntimeCall:
		Dispatchable<Info = DispatchInfo, PostInfo = PostDispatchInfo>,
	CallOf<E::Config>: SetWeightLimit,
	<<E::Config as SysConfig>::Block as BlockT>::Extrinsic: From<
		UncheckedExtrinsic<
			Address,
			CallOf<E::Config>,
			Signature,
			E::ExtensionV0,
			E::ExtensionOtherVersions,
		>,
	>,
	<<E::Config as TxConfig>::OnChargeTransaction as TxCreditHold<E::Config>>::Credit:
		SuppressedDrop<Inner = CreditOf<E::Config>>,
{
	fn integrity_test() {
		let min_multiplier = <E::Config as TxConfig>::FeeMultiplierUpdate::min();
		assert!(!min_multiplier.is_zero(), "The multiplier is never allowed to be zero.");
		assert!(
			min_multiplier.saturating_mul_int(<E::Config as Config>::NativeToEthRatio::get()) > 0,
			"The gas price needs to be greater zero."
		);
		assert!(
			!<E::Config as TxConfig>::WeightToFee::REF_TIME_TO_FEE.is_zero(),
			"ref_time to fee is not allowed to be zero."
		);
		assert!(
			!<E::Config as TxConfig>::WeightToFee::proof_size_to_fee().is_zero(),
			"proof_size to fee is not allowed to be zero."
		);
	}

	fn next_fee_multiplier() -> FixedU128 {
		<NextFeeMultiplier<E::Config>>::get()
	}

	fn tx_fee(len: u32, call: &CallOf<E::Config>) -> BalanceOf<E::Config> {
		let dispatch_info = Self::dispatch_info(call);
		TxPallet::<E::Config>::compute_fee(len, &dispatch_info, 0u32.into()).into()
	}

	/// Calculate the fee using the weight instead of a dispatch info.
	fn tx_fee_from_weight(encoded_len: u32, weight: &Weight) -> BalanceOf<E::Config> {
		let fixed_fee = Self::fixed_fee(encoded_len);
		let weight_fee =
			Self::next_fee_multiplier().saturating_mul_int(Self::weight_to_fee(weight));
		fixed_fee.saturating_add(weight_fee)
	}

	fn fixed_fee(encoded_len: u32) -> BalanceOf<E::Config> {
		Self::weight_to_fee(
			&<E::Config as frame_system::Config>::BlockWeights::get()
				.get(DispatchClass::Normal)
				.base_extrinsic,
		)
		.saturating_add(Self::length_to_fee(encoded_len))
	}

	fn ensure_not_overdrawn(
		fee: BalanceOf<E::Config>,
		result: DispatchResultWithPostInfo,
	) -> DispatchResultWithPostInfo {
		// if tx is already failing we can ignore
		// as it will be rolled back anyways
		let Ok(post_info) = result else {
			return result;
		};

		let available = Self::remaining_txfee();
		if fee > available {
			log::debug!(target: LOG_TARGET, "Drew too much from the txhold. \
				fee={fee:?} \
				available={available:?} \
				overdrawn_by={:?}",
				fee.saturating_sub(available),
			);
			Err(DispatchErrorWithPostInfo {
				post_info,
				error: <Error<E::Config>>::TxFeeOverdraw.into(),
			})
		} else {
			log::trace!(target: LOG_TARGET, "Enough left in the txhold. \
				fee={fee:?} \
				available={available:?} \
				refund={:?}",
				available.saturating_sub(fee),
			);
			result
		}
	}

	fn dispatch_info(call: &CallOf<E::Config>) -> DispatchInfo {
		let mut dispatch_info = call.get_dispatch_info();
		dispatch_info.extension_weight =
			E::get_eth_extension(0u32.into(), 0u32.into()).weight(call);
		dispatch_info
	}

	fn base_dispatch_info(call: &mut CallOf<E::Config>) -> DispatchInfo {
		let pre_weight = call.set_weight_limit(Zero::zero());
		let info = Self::dispatch_info(call);
		call.set_weight_limit(pre_weight);
		info
	}

	fn encoded_len(eth_transact_call: CallOf<E::Config>) -> u32 {
		let uxt: <<E::Config as SysConfig>::Block as BlockT>::Extrinsic =
			UncheckedExtrinsic::new_bare(eth_transact_call).into();
		uxt.encoded_size() as u32
	}

	fn weight_to_fee(weight: &Weight) -> BalanceOf<E::Config> {
		<E::Config as TxConfig>::WeightToFee::weight_to_fee(weight)
	}

	// Convert a weight to an unadjusted fee using an average instead of maximum.
	fn weight_to_fee_average(weight: &Weight) -> BalanceOf<E::Config> {
		let ref_time_part = <E::Config as TxConfig>::WeightToFee::REF_TIME_TO_FEE
			.saturating_mul_int(weight.ref_time());
		let proof_size_part = <E::Config as TxConfig>::WeightToFee::proof_size_to_fee()
			.saturating_mul_int(weight.proof_size());

		// saturated addition not required here but better to be defensive
		((ref_time_part / 2).saturating_add(proof_size_part / 2)).saturated_into()
	}

	/// Convert an unadjusted fee back to a weight.
	fn fee_to_weight(fee: BalanceOf<E::Config>) -> Weight {
		let ref_time_to_fee = <E::Config as TxConfig>::WeightToFee::REF_TIME_TO_FEE;
		let proof_size_to_fee = <E::Config as TxConfig>::WeightToFee::proof_size_to_fee();

		let (ref_time, proof_size) =
			compute_max_integer_pair_quotient((ref_time_to_fee, proof_size_to_fee), fee);

		Weight::from_parts(ref_time.saturated_into(), proof_size.saturated_into())
	}

	fn length_to_fee(len: u32) -> BalanceOf<E::Config> {
		TxPallet::<E::Config>::length_to_fee(len).into()
	}

	fn deposit_txfee(credit: CreditOf<E::Config>) {
		TxPallet::<E::Config>::deposit_txfee(credit)
	}

	fn withdraw_txfee(amount: BalanceOf<E::Config>) -> Option<CreditOf<E::Config>> {
		TxPallet::<E::Config>::withdraw_txfee(amount)
	}

	fn remaining_txfee() -> BalanceOf<E::Config> {
		TxPallet::<E::Config>::remaining_txfee()
	}

	fn compute_actual_fee(
		encoded_len: u32,
		info: &DispatchInfo,
		result: &DispatchResultWithPostInfo,
	) -> BalanceOf<E::Config> {
		let mut post_info = *match result {
			Ok(post_info) => post_info,
			Err(err) => &err.post_info,
		};

		post_info.set_extension_weight(info);
		<TxPallet<E::Config>>::compute_actual_fee(encoded_len, info, &post_info, Zero::zero())
			.into()
	}
}

impl<T: Config> InfoT<T> for () {}

impl<Address, Signature, E: EthExtra, F> InfoT<E::Config> for NativeInfo<Address, Signature, E, F>
where
	F: NativeFee<E::Config>,
	E::Config: TxConfig<OnChargeTransaction = F::Charger>,
	<E::Config as SysConfig>::RuntimeCall:
		Dispatchable<Info = DispatchInfo, PostInfo = PostDispatchInfo>,
	CallOf<E::Config>: SetWeightLimit,
	<<E::Config as SysConfig>::Block as BlockT>::Extrinsic: From<
		UncheckedExtrinsic<
			Address,
			CallOf<E::Config>,
			Signature,
			E::ExtensionV0,
			E::ExtensionOtherVersions,
		>,
	>,
{
	fn integrity_test() {
		assert!(
			<E::Config as Config>::StrictNativeBalance::get(),
			"NativeInfo requires exact native units"
		);
		assert!(<E::Config as Config>::DepositPerByte::get().is_zero());
		assert!(<E::Config as Config>::DepositPerItem::get().is_zero());
		assert!(<E::Config as Config>::DepositPerChildTrieItem::get().is_zero());
		let ratio: sp_core::U256 = <E::Config as Config>::NativeToEthRatio::get().into();
		assert!(!ratio.is_zero());
		assert!((ratio % native_gas_price::<E::Config>()).is_zero());
		let max = <E::Config as SysConfig>::BlockWeights::get().max_block;
		assert!(max.ref_time() > 0 && max.proof_size() > 0);
		assert!(
			<E::Config as Config>::WeightInfo::evm_opcode(1).ref_time()
				> <E::Config as Config>::WeightInfo::evm_opcode(0).ref_time()
		);
	}
	fn native_fee_enabled() -> bool {
		true
	}
	fn native_quote(
		who: &<E::Config as SysConfig>::AccountId,
		call: &CallOf<E::Config>,
	) -> Result<BalanceOf<E::Config>, sp_runtime::transaction_validity::InvalidTransaction> {
		// 禁止把 SDK 存储押金作为第二套收费制度；动态配置变化也必须拒绝。 / Do not use SDK storage deposits as a second fee policy; reject dynamic configuration changes as well.
		if !<E::Config as Config>::StrictNativeBalance::get()
			|| !<E::Config as Config>::DepositPerByte::get().is_zero()
			|| !<E::Config as Config>::DepositPerItem::get().is_zero()
			|| !<E::Config as Config>::DepositPerChildTrieItem::get().is_zero()
		{
			return Err(sp_runtime::transaction_validity::InvalidTransaction::Payment);
		}
		F::quote(who, call)
	}
	fn native_validate(
		who: &<E::Config as SysConfig>::AccountId,
		call: &CallOf<E::Config>,
	) -> Result<(), sp_runtime::transaction_validity::InvalidTransaction> {
		F::validate(who, call)
	}
	fn native_simulate_charge(
		who: &<E::Config as SysConfig>::AccountId,
		call: &CallOf<E::Config>,
	) -> Result<(), sp_runtime::transaction_validity::InvalidTransaction> {
		F::simulate_charge(who, call)
	}
	fn dispatch_info(call: &CallOf<E::Config>) -> DispatchInfo {
		let mut info = call.get_dispatch_info();
		info.extension_weight = E::get_eth_extension(0u32.into(), 0u32.into()).weight(call);
		info
	}
	fn base_dispatch_info(call: &mut CallOf<E::Config>) -> DispatchInfo {
		let previous = call.set_weight_limit(Zero::zero());
		let info = Self::dispatch_info(call);
		call.set_weight_limit(previous);
		info
	}
	fn encoded_len(call: CallOf<E::Config>) -> u32 {
		let uxt: <<E::Config as SysConfig>::Block as BlockT>::Extrinsic =
			UncheckedExtrinsic::new_bare(call).into();
		u32::try_from(uxt.encoded_size()).unwrap_or(u32::MAX)
	}
}

/// Ethereum 钱包使用的固定费用刻度；公民链为 1 gwei，不改变 Runtime 收费制度。 / The fixed fee scale used by the Ethereum wallet; CitizenChain is 1 gwei, which does not change the Runtime charging system.
pub fn native_gas_price<T: Config>() -> sp_core::U256 {
	let ratio: sp_core::U256 = T::NativeToEthRatio::get().into();
	(ratio / sp_core::U256::from(10_000_000u64)).max(sp_core::U256::one())
}

/// 把既有原生报价准确转换为回执 gas，拒绝余数、溢出及超出 Ethereum 限额。 / Convert the existing native fee quote exactly into receipt gas; reject remainders, overflow, and values beyond Ethereum limits.
pub fn native_fee_to_gas<T: Config>(
	fee: BalanceOf<T>,
) -> Result<u64, sp_runtime::transaction_validity::InvalidTransaction> {
	use sp_runtime::transaction_validity::InvalidTransaction;
	let fee: sp_core::U256 = fee.into();
	let wei = fee
		.checked_mul(T::NativeToEthRatio::get().into())
		.ok_or(InvalidTransaction::Payment)?;
	let (gas, remainder) = wei.div_mod(native_gas_price::<T>());
	if !remainder.is_zero() {
		return Err(InvalidTransaction::Payment);
	}
	gas.try_into().map_err(|_| InvalidTransaction::ExhaustsResources)
}

/// 仅把执行 Weight 换成资源 gas，不读取金额、费率或费用乘数。 / Only replace the execution Weight with resource gas, and do not read the amount, rate or cost multiplier.
pub fn resource_weight_to_gas<T: Config>(weight: Weight) -> u64 {
	use crate::weights::WeightInfo;
	let unit = T::WeightInfo::evm_opcode(1)
		.ref_time()
		.saturating_sub(T::WeightInfo::evm_opcode(0).ref_time())
		.max(1) as u128;
	let max = T::BlockWeights::get().max_block;
	let ref_gas = (weight.ref_time() as u128).div_ceil(unit);
	let proof_gas = (weight.proof_size() as u128 * max.ref_time() as u128)
		.div_ceil(max.proof_size().max(1) as u128)
		.div_ceil(unit);
	ref_gas.max(proof_gas).min(u64::MAX as u128) as u64
}

/// 由资源 gas 得到保守的双维 Weight 上限，存储证明也受区块预算约束。 / The resource gas obtains a conservative two-dimensional Weight upper limit, and the storage certificate is also constrained by the block budget.
pub fn resource_gas_to_weight<T: Config>(gas: u64) -> Weight {
	use crate::weights::WeightInfo;
	let unit = T::WeightInfo::evm_opcode(1)
		.ref_time()
		.saturating_sub(T::WeightInfo::evm_opcode(0).ref_time())
		.max(1) as u128;
	let max = T::BlockWeights::get().max_block;
	let time = (gas as u128 * unit).min(u64::MAX as u128);
	let proof =
		(time * max.proof_size() as u128 / max.ref_time().max(1) as u128).min(u64::MAX as u128);
	Weight::from_parts(time as u64, proof as u64)
}

mod seal {
	pub trait Sealed {}
	impl<Address, Signature, E: super::EthExtra> Sealed for super::Info<Address, Signature, E> {}
	impl<Address, Signature, E: super::EthExtra, F> Sealed
		for super::NativeInfo<Address, Signature, E, F>
	{
	}
	impl Sealed for () {}
}

/// Determine the maximal integer `n` so that `multiplier.saturating_mul_int(n) <= product`
///
/// See the tests `compute_max_quotient_works` below for an example why simple division does not
/// give the correct result. This level of pedantry is required because otherwise we observed actual
/// cases where limits where calculated incorrectly and the transaction ran out of gas although it
/// used the correct gas estimate.
///
/// FixedU128 wraps a 128 bit unsigned integer `self.0` and it is interpreted to represent the real
/// number self.0 / FixedU128::DIV, where FixedU128::DIV is 1_000_000_000_000_000_000.
///
/// Given an integer `n`, the operation `multiplier.saturating_mul_int(n)` is defined as
///      `div_round_down(multiplier.0 * n, FixedU128::DIV)`
/// where `div_round_down` is integer division where the result is rounded down.
///
/// To determine the maximal integer `n` so that `multiplier.saturating_mul_int(n) <= product` is
/// therefore equivalent to determining the maximal `n` such that
///      `div_round_down(multiplier.0 * n, FixedU128::DIV) <= product`
/// This is equivalent to the condition
///      `multiplier.0 * n <= product * FixedU128::DIV + FixedU128::DIV - 1`
/// This is equivalent to
///      `multiplier.0 * n < (product + 1) * FixedU128::DIV`
/// This is equivalent to
///      `n < div_round_up((product + 1) * FixedU128::DIV, multiplier.0)`
/// where `div_round_up` is integer division where the result is rounded up.
/// Since we look for a maximal `n` with this condition, the result is
///      `n = div_round_up((product + 1) * FixedU128::DIV, multiplier.0) - 1`.
///
/// We can take advantage of the function `FixedU128::checked_rounding_div`, which, given two fixed
/// point numbers `a` and `b`, just computes `a.0 * FixedU128::DIV / b.0`. It also allows to specify
/// the rounding mode `SignedRounding::Major`, which means that the result of the division is
/// rounded up.
pub fn compute_max_integer_quotient<F: FixedPointOperand + One>(
	multiplier: FixedU128,
	product: F,
) -> F {
	let one = F::one();
	let product_plus_one = FixedU128::from_inner(product.saturating_add(one).saturated_into());

	product_plus_one
		.checked_rounding_div(multiplier, SignedRounding::Major)
		.map(|f| f.into_inner().saturated_into::<F>().saturating_sub(one))
		.unwrap_or(F::max_value())
}

/// same as compute_max_integer_quotient but applied to a pair
pub fn compute_max_integer_pair_quotient<F: FixedPointOperand + One>(
	multiplier: (FixedU128, FixedU128),
	product: F,
) -> (F, F) {
	let one = F::one();
	let product_plus_one = FixedU128::from_inner(product.saturating_add(one).saturated_into());

	let result1 = product_plus_one
		.checked_rounding_div(multiplier.0, SignedRounding::Major)
		.map(|f| f.into_inner().saturated_into::<F>().saturating_sub(one))
		.unwrap_or(F::max_value());

	let result2 = product_plus_one
		.checked_rounding_div(multiplier.1, SignedRounding::Major)
		.map(|f| f.into_inner().saturated_into::<F>().saturating_sub(one))
		.unwrap_or(F::max_value());

	(result1, result2)
}

#[cfg(test)]
mod tests {
	use super::*;
	use proptest::proptest;

	#[test]
	fn compute_max_quotient_works() {
		let product1 = 8625031518u64;
		let product2 = 2597808837u64;

		let multiplier = FixedU128::from_rational(4_000_000_000_000, 10 * 1024 * 1024);

		assert_eq!(compute_max_integer_quotient(multiplier, product1), 22610);
		assert_eq!(compute_max_integer_quotient(multiplier, product2), 6810);

		// This shows that just dividing by the multiplier does not give the correct result, neither
		// when rounding up, nor when rounding down
		assert_eq!(multiplier.reciprocal().unwrap().saturating_mul_int(product1), 22610);
		assert_eq!(multiplier.reciprocal().unwrap().saturating_mul_int(product2), 6809);
	}

	#[test]
	fn proptest_max_quotient_works() {
		proptest!(|(numerator: u128, denominator: u128, product: u128)| {
			let multiplier = FixedU128::from_rational(numerator.saturating_add(1), denominator.saturating_add(1));
			let max_quotient = compute_max_integer_quotient(multiplier, product);

			assert!(multiplier.saturating_mul_int(max_quotient) <= product);
			if max_quotient < u128::MAX {
				assert!(multiplier.saturating_mul_int(max_quotient + 1) > product);
			}
		});
	}

	#[test]
	fn proptest_max_pair_quotient_works() {
		proptest!(|(numerator1: u128, denominator1: u128, numerator2: u128, denominator2: u128, product: u128)| {
			let multiplier1 = FixedU128::from_rational(numerator1.saturating_add(1), denominator1.saturating_add(1));
			let multiplier2 = FixedU128::from_rational(numerator2.saturating_add(1), denominator2.saturating_add(1));
			let (max_quotient1, max_quotient2) = compute_max_integer_pair_quotient((multiplier1, multiplier2), product);

			assert!(multiplier1.saturating_mul_int(max_quotient1) <= product);
			if max_quotient1 < u128::MAX {
				assert!(multiplier1.saturating_mul_int(max_quotient1 + 1) > product);
			}

			assert!(multiplier2.saturating_mul_int(max_quotient2) <= product);
			if max_quotient2 < u128::MAX {
				assert!(multiplier2.saturating_mul_int(max_quotient2 + 1) > product);
			}
		});
	}
}
