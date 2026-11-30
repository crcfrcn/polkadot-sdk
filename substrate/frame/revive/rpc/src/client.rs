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
//! The client connects to the source substrate chain
//! and is used by the rpc server to query and send transactions to the substrate chain.

pub(crate) mod runtime_api;
pub(crate) mod storage_api;

use crate::{
	BlockInfoProvider, BlockTag, FeeHistoryProvider, ReceiptProvider, SubxtBlockInfoProvider,
	SyncLabel, TracerType, TransactionInfo,
	block_sync::SyncCheckpoint,
	subxt_client::{self, SrcChainConfig, revive::calls::types::EthTransact},
};
use futures::TryStreamExt;
use jsonrpsee::types::{ErrorObjectOwned, error::CALL_EXECUTION_FAILED_CODE};
use pallet_revive::{
	EthTransactError,
	evm::{
		Block, BlockNumberOrTag, BlockNumberOrTagOrHash, FeeHistoryResult, Filter,
		GenericTransaction, H256, HashesOrTransactionInfos, Log, ReceiptInfo, StateOverrideSet,
		SyncingProgress, SyncingStatus, Trace, TransactionSigned, TransactionTrace, U256,
		decode_revert_reason,
	},
};
use runtime_api::RuntimeApi;
use sp_runtime::traits::Block as BlockT;
use sp_weights::Weight;
use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	time::Duration,
};
use storage_api::StorageApi;
use subxt::{
	Config, OnlineClient,
	backend::{
		StreamOf, StreamOfResults,
		legacy::{
			LegacyRpcMethods,
			rpc_methods::{SystemHealth, TransactionStatus},
		},
		rpc::{
			RpcClient,
			reconnecting_rpc_client::{ExponentialBackoff, RpcClient as ReconnectingRpcClient},
		},
	},
	config::{HashFor, Header},
	ext::subxt_rpcs::rpc_params,
};
use thiserror::Error;
use tokio::sync::{Mutex, mpsc};

/// The substrate block type.
pub type SubstrateBlock = subxt::blocks::Block<SrcChainConfig, OnlineClient<SrcChainConfig>>;

/// The substrate block header.
pub type SubstrateBlockHeader = <SrcChainConfig as Config>::Header;

/// The substrate block number type.
pub type SubstrateBlockNumber = <SubstrateBlockHeader as Header>::Number;

/// The substrate block hash type.
pub type SubstrateBlockHash = HashFor<SrcChainConfig>;

/// The runtime balance type.
pub type Balance = u128;

/// The subscription type used to listen to new blocks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SubscriptionType {
	/// Subscribe to best blocks.
	BestBlocks,
	/// Subscribe to finalized blocks.
	FinalizedBlocks,
}

/// Submit Error reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SubmitError {
	/// Transaction was usurped by another with the same nonce.
	#[error("Transaction was usurped by another with the same nonce")]
	Usurped,
	/// Transaction was dropped from the pool.
	#[error("Transaction was dropped")]
	Dropped,
	/// Transaction is invalid (e.g. bad nonce, signature, etc).
	#[error("Transaction is invalid (e.g. bad nonce, signature, etc)")]
	Invalid,
	/// Transaction stream ended without a terminal status.
	#[error("Transaction stream ended without status")]
	StreamEnded,
	/// Unknown transaction status.
	#[error("Unknown transaction status")]
	Unknown,
}

impl From<TransactionStatus<SubstrateBlockHash>> for SubmitError {
	fn from(status: TransactionStatus<SubstrateBlockHash>) -> Self {
		match status {
			TransactionStatus::Usurped(_) => SubmitError::Usurped,
			TransactionStatus::Dropped => SubmitError::Dropped,
			TransactionStatus::Invalid => SubmitError::Invalid,
			_ => SubmitError::Unknown,
		}
	}
}

/// The error type for the client.
#[derive(Error, Debug)]
pub enum ClientError {
	/// A [`jsonrpsee::core::ClientError`] wrapper error.
	#[error(transparent)]
	Jsonrpsee(#[from] jsonrpsee::core::ClientError),
	/// A [`subxt::Error`] wrapper error.
	#[error(transparent)]
	SubxtError(#[from] subxt::Error),
	#[error(transparent)]
	RpcError(#[from] subxt::ext::subxt_rpcs::Error),
	/// A [`sqlx::Error`] wrapper error.
	#[error(transparent)]
	SqlxError(#[from] sqlx::Error),
	/// A [`codec::Error`] wrapper error.
	#[error(transparent)]
	CodecError(#[from] codec::Error),
	/// author_submitExtrinsic failed.
	#[error("Invalid transaction: {0}")]
	SubmitError(SubmitError),
	/// Transact call failed.
	#[error("contract reverted: {0:?}")]
	TransactError(EthTransactError),
	/// A decimal conversion failed.
	#[error("conversion failed")]
	ConversionFailed,
	/// The block hash was not found.
	#[error("hash not found")]
	BlockNotFound,
	/// The contract was not found.
	#[error("Contract not found")]
	ContractNotFound,
	#[error("No Ethereum extrinsic found")]
	EthExtrinsicNotFound,
	/// The transaction fee could not be found
	#[error("transactionFeePaid event not found")]
	TxFeeNotFound,
	/// Failed to decode a raw payload into a signed transaction.
	#[error("Failed to decode a raw payload into a signed transaction")]
	TxDecodingFailed,
	/// Failed to recover eth address.
	#[error("failed to recover eth address")]
	RecoverEthAddressFailed,
	/// Failed to filter logs.
	#[error("Failed to filter logs")]
	LogFilterFailed(#[from] anyhow::Error),
	/// Receipt storage was not found.
	#[error("Receipt storage not found")]
	ReceiptDataNotFound,
	/// Ethereum block was not found.
	#[error("Ethereum block not found")]
	EthereumBlockNotFound,
	/// 新 Runtime 已可查询，但尚未执行首个 Ethereum 出块钩子。 / The new Runtime is available, but the first Ethereum block hook has not been executed.
	#[error("Ethereum block has not been produced yet")]
	EthereumBlockNotReady,
	/// Receipt data length mismatch.
	#[error("Receipt data length mismatch")]
	ReceiptDataLengthMismatch,
	/// Transaction submission timeout.
	#[error("Transaction submission timeout")]
	Timeout,
	/// All of the estimation methods `eth_estimate`, `eth_transact_with_config`, and
	/// `eth_transact` were not found and therefore none of the estimation methods succeeded.
	#[error("None of the estimation methods were found")]
	NoEstimationMethodSucceeded,
	/// Chain identity mismatch between stored genesis and connected node.
	#[error("Genesis hash mismatch")]
	ChainMismatch,
	/// Stored sync boundary does not match the connected node.
	#[error("Sync boundary mismatch")]
	SyncBoundaryMismatch,
}

impl ClientError {
	/// Errors that indicate a mismatch between the stored sync state and the connected node.
	pub(crate) fn is_chain_validation_error(&self) -> bool {
		matches!(self, Self::ChainMismatch | Self::SyncBoundaryMismatch)
	}
}

const LOG_TARGET: &str = "eth-rpc::client";
const LOG_TARGET_SUBSCRIPTION: &str = "eth-rpc::subscription";

const REVERT_CODE: i32 = 3;

const NOTIFIER_CAPACITY: usize = 16;

/// 只有确切缺失的存储和完整默认值才能表示待首块；部分零值、错高或错哈希均失败。 / Only the exact missing storage and complete default values can represent the first block; partial zero values, wrong high or wrong hashes all fail.
pub(crate) fn validate_evm_block(
	block: Block,
	number: SubstrateBlockNumber,
	stored_hash: Option<H256>,
	storage_absent: bool,
) -> Result<Option<Block>, ClientError> {
	if storage_absent && stored_hash.is_none() && block == Block::default() {
		return Ok(None);
	}
	if storage_absent || block.number != U256::from(number) || block.hash == H256::zero()
		|| stored_hash != Some(block.hash)
	{
		return Err(ClientError::SyncBoundaryMismatch);
	}
	Ok(Some(block))
}

/// 最佳块通知可能跳过新分叉祖先；先完整校验父链，再交给调用方正序写入。 / The best block notification may skip the new fork ancestor; first check the parent chain completely, and then give it to the call square order for writing.
/// 达到近期窗口仍未找到已索引父块时拒绝，不能把窗口边界当作共同祖先。 / Reject the branch if no indexed parent has been found when the recent-window limit is reached; do not treat the window boundary as a common ancestor.
async fn collect_best_chain<B, Info, Processed, Parent, ProcessedFuture, ParentFuture>(
	block: B,
	info: Info,
	is_processed: Processed,
	parent_by_hash: Parent,
) -> Result<Vec<B>, ClientError>
where
	Info: Fn(&B) -> (SubstrateBlockNumber, SubstrateBlockHash, SubstrateBlockHash),
	Processed: Fn(SubstrateBlockNumber, SubstrateBlockHash) -> ProcessedFuture,
	ProcessedFuture: std::future::Future<Output = bool>,
	Parent: Fn(SubstrateBlockHash) -> ParentFuture,
	ParentFuture: std::future::Future<Output = Result<Option<B>, ClientError>>,
{
	let mut pending = vec![block];
	loop {
		let current = pending.last().ok_or(ClientError::BlockNotFound)?;
		let (number, _, parent_hash) = info(current);
		if number == 0 || is_processed(number - 1, parent_hash).await {
			break;
		}
		if pending.len() == crate::receipt_provider::MAX_CACHED_BLOCKS {
			return Err(ClientError::SyncBoundaryMismatch);
		}
		let parent = parent_by_hash(parent_hash).await?.ok_or(ClientError::BlockNotFound)?;
		let (parent_number, hash, _) = info(&parent);
		if parent_number.checked_add(1) != Some(number) || hash != parent_hash {
			return Err(ClientError::SyncBoundaryMismatch);
		}
		pending.push(parent);
	}
	pending.reverse();
	Ok(pending)
}

impl From<ClientError> for ErrorObjectOwned {
	fn from(err: ClientError) -> Self {
		match err {
			ClientError::SubxtError(subxt::Error::Rpc(subxt::error::RpcError::ClientError(
				subxt::ext::subxt_rpcs::Error::User(err),
			)))
			| ClientError::RpcError(subxt::ext::subxt_rpcs::Error::User(err)) => {
				ErrorObjectOwned::owned::<Vec<u8>>(err.code, err.message, None)
			},
			ClientError::TransactError(EthTransactError::Data(data)) => {
				let msg = match decode_revert_reason(&data) {
					Some(reason) => format!("execution reverted: {reason}"),
					None => "execution reverted".to_string(),
				};

				let data = format!("0x{}", hex::encode(data));
				ErrorObjectOwned::owned::<String>(REVERT_CODE, msg, Some(data))
			},
			ClientError::TransactError(EthTransactError::Message(msg)) => {
				ErrorObjectOwned::owned::<String>(CALL_EXECUTION_FAILED_CODE, msg, None)
			},
			_ => {
				ErrorObjectOwned::owned::<String>(CALL_EXECUTION_FAILED_CODE, err.to_string(), None)
			},
		}
	}
}

/// A client that connects to a substrate node and provides Ethereum-compatible RPC functionality.
#[derive(Clone)]
pub struct Client {
	api: OnlineClient<SrcChainConfig>,
	rpc_client: RpcClient,
	rpc: LegacyRpcMethods<SrcChainConfig>,
	receipt_provider: ReceiptProvider,
	block_provider: SubxtBlockInfoProvider,
	fee_history_provider: FeeHistoryProvider,
	chain_id: u64,
	max_block_weight: Weight,
	/// Whether the node has automine enabled.
	automine: bool,
	/// A notifier, that informs subscribers of new best blocks.
	block_notifier: Option<tokio::sync::broadcast::Sender<H256>>,
	/// A lock to ensure only one subscription can perform write operations at a time.
	subscription_lock: Arc<Mutex<()>>,

	/// Block subscription sender side.
	block_subscription_tx: tokio::sync::broadcast::Sender<Block>,
	/// Log subscription sender side.
	log_subscription_tx: tokio::sync::broadcast::Sender<Log>,
	/// Whether archive mode is enabled
	is_archive: bool,
	/// Whether historic backfill has completed. `false` if not started or in progress.
	backfill_complete: Arc<AtomicBool>,
	/// Queue for backfilling blocks missed during subscription reconnects.
	subscription_gap_queue: SubscriptionGapQueue,
	/// 经实际状态核实的无 Ethereum 区块前缀末端；不是已索引区块，也不写入哈希映射。 / The end of the prefix without Ethereum block verified by the actual status; it is not an indexed block and is not written to the hash mapping.
	pre_evm_tip: Arc<Mutex<Option<SyncCheckpoint>>>,
}

/// A request to backfill a range of missed blocks (both bounds inclusive).
pub(crate) struct GapFillRequest {
	pub from_inclusive: SubstrateBlockNumber,
	pub to_inclusive: SubstrateBlockNumber,
}

/// Queues gap-fill requests for blocks missed during subscription reconnects.
#[derive(Clone)]
pub(crate) struct SubscriptionGapQueue {
	/// Sender half of the gap-fill queue.
	tx: mpsc::Sender<GapFillRequest>,
	/// Queued + in-flight gap fills. Channel length alone is insufficient
	/// because it drops to zero as soon as the receiver dequeues the item.
	pending: Arc<AtomicUsize>,
}

impl SubscriptionGapQueue {
	pub(crate) fn new() -> (Self, mpsc::Receiver<GapFillRequest>) {
		// Each reconnect produces one gap-fill request for the entire missed range,
		// so 32 allows for 32 rapid disconnects before the consumer processes any.
		let (tx, rx) = mpsc::channel(32);
		(Self { tx, pending: Arc::new(AtomicUsize::new(0)) }, rx)
	}

	/// If `current` is not consecutive to `last`, queue a gap-fill for the missing range.
	pub fn detect_and_queue(&self, current: SubstrateBlockNumber, last: SubstrateBlockNumber) {
		if current.saturating_sub(last) <= 1 {
			return;
		}

		let from_inclusive = current.saturating_sub(1);
		let to_inclusive = last.saturating_add(1);
		let gap_len = from_inclusive.saturating_sub(to_inclusive) + 1;
		self.pending.fetch_add(1, Ordering::Release);
		match self.tx.try_send(GapFillRequest { from_inclusive, to_inclusive }) {
			Ok(_) => {
				log::info!(target: LOG_TARGET,
					"🔄 Subscription gap queue: queued #{from_inclusive} down to #{to_inclusive} ({gap_len} blocks)");
			},
			Err(err) => {
				self.pending.fetch_sub(1, Ordering::Release);
				log::warn!(target: LOG_TARGET,
					"🔄 Subscription gap queue error, dropping #{from_inclusive}..#{to_inclusive} ({gap_len} blocks): {err}");
			},
		}
	}

	/// Mark one request as processed.
	pub fn mark_done(&self) {
		let res = self
			.pending
			.fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_sub(1));
		if res.is_err() {
			debug_assert!(false, "subscription gap queue pending counter underflowed");
			log::error!(target: LOG_TARGET,
				"🔄 Subscription gap queue pending counter underflow, delete the database and restart with --eth-pruning=archive to resync");
		}
	}

	/// Returns `true` if there are pending gap-fill requests.
	pub fn has_pending(&self) -> bool {
		self.pending.load(Ordering::Acquire) > 0
	}
}

/// Returns the first EVM block number for main and test nets, `None` otherwise.
fn known_first_evm_block_for_chain(chain_id: u64) -> Option<u32> {
	match chain_id {
		420420417 => Some(4_367_914),  // Paseo Asset Hub
		420420418 => Some(12_234_156), // Kusama Asset Hub
		420420419 => Some(11_405_259), // Polkadot Asset Hub
		420420421 => Some(13_169_391), // Westend Asset Hub
		_ => None,
	}
}

/// Fetch the chain ID from the substrate chain.
async fn chain_id(api: &OnlineClient<SrcChainConfig>) -> Result<u64, ClientError> {
	let query = subxt_client::constants().revive().chain_id().unvalidated();
	api.constants().at(&query).map_err(|err| err.into())
}

/// Fetch the max block weight from the substrate chain.
async fn max_block_weight(api: &OnlineClient<SrcChainConfig>) -> Result<Weight, ClientError> {
	let query = subxt_client::constants().system().block_weights().unvalidated();
	let weights = api.constants().at(&query)?;
	let max_block = weights.per_class.normal.max_extrinsic.unwrap_or(weights.max_block);
	Ok(max_block.0)
}

/// Get the automine status from the node.
async fn get_automine(rpc_client: &RpcClient) -> bool {
	match rpc_client.request::<bool>("getAutomine", rpc_params![]).await {
		Ok(val) => val,
		Err(err) => {
			log::info!(target: LOG_TARGET, "Node does not have getAutomine RPC. Defaulting to automine=false. error: {err:?}");
			false
		},
	}
}

/// Connect to a node at the given URL, and return the underlying API, RPC client, and legacy RPC
/// clients.
pub async fn connect(
	node_rpc_url: &str,
	max_request_size: u32,
	max_response_size: u32,
) -> Result<(OnlineClient<SrcChainConfig>, RpcClient, LegacyRpcMethods<SrcChainConfig>), ClientError>
{
	log::info!(target: LOG_TARGET, "🌐 Connecting to node at: {node_rpc_url} ...");
	let rpc_client = ReconnectingRpcClient::builder()
		.retry_policy(ExponentialBackoff::from_millis(100).max_delay(Duration::from_secs(10)))
		.max_request_size(max_request_size)
		.max_response_size(max_response_size)
		.build(node_rpc_url.to_string())
		.await?;
	let rpc_client = RpcClient::new(rpc_client);
	log::info!(target: LOG_TARGET, "🌟 Connected to node at: {node_rpc_url}");

	let api = OnlineClient::<SrcChainConfig>::from_rpc_client(rpc_client.clone()).await?;
	let rpc = LegacyRpcMethods::<SrcChainConfig>::new(rpc_client.clone());
	Ok((api, rpc_client, rpc))
}

/// 只在宿主内调用原生 RPC；此模块必须保持私有，禁止从外部直接访问 Unsafe 方法。 / Invoke native RPC only inside the host; keep this module private and prohibit direct external access to Unsafe methods.
struct InProcessRpc {
	module: jsonrpsee::RpcModule<()>,
}

type RawRpcValue = Box<serde_json::value::RawValue>;
type TransportError = subxt::ext::subxt_rpcs::Error;

/// 保留原生位置后再筛选 Ethereum payload；原生交易和 inherent 不占 Ethereum 序号。 / Ethereum payload is screened after retaining the native position; native transactions and inherent do not occupy the Ethereum serial number.
fn ethereum_payload_positions(
	payloads: impl IntoIterator<Item = Option<Vec<u8>>>,
) -> Vec<(usize, H256)> {
	payloads
		.into_iter()
		.enumerate()
		.filter_map(|(index, payload)| {
			payload.map(|payload| (index, H256::from(sp_crypto_hashing::keccak_256(&payload))))
		})
		.collect()
}

fn decode_in_process_response(response: &str) -> Result<RawRpcValue, TransportError> {
	// 官方响应逐字段解析原始 JSON，保留 null、大整数及错误 data；untagged 会丢失 RawValue 的原始输入。 / The official response parses the original JSON field by field, retaining null, large integers and error data; untagged will lose the original input of RawValue.
	let response: jsonrpsee::types::Response<'_, RawRpcValue> =
		serde_json::from_str(response).map_err(TransportError::Deserialization)?;
	match response.payload {
		jsonrpsee::types::ResponsePayload::Error(error) => Err(subxt::ext::subxt_rpcs::UserError {
			code: error.code(),
			message: error.message().into(),
			data: error.data().map(ToOwned::to_owned),
		}
		.into()),
		jsonrpsee::types::ResponsePayload::Success(result) => Ok(result.into_owned()),
	}
}

/// 接收器退出时注销官方原生订阅，避免每次重启泄漏服务端订阅任务。 / Log out of the official native subscription when the receiver exits to avoid leaking server subscription tasks every time you restart.
struct InProcessSubscription {
	receiver: tokio::sync::mpsc::Receiver<String>,
	module: jsonrpsee::RpcModule<()>,
	unsubscribe: String,
	id: RawRpcValue,
}

impl Drop for InProcessSubscription {
	fn drop(&mut self) {
		let module = self.module.clone();
		let request = serde_json::json!({
			"jsonrpc": "2.0", "id": 1, "method": self.unsubscribe, "params": [&self.id],
		})
		.to_string();
		if let Ok(handle) = tokio::runtime::Handle::try_current() {
			handle.spawn(async move {
				let _ = module.raw_json_request(&request, 1).await;
			});
		}
	}
}

impl subxt::ext::subxt_rpcs::client::RpcClientT for InProcessRpc {
	fn request_raw<'a>(
		&'a self,
		method: &'a str,
		params: Option<RawRpcValue>,
	) -> subxt::ext::subxt_rpcs::client::RawRpcFuture<'a, RawRpcValue> {
		Box::pin(async move {
			let request = serde_json::json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params.unwrap_or_else(|| serde_json::value::RawValue::from_string("[]".into()).expect("合法 JSON"))}).to_string();
			let (response, _) = self
				.module
				.raw_json_request(&request, 1)
				.await
				.map_err(TransportError::Deserialization)?;
			decode_in_process_response(&response)
		})
	}

	fn subscribe_raw<'a>(
		&'a self,
		method: &'a str,
		params: Option<RawRpcValue>,
		unsubscribe: &'a str,
	) -> subxt::ext::subxt_rpcs::client::RawRpcFuture<
		'a,
		subxt::ext::subxt_rpcs::client::RawRpcSubscription,
	> {
		Box::pin(async move {
			let request = serde_json::json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params.unwrap_or_else(|| serde_json::value::RawValue::from_string("[]".into()).expect("合法 JSON"))}).to_string();
			let (response, receiver) = self
				.module
				.raw_json_request(&request, 256)
				.await
				.map_err(TransportError::Deserialization)?;
			let id = decode_in_process_response(&response)?;
			let id_text = id.get().to_string();
			let state = InProcessSubscription {
				receiver,
				module: self.module.clone(),
				unsubscribe: unsubscribe.into(),
				id,
			};
			let stream = futures::stream::unfold(state, |mut state| async move {
				let notification = state.receiver.recv().await?;
				#[derive(serde::Deserialize)]
				struct Notification {
					params: NotificationParams,
				}
				#[derive(serde::Deserialize)]
				struct NotificationParams {
					result: RawRpcValue,
				}
				let result = serde_json::from_str::<Notification>(&notification)
					.map(|n| n.params.result)
					.map_err(TransportError::Deserialization);
				Some((result, state))
			});
			Ok(subxt::ext::subxt_rpcs::client::RawRpcSubscription {
				stream: Box::pin(stream),
				id: Some(id_text),
			})
		})
	}
}

impl Client {
	/// 在宿主节点进程内初始化官方 RPC，不创建网络连接、监听器或额外 Runtime。 / Initialize the official RPC in the host node process without creating network connections, listeners or additional Runtime.
	/// SQLite 只保留近期块；宿主必须持有并运行返回的同步 Future，退出时一并取消。 / SQLite retains only recent blocks; the host must retain and run the returned synchronization Future and cancel it on shutdown.
	pub async fn from_in_process_rpc(
		module: jsonrpsee::RpcModule<()>,
		keep_latest: usize,
	) -> Result<(Self, futures::future::BoxFuture<'static, Result<(), ClientError>>), ClientError>
	{
		if keep_latest == 0 || keep_latest > crate::MAX_CACHED_BLOCKS {
			return Err(ClientError::ConversionFailed);
		}
		let rpc_client = RpcClient::new(InProcessRpc { module });
		let api = OnlineClient::<SrcChainConfig>::from_rpc_client(rpc_client.clone()).await?;
		let rpc = LegacyRpcMethods::<SrcChainConfig>::new(rpc_client.clone());
		let block_provider = SubxtBlockInfoProvider::new(api.clone(), rpc.clone()).await?;
		// 初始化时 safe/finalized 必须从真实最终链取得，不能暂时冒充 best。 / When initializing, safe/finalized must be obtained from the real final chain, and cannot temporarily pretend to be best.
		let finalized = rpc.chain_get_finalized_head().await?;
		block_provider
			.update_latest(
				Arc::new(api.blocks().at(finalized).await?),
				SubscriptionType::FinalizedBlocks,
			)
			.await;
		let pool = sqlx::sqlite::SqlitePoolOptions::new()
			.max_connections(1)
			.idle_timeout(None)
			.max_lifetime(None)
			.connect("sqlite::memory:")
			.await?;
		let extractor = crate::ReceiptExtractor::new(api.clone()).await?;
		let receipts = ReceiptProvider::new(
			crate::DbContext::new(pool, crate::DbContext::DEFAULT_MAX_VARIABLE_NUMBER),
			block_provider.clone(),
			extractor,
			Some(keep_latest),
		)
		.await?;
		let (gap_queue, gap_rx) = SubscriptionGapQueue::new();
		let client =
			Self::new(api, rpc_client, rpc, block_provider, receipts, false, gap_queue).await?;
		client.rebuild_recent_index(keep_latest).await?;
		let task_client = client.clone();
		let synchronization = Box::pin(async move {
			tokio::try_join!(
				task_client.subscribe_and_cache_new_blocks(SubscriptionType::BestBlocks),
				task_client.subscribe_and_cache_new_blocks(SubscriptionType::FinalizedBlocks),
				async {
					task_client.run_subscription_gap_filler(gap_rx).await;
					Ok::<_, ClientError>(())
				},
			)?;
			Err(ClientError::BlockNotFound)
		});
		Ok((client, synchronization))
	}

	/// Create a new client instance.
	pub(crate) async fn new(
		api: OnlineClient<SrcChainConfig>,
		rpc_client: RpcClient,
		rpc: LegacyRpcMethods<SrcChainConfig>,
		block_provider: SubxtBlockInfoProvider,
		receipt_provider: ReceiptProvider,
		is_archive: bool,
		subscription_gap_queue: SubscriptionGapQueue,
	) -> Result<Self, ClientError> {
		let (chain_id, max_block_weight, automine) =
			tokio::try_join!(chain_id(&api), max_block_weight(&api), async {
				Ok(get_automine(&rpc_client).await)
			},)?;

		// Fall back to 0 when the hardcoded value exceeds the current best block (e.g. zombienet
		// reusing a known chain ID) and backward sync is disabled.
		if !is_archive {
			if let Some(known) = known_first_evm_block_for_chain(chain_id) {
				let best = block_provider.latest_block_number().await;
				if known > best {
					log::debug!(
						target: LOG_TARGET,
						"Hardcoded first EVM block {known} exceeds best block {best} \
						 for chain {chain_id}, defaulting to 0"
					);
					receipt_provider.set_first_evm_block(0).await?;
				}
			}
		}

		let client = Self {
			api,
			rpc_client,
			rpc,
			receipt_provider,
			block_provider,
			fee_history_provider: FeeHistoryProvider::default(),
			chain_id,
			max_block_weight,
			automine,
			block_notifier: automine
				.then(|| tokio::sync::broadcast::channel::<H256>(NOTIFIER_CAPACITY).0),
			subscription_lock: Arc::new(Mutex::new(())),
			block_subscription_tx: tokio::sync::broadcast::channel(256).0,
			log_subscription_tx: tokio::sync::broadcast::channel(1000).0,
			is_archive,
			backfill_complete: Arc::new(AtomicBool::new(false)),
			subscription_gap_queue,
			pre_evm_tip: Arc::new(Mutex::new(None)),
		};

		Ok(client)
	}

	/// Mark historic backfill as complete.
	pub(crate) fn mark_backfill_complete(&self) {
		self.backfill_complete.store(true, Ordering::Release);
	}

	/// Advance the sync_state head label if safe to do so.
	/// Requires: archive mode, historic backfill complete, and no pending gap fills.
	async fn advance_sync_head(&self, block_number: SubstrateBlockNumber, hash: H256) {
		if !self.is_archive
			|| !self.backfill_complete.load(Ordering::Acquire)
			|| self.subscription_gap_queue.has_pending()
		{
			return;
		}

		if let Err(err) = self
			.receipt_provider
			.advance_sync_label(SyncLabel::Head, SyncCheckpoint::new(block_number, hash))
			.await
		{
			log::warn!(target: LOG_TARGET, "Failed to advance sync head: {err:?}");
		}
	}

	/// Creates a block notifier instance.
	pub fn create_block_notifier(&mut self) {
		self.block_notifier = Some(tokio::sync::broadcast::channel::<H256>(NOTIFIER_CAPACITY).0);
	}

	/// Sets a block notifier
	pub fn set_block_notifier(&mut self, notifier: Option<tokio::sync::broadcast::Sender<H256>>) {
		self.block_notifier = notifier;
	}

	pub(crate) fn api(&self) -> &OnlineClient<SrcChainConfig> {
		&self.api
	}

	pub(crate) fn receipt_provider(&self) -> &ReceiptProvider {
		&self.receipt_provider
	}

	pub(crate) fn block_provider(&self) -> &SubxtBlockInfoProvider {
		&self.block_provider
	}

	pub(crate) fn subscription_gap_queue(&self) -> &SubscriptionGapQueue {
		&self.subscription_gap_queue
	}

	/// The earliest block number where the ReviveApi is available.
	/// Resolution order: in-memory value > known-networks table > 0.
	fn earliest_block_number(&self) -> u32 {
		self.receipt_provider
			.first_evm_block()
			.or_else(|| known_first_evm_block_for_chain(self.chain_id))
			.unwrap_or(0)
	}

	/// Subscribe to new blocks, and execute the async closure for each block.
	async fn subscribe_new_blocks<F, Fut>(
		&self,
		subscription_type: SubscriptionType,
		callback: F,
	) -> Result<(), ClientError>
	where
		F: Fn(SubstrateBlock) -> Fut + Send + Sync,
		Fut: std::future::Future<Output = Result<(), ClientError>> + Send,
	{
		let mut block_stream = match subscription_type {
			SubscriptionType::BestBlocks => self.api.blocks().subscribe_best().await,
			SubscriptionType::FinalizedBlocks => self.api.blocks().subscribe_finalized().await,
		}
		.inspect_err(|err| {
			log::error!(target: LOG_TARGET, "Failed to subscribe to blocks: {err:?}");
		})?;

		let mut last_finalized_seen: Option<SubstrateBlockNumber> = None;

		while let Some(block) = block_stream.next().await {
			let block = match block {
				Ok(block) => block,
				Err(err) => {
					if err.is_disconnected_will_reconnect() {
						log::warn!(
							target: LOG_TARGET,
							"The RPC connection was lost and we may have missed a few blocks \
							({subscription_type:?}, last finalized: {last_finalized_seen:?}): {err:?}"
						);
						continue;
					}

					log::error!(target: LOG_TARGET, "Failed to fetch block ({subscription_type:?}): {err:?}");
					return Err(err.into());
				},
			};

			// Acquire lock to ensure only one subscription can perform write operations at a time
			let _guard = self.subscription_lock.lock().await;

			let block_number = block.number();

			// Only check finalized blocks for gaps.
			if subscription_type == SubscriptionType::FinalizedBlocks {
				if let Some(last) = last_finalized_seen {
					self.subscription_gap_queue.detect_and_queue(block_number, last);
				}
				// Update unconditionally — a callback failure doesn't mean the block was missed.
				last_finalized_seen = Some(block_number);
			}

			log::trace!(target: LOG_TARGET_SUBSCRIPTION, "⏳ Processing {subscription_type:?} block: {block_number}");
			if let Err(err) = callback(block).await {
				log::error!(target: LOG_TARGET, "Failed to process block {block_number}: {err:?}");
			} else {
				log::trace!(target: LOG_TARGET_SUBSCRIPTION, "✅ Processed {subscription_type:?} block: {block_number}");
			}
		}

		log::info!(target: LOG_TARGET, "Block subscription ended");
		Ok(())
	}

	/// Extract receipts from a block, persist them and update fee history.
	pub(crate) async fn process_block(
		&self,
		block: &SubstrateBlock,
	) -> Result<(Block, Vec<ReceiptInfo>), ClientError> {
		let block_number = block.number();
		let hash = block.hash();

		macro_rules! time {
			($label:expr, $expr:expr) => {{
				let t = std::time::Instant::now();
				let r = $expr;
				log::trace!(
					target: LOG_TARGET,
					"⏱️ #{block_number} {}: {:?}",
					$label, t.elapsed(),
				);
				r
			}};
		}

		let Some(eth_block) = time!("eth_block", self.checked_evm_block(block).await?) else {
			if self.receipt_provider.first_evm_block().is_some_and(|first| block_number >= first) {
				return Err(ClientError::SyncBoundaryMismatch);
			}
			let mut tip = self.pre_evm_tip.lock().await;
			if tip.is_none_or(|old| old.block_number <= block_number) {
				*tip = Some(SyncCheckpoint::new(block_number, hash));
			}
			return Err(ClientError::EthereumBlockNotReady);
		};
		let receipts = time!(
			"receipts_from_block",
			self.receipt_provider.receipts_from_block(block, eth_block.hash).await?
		);
		time!(
			"insert_block_receipts",
			self.receipt_provider
				.insert_block_receipts(block, &receipts, &eth_block.hash)
				.await?
		);
		if self.receipt_provider.first_evm_block().is_none()
			&& self.pre_evm_tip.lock().await.is_some()
		{
			self.receipt_provider.set_first_evm_block(block_number).await?;
		}

		let (_, receipt_infos): (Vec<_>, Vec<_>) = receipts.into_iter().unzip();
		self.fee_history_provider.update_fee_history(&eth_block, &receipt_infos).await;

		Ok((eth_block, receipt_infos))
	}

	/// 补齐最佳链祖先，复用既有同高分叉清理与幂等收据写入。 / Fill in the best-chain ancestors, reusing the existing same-height fork cleanup and idempotent receipt writes.
	pub(crate) async fn process_best_chain(
		&self,
		block: &SubstrateBlock,
	) -> Result<Block, ClientError> {
		let pre_evm_tip = *self.pre_evm_tip.lock().await;
		if pre_evm_tip == Some(SyncCheckpoint::new(block.number(), block.hash())) {
			return Err(ClientError::EthereumBlockNotReady);
		}
		let pending = collect_best_chain(
			Arc::new(block.clone()),
			|block| (block.number(), block.hash(), block.header().parent_hash),
			|number, hash| async move {
				pre_evm_tip == Some(SyncCheckpoint::new(number, hash))
					|| self.receipt_provider.get_processed_eth_block_hash(number, hash).await.is_some()
			},
			|hash| async move { self.block_provider.block_by_hash(&hash).await },
		)
		.await?;
		let mut latest = None;
		for ancestor in pending {
			match self.process_block(&ancestor).await {
				Ok((eth_block, _)) => latest = Some(eth_block),
				Err(ClientError::EthereumBlockNotReady) if latest.is_none() => {},
				Err(error) => return Err(error),
			}
		}
		latest.ok_or(ClientError::EthereumBlockNotReady)
	}

	/// Start the block subscription, and populate the block cache.
	pub async fn subscribe_and_cache_new_blocks(
		&self,
		subscription_type: SubscriptionType,
	) -> Result<(), ClientError> {
		log::info!(target: LOG_TARGET, "🔌 Subscribing to new blocks ({subscription_type:?})");
		self.subscribe_new_blocks(subscription_type, |block| async {
			let hash = block.hash();

			match subscription_type {
				SubscriptionType::BestBlocks => {
					let eth_block = match self.process_best_chain(&block).await {
						Ok(block) => Some(block),
						Err(ClientError::EthereumBlockNotReady) => None,
						Err(error) => return Err(error),
					};
					// 父链校验及全部索引写入成功后，才推进最佳块并发布通知。 / Advance the best block and publish notifications only after parent-chain validation and every index write succeed.
					self.block_provider.update_latest(Arc::new(block), subscription_type).await;

					if let Some(eth_block) = eth_block {
						if let Some(sender) = &self.block_notifier {
							if sender.receiver_count() > 0 {
								let _ = sender.send(hash);
							}
						}
						if self.block_subscription_tx.receiver_count() > 0 {
							let _ = self.block_subscription_tx.send(eth_block);
						}
					}
				},
				SubscriptionType::FinalizedBlocks => {
					let block_number = block.number();
					let (receipt_infos, eth_hash) = match self
						.receipt_provider
						.get_processed_eth_block_hash(block_number, hash)
						.await
					{
						Some(eth_hash) => {
							log::trace!(target: LOG_TARGET_SUBSCRIPTION,
									"⏩ Finalized block #{block_number} already processed, \
									 skipping extraction");
							(None, eth_hash)
						},
						None => {
							let (eth_block, infos) = match self.process_block(&block).await {
								Ok(result) => result,
								Err(ClientError::EthereumBlockNotReady) => {
									self.block_provider.update_latest(Arc::new(block), subscription_type).await;
									return Ok(());
								},
								Err(error) => return Err(error),
							};
							(Some(infos), eth_block.hash)
						},
					};

					self.block_provider.update_latest(Arc::new(block), subscription_type).await;
					self.advance_sync_head(block_number, hash).await;

					if self.log_subscription_tx.receiver_count() > 0 {
						let logs = match receipt_infos {
							Some(infos) => infos.into_iter().flat_map(|r| r.logs).collect(),
							None => {
								self.receipt_provider
									.logs_by_block_number(block_number, eth_hash)
									.await?
							},
						};
						for log in logs {
							let _ = self.log_subscription_tx.send(log);
						}
					}
				},
			}

			Ok(())
		})
		.await
	}

	/// Get the block hash for the given block number or tag.
	pub async fn block_hash_for_tag(
		&self,
		at: BlockNumberOrTagOrHash,
	) -> Result<SubstrateBlockHash, ClientError> {
		match at {
			BlockNumberOrTagOrHash::BlockHash(hash) => self
				.resolve_substrate_hash(&hash)
				.await
				.ok_or(ClientError::EthereumBlockNotFound),
			BlockNumberOrTagOrHash::BlockNumber(block_number) => {
				let n: SubstrateBlockNumber =
					(block_number).try_into().map_err(|_| ClientError::ConversionFailed)?;
				let hash = self.get_block_hash(n).await?.ok_or(ClientError::BlockNotFound)?;
				Ok(hash)
			},
			BlockNumberOrTagOrHash::BlockTag(BlockTag::Finalized | BlockTag::Safe) => {
				let block = self.latest_finalized_block().await;
				Ok(block.hash())
			},
			BlockNumberOrTagOrHash::BlockTag(BlockTag::Earliest) => {
				let hash = self
					.get_block_hash(self.earliest_block_number())
					.await?
					.ok_or(ClientError::BlockNotFound)?;
				Ok(hash)
			},
			BlockNumberOrTagOrHash::BlockTag(_) => {
				let block = self.latest_block().await;
				Ok(block.hash())
			},
		}
	}

	/// Get the storage API for the given block.
	pub fn storage_api(&self, block_hash: H256) -> StorageApi {
		StorageApi::new(self.api.storage().at(block_hash))
	}

	/// Get the runtime API for the given block.
	pub fn runtime_api(&self, block_hash: H256) -> RuntimeApi {
		RuntimeApi::new(self.api.runtime_api().at(block_hash))
	}

	/// Get the latest finalized block.
	pub async fn latest_finalized_block(&self) -> Arc<SubstrateBlock> {
		self.block_provider.latest_finalized_block().await
	}

	/// Get the latest best block.
	pub async fn latest_block(&self) -> Arc<SubstrateBlock> {
		self.block_provider.latest_block().await
	}

	/// Submit an ethereum transaction and return a stream of transaction status updates.
	async fn submit_transaction(
		&self,
		call: subxt::tx::DefaultPayload<EthTransact>,
	) -> Result<StreamOfResults<TransactionStatus<SubstrateBlockHash>>, ClientError> {
		let ext = self.api.tx().create_unsigned(&call.unvalidated()).map_err(ClientError::from)?;

		let sub = self
			.rpc_client
			.subscribe(
				"author_submitAndWatchExtrinsic",
				rpc_params![to_hex(ext.encoded())],
				"author_unwatchExtrinsic",
			)
			.await?;

		let sub = sub.map_err(|e| e.into());
		Ok(StreamOf::new(Box::pin(sub)))
	}

	/// Expose the transaction API.
	pub async fn submit(
		&self,
		call: subxt::tx::DefaultPayload<EthTransact>,
	) -> Result<TransactionStatus<SubstrateBlockHash>, ClientError> {
		let mut progress = self.submit_transaction(call).await.inspect_err(|err| {
			log::debug!(target: LOG_TARGET, "Failed to submit transaction: {err:?}");
		})?;

		tokio::time::timeout(Duration::from_secs(5), async {
			if let Some(status) = progress.next().await {
				match status {
					Ok(
						tx @ (TransactionStatus::Future |
						TransactionStatus::Ready |
						// Add other events that follow Ready here for completeness,
						// but they can be ignored.
						TransactionStatus::Broadcast(_) |
						TransactionStatus::InBlock(_) |
						TransactionStatus::FinalityTimeout(_) |
						TransactionStatus::Retracted(_) |
						TransactionStatus::Finalized(_)),
					) => {
						return Ok(tx);
					},
					Ok(
						tx @ (TransactionStatus::Usurped(_) |
						TransactionStatus::Dropped |
						TransactionStatus::Invalid),
					) => {
						return Err(ClientError::SubmitError(tx.into()));
					},
					Err(err) => {
						log::debug!(target: LOG_TARGET, "Transaction submission failed: {err:?}");
						return Err(ClientError::from(err));
					},
				}
			}
			return Err(ClientError::SubmitError(SubmitError::StreamEnded));
		})
		.await
		.map_err(|_| ClientError::Timeout)?
	}

	/// Get an EVM transaction receipt by hash.
	pub async fn receipt(&self, tx_hash: &H256) -> Option<ReceiptInfo> {
		self.receipt_provider.receipt_by_hash(tx_hash).await
	}

	/// Get The post dispatch weight associated with this Ethereum transaction hash.
	pub async fn post_dispatch_weight(&self, tx_hash: &H256) -> Option<Weight> {
		use crate::subxt_client::system::events::ExtrinsicSuccess;
		let ReceiptInfo { block_hash, .. } = self.receipt(tx_hash).await?;
		let block_hash = self.resolve_substrate_hash(&block_hash).await?;
		let native_index = self
			.ethereum_extrinsic_positions(block_hash)
			.await
			.ok()?
			.into_iter()
			.find(|(_, hash)| hash == tx_hash)?
			.0;
		let block = self.block_provider.block_by_hash(&block_hash).await.ok()??;
		let ext = block.extrinsics().await.ok()?.iter().nth(native_index)?;
		let event = ext.events().await.ok()?.find_first::<ExtrinsicSuccess>().ok()??;
		Some(event.dispatch_info.weight.0)
	}

	/// Ethereum 回执序号与原生执行序号不同；权重及追踪按原生位置绑定同一已签名 payload。 / Ethereum receipt indices differ from native execution indices; bind weights and traces to the same signed payload at its native position.
	async fn ethereum_extrinsic_positions(
		&self,
		block_hash: H256,
	) -> Result<Vec<(usize, H256)>, ClientError> {
		let block = self
			.block_provider
			.block_by_hash(&block_hash)
			.await?
			.ok_or(ClientError::BlockNotFound)?;
		Ok(ethereum_payload_positions(
			block.extrinsics().await?.iter().map(|ext| {
				ext.as_extrinsic::<EthTransact>().ok().flatten().map(|call| call.payload)
			}),
		))
	}

	pub async fn sync_state(
		&self,
	) -> Result<sc_rpc::system::SyncState<SubstrateBlockNumber>, ClientError> {
		let client = self.rpc_client.clone();
		let sync_state: sc_rpc::system::SyncState<SubstrateBlockNumber> =
			client.request("system_syncState", Default::default()).await?;
		Ok(sync_state)
	}

	/// Get the syncing status of the chain.
	pub async fn syncing(&self) -> Result<SyncingStatus, ClientError> {
		let health = self.rpc.system_health().await?;

		let status = if health.is_syncing {
			let sync_state = self.sync_state().await?;
			SyncingProgress {
				current_block: Some(sync_state.current_block.into()),
				highest_block: Some(sync_state.highest_block.into()),
				starting_block: Some(sync_state.starting_block.into()),
			}
			.into()
		} else {
			SyncingStatus::Bool(false)
		};

		Ok(status)
	}

	/// Get an EVM transaction receipt by hash.
	pub async fn receipt_by_hash_and_index(
		&self,
		block_hash: &H256,
		transaction_index: usize,
	) -> Option<ReceiptInfo> {
		self.receipt_provider
			.receipt_by_block_hash_and_index(block_hash, transaction_index)
			.await
	}

	pub async fn signed_tx_by_hash(&self, tx_hash: &H256) -> Option<TransactionSigned> {
		self.receipt_provider.signed_tx_by_hash(tx_hash).await
	}

	/// Get receipts count per block.
	pub async fn receipts_count_per_block(&self, block_hash: &SubstrateBlockHash) -> Option<usize> {
		self.receipt_provider.receipts_count_per_block(block_hash).await
	}

	/// Get an EVM transaction receipt by specified Ethereum block hash.
	pub async fn receipt_by_ethereum_hash_and_index(
		&self,
		ethereum_hash: &H256,
		transaction_index: usize,
	) -> Option<ReceiptInfo> {
		// Fallback: use hash as Substrate hash if Ethereum hash cannot be resolved
		let substrate_hash =
			self.resolve_substrate_hash(ethereum_hash).await.unwrap_or_else(|| {
				log::trace!(target: LOG_TARGET,
					"receipt_by_ethereum_hash_and_index: no ETH-to-substrate mapping for \
					 {ethereum_hash:?}, falling back to substrate hash lookup");
				*ethereum_hash
			});
		self.receipt_by_hash_and_index(&substrate_hash, transaction_index).await
	}

	/// Get the system health.
	pub async fn system_health(&self) -> Result<SystemHealth, ClientError> {
		let health = self.rpc.system_health().await?;
		Ok(health)
	}

	/// Get the block number of the latest block.
	pub async fn block_number(&self) -> Result<SubstrateBlockNumber, ClientError> {
		let latest_block = self.block_provider.latest_block().await;
		if self.checked_evm_block(&latest_block).await?.is_none() {
			return Err(ClientError::EthereumBlockNotReady);
		}
		Ok(latest_block.number())
	}

	/// Get a block hash for the given block number.
	pub async fn get_block_hash(
		&self,
		block_number: SubstrateBlockNumber,
	) -> Result<Option<SubstrateBlockHash>, ClientError> {
		let maybe_block = self.block_provider.block_by_number(block_number).await?;
		Ok(maybe_block.map(|block| block.hash()))
	}

	/// Get a block for the specified hash or number.
	pub async fn block_by_number_or_tag(
		&self,
		block: &BlockNumberOrTag,
	) -> Result<Option<Arc<SubstrateBlock>>, ClientError> {
		match block {
			BlockNumberOrTag::U256(n) => {
				let n = (*n).try_into().map_err(|_| ClientError::ConversionFailed)?;
				self.block_by_number(n).await
			},
			BlockNumberOrTag::BlockTag(BlockTag::Finalized | BlockTag::Safe) => {
				let block = self.block_provider.latest_finalized_block().await;
				Ok(Some(block))
			},
			BlockNumberOrTag::BlockTag(BlockTag::Earliest) => {
				if self.receipt_provider.first_evm_block().is_none()
					&& self.pre_evm_tip.lock().await.is_some()
				{
					return Ok(None);
				}
				self.block_by_number(self.earliest_block_number()).await
			},
			BlockNumberOrTag::BlockTag(_) => {
				let block = self.block_provider.latest_block().await;
				Ok(Some(block))
			},
		}
	}

	/// Get a block by hash
	pub async fn block_by_hash(
		&self,
		hash: &SubstrateBlockHash,
	) -> Result<Option<Arc<SubstrateBlock>>, ClientError> {
		self.block_provider.block_by_hash(hash).await
	}

	/// Resolve Ethereum block hash to Substrate block hash, then get the block.
	/// This method provides the abstraction layer needed by the RPC APIs.
	pub async fn resolve_substrate_hash(&self, ethereum_hash: &H256) -> Option<H256> {
		self.receipt_provider.get_substrate_hash(ethereum_hash).await
	}

	/// Resolve Substrate block hash to Ethereum block hash, then get the block.
	/// This method provides the abstraction layer needed by the RPC APIs.
	pub async fn resolve_ethereum_hash(&self, substrate_hash: &H256) -> Option<H256> {
		self.receipt_provider.get_ethereum_hash(substrate_hash).await
	}

	/// Get a block by Ethereum hash with automatic resolution to Substrate hash.
	/// Falls back to treating the hash as a Substrate hash if no mapping exists.
	pub async fn block_by_ethereum_hash(
		&self,
		ethereum_hash: &H256,
	) -> Result<Option<Arc<SubstrateBlock>>, ClientError> {
		// First try to resolve the Ethereum hash to a Substrate hash
		if let Some(substrate_hash) = self.resolve_substrate_hash(ethereum_hash).await {
			return self.block_by_hash(&substrate_hash).await;
		}

		// Fallback: treat the provided hash as a Substrate hash (backward compatibility)
		log::trace!(target: LOG_TARGET,
			"block_by_ethereum_hash: no ETH-to-substrate mapping for {ethereum_hash:?}, \
			 falling back to substrate hash lookup");
		self.block_by_hash(ethereum_hash).await
	}

	/// Get a block by number
	pub async fn block_by_number(
		&self,
		block_number: SubstrateBlockNumber,
	) -> Result<Option<Arc<SubstrateBlock>>, ClientError> {
		self.block_provider.block_by_number(block_number).await
	}

	async fn tracing_block(
		&self,
		block_hash: H256,
	) -> Result<
		sp_runtime::generic::Block<
			sp_runtime::generic::Header<u32, sp_runtime::traits::BlakeTwo256>,
			sp_runtime::OpaqueExtrinsic,
		>,
		ClientError,
	> {
		let signed_block: Option<
			sp_runtime::generic::SignedBlock<
				sp_runtime::generic::Block<
					sp_runtime::generic::Header<u32, sp_runtime::traits::BlakeTwo256>,
					sp_runtime::OpaqueExtrinsic,
				>,
			>,
		> = self.rpc_client.request("chain_getBlock", rpc_params![block_hash]).await?;

		Ok(signed_block.ok_or(ClientError::BlockNotFound)?.block)
	}

	/// Get the transaction traces for the given block.
	pub async fn trace_block_by_number(
		&self,
		at: BlockNumberOrTag,
		config: TracerType,
	) -> Result<Vec<TransactionTrace>, ClientError> {
		if self.receipt_provider.is_before_earliest_block(&at) {
			return Ok(vec![]);
		}

		let block_hash = self.block_hash_for_tag(at.into()).await?;
		let block = self.tracing_block(block_hash).await?;
		let parent_hash = block.header().parent_hash;
		// Block 0 has no parent — there is nothing to trace.
		if parent_hash == Default::default() {
			return Ok(vec![]);
		}
		let runtime_api = RuntimeApi::new(self.api.runtime_api().at(parent_hash));
		let traces = runtime_api.trace_block(block, config.clone()).await?;

		let mut hashes: std::collections::HashMap<_, _> =
			self.ethereum_extrinsic_positions(block_hash).await?.into_iter().collect();

		let traces = traces.into_iter().filter_map(|(index, trace)| {
			Some(TransactionTrace { tx_hash: hashes.remove(&(index as usize))?, trace })
		});

		Ok(traces.collect())
	}

	/// Get the transaction traces for the given transaction.
	pub async fn trace_transaction(
		&self,
		transaction_hash: H256,
		config: TracerType,
	) -> Result<Trace, ClientError> {
		let (block_hash, _) = self
			.receipt_provider
			.find_transaction(&transaction_hash)
			.await
			.ok_or(ClientError::EthExtrinsicNotFound)?;
		let native_index = self
			.ethereum_extrinsic_positions(block_hash)
			.await?
			.into_iter()
			.find(|(_, hash)| *hash == transaction_hash)
			.ok_or(ClientError::EthExtrinsicNotFound)?
			.0;

		let block = self.tracing_block(block_hash).await?;
		let parent_hash = block.header.parent_hash;
		let runtime_api = self.runtime_api(parent_hash);

		runtime_api
			.trace_tx(
				block,
				u32::try_from(native_index).map_err(|_| ClientError::ConversionFailed)?,
				config,
			)
			.await
	}

	/// Get the transaction traces for the given block.
	pub async fn trace_call(
		&self,
		transaction: GenericTransaction,
		block: BlockNumberOrTagOrHash,
		config: TracerType,
		state_overrides: Option<StateOverrideSet>,
	) -> Result<Trace, ClientError> {
		let block_hash = self.block_hash_for_tag(block).await?;
		let runtime_api = self.runtime_api(block_hash);
		runtime_api.trace_call(transaction, config, state_overrides).await
	}

	/// 同一状态读取区块与本高度哈希；仅默认对象需再核对原始存储是否确实不存在。 / The same state reads the block and this height hash; only the default object needs to check whether the original storage does not exist.
	async fn checked_evm_block(&self, block: &SubstrateBlock) -> Result<Option<Block>, ClientError> {
		let runtime = self.runtime_api(block.hash());
		let eth_block = runtime.eth_block().await?;
		let hash = runtime.eth_block_hash(U256::from(block.number())).await?;
		let storage_absent = if eth_block == Block::default() {
			let key = [sp_crypto_hashing::twox_128(b"Revive"), sp_crypto_hashing::twox_128(b"EthereumBlock")].concat();
			self.api.storage().at(block.hash()).fetch_raw(key).await?.is_none()
		} else { false };
		let result = validate_evm_block(eth_block, block.number(), hash, storage_absent)?;
		if result.is_none() && self.receipt_provider.first_evm_block()
			.is_some_and(|first| block.number() >= first)
		{
			return Err(ClientError::SyncBoundaryMismatch);
		}
		Ok(result)
	}

	/// Get the EVM block for the given Substrate block, preserving genuine read errors.
	pub async fn evm_block(
		&self,
		block: Arc<SubstrateBlock>,
		hydrated_transactions: bool,
	) -> Result<Option<Block>, ClientError> {
		log::trace!(target: LOG_TARGET, "Get Ethereum block for hash {:?}", block.hash());

		if self
			.receipt_provider
			.is_before_earliest_block(&BlockNumberOrTag::U256(U256::from(block.number())))
		{
			log::trace!(target: LOG_TARGET,
				"Block #{} is before receipt floor, skipping", block.number());
			return Ok(None);
		}

		// This could potentially fail under below circumstances:
		//  - state has been pruned
		//  - the block author cannot be obtained from the digest logs (highly unlikely)
		//  - the node we are targeting has an outdated revive pallet (or ETH block functionality is
		//    disabled)
		match self.checked_evm_block(&block).await? {
			Some(mut eth_block) => {
				log::trace!(target: LOG_TARGET, "Ethereum block from runtime API hash {:?}", eth_block.hash);

				if hydrated_transactions {
					// Hydrate the block.
					let tx_infos = self
						.receipt_provider
						.receipts_from_block(&block, eth_block.hash)
						.await
						.inspect_err(|err| {
							log::trace!(target: LOG_TARGET,
								"Failed to extract receipts for block #{}: {err:?}",
								block.number());
						})?
						.into_iter()
						.map(|(signed_tx, receipt)| TransactionInfo::new(&receipt, signed_tx))
						.collect::<Vec<_>>();

					eth_block.transactions = HashesOrTransactionInfos::TransactionInfos(tx_infos);
				}

				Ok(Some(eth_block))
			},
			None => Ok(None),
		}
	}

	/// Get the chain ID.
	pub fn chain_id(&self) -> u64 {
		self.chain_id
	}

	/// Get the Max Block Weight.
	pub fn max_block_weight(&self) -> Weight {
		self.max_block_weight
	}

	/// Get the block notifier, if automine is enabled or Self::create_block_notifier was called.
	pub fn block_notifier(&self) -> Option<tokio::sync::broadcast::Sender<H256>> {
		self.block_notifier.clone()
	}

	/// Get the logs matching the given filter.
	pub async fn logs(&self, filter: Option<Filter>) -> Result<Vec<Log>, ClientError> {
		let earliest = U256::from(self.earliest_block_number());
		let latest = U256::from(self.latest_block().await.number());
		let finalized = U256::from(self.latest_finalized_block().await.number());
		let resolve_block_number = |block: BlockNumberOrTag| match block {
			BlockNumberOrTag::U256(v) => Ok(v),
			BlockNumberOrTag::BlockTag(BlockTag::Earliest) => Ok(earliest),
			BlockNumberOrTag::BlockTag(BlockTag::Latest | BlockTag::Pending) => Ok(latest),
			BlockNumberOrTag::BlockTag(BlockTag::Safe | BlockTag::Finalized) => Ok(finalized),
		};

		let logs = self
			.receipt_provider
			.logs(filter, &resolve_block_number)
			.await
			.map_err(ClientError::LogFilterFailed)?;

		Ok(logs)
	}

	pub async fn fee_history(
		&self,
		block_count: u32,
		latest_block: BlockNumberOrTag,
		reward_percentiles: Option<Vec<f64>>,
	) -> Result<FeeHistoryResult, ClientError> {
		let Some(latest_block) = self.block_by_number_or_tag(&latest_block).await? else {
			return Err(ClientError::BlockNotFound);
		};

		self.fee_history_provider
			.fee_history(block_count, latest_block.number(), reward_percentiles)
			.await
	}

	/// Check if automine is enabled.
	pub fn is_automine(&self) -> bool {
		self.automine
	}

	/// Get the automine status from the node.
	pub async fn get_automine(&self) -> bool {
		get_automine(&self.rpc_client).await
	}

	/// Gets the block subscription rx side of the channel.
	pub fn get_block_subscription_rx(&self) -> tokio::sync::broadcast::Receiver<Block> {
		self.block_subscription_tx.subscribe()
	}

	/// Gets the log subscription rx side of the channel.
	pub fn get_log_subscription_rx(&self) -> tokio::sync::broadcast::Receiver<Log> {
		self.log_subscription_tx.subscribe()
	}
}

fn to_hex(bytes: impl AsRef<[u8]>) -> String {
	format!("0x{}", hex::encode(bytes.as_ref()))
}

#[cfg(test)]
mod in_process_tests {
	use super::*;
	use futures::StreamExt;
	use subxt::ext::subxt_rpcs::client::RpcClientT;

	type TestHeader = (SubstrateBlockNumber, H256, H256);

	#[test]
	fn transition_requires_missing_storage_and_complete_default_block() {
		assert_eq!(validate_evm_block(Block::default(), 17, None, true).unwrap(), None);
		for (block, hash, absent) in [
			(Block::default(), None, false),
			(Block::default(), Some(H256::zero()), true),
			(Block { number: 17.into(), ..Default::default() }, None, true),
			(Block { gas_limit: 1.into(), ..Default::default() }, None, true),
		] {
			assert!(matches!(validate_evm_block(block, 17, hash, absent),
				Err(ClientError::SyncBoundaryMismatch)));
		}
	}

	#[test]
	fn real_ethereum_block_requires_matching_height_and_runtime_hash() {
		let hash = H256::from_low_u64_be(9);
		let block = Block { number: 18.into(), hash, ..Default::default() };
		assert_eq!(validate_evm_block(block.clone(), 18, Some(hash), false).unwrap(), Some(block.clone()));
		for (number, stored_hash, absent) in [
			(17, Some(hash), false), (18, None, false),
			(18, Some(H256::from_low_u64_be(10)), false), (18, Some(hash), true),
		] {
			assert!(matches!(validate_evm_block(block.clone(), number, stored_hash, absent),
				Err(ClientError::SyncBoundaryMismatch)));
		}
		// 真正的Ethereum创世块可以是0号，但哈希不能为零。 / A genuine Ethereum genesis block may have block number 0, but its hash must not be zero.
		let genesis = Block { hash, ..Default::default() };
		assert!(validate_evm_block(genesis, 0, Some(hash), false).unwrap().is_some());
	}

	#[tokio::test]
	async fn first_real_block_stops_only_at_verified_pre_evm_parent_hash() {
		let boundary = (17, H256::from_low_u64_be(17));
		let tip = (18, H256::from_low_u64_be(18), boundary.1);
		let pending = collect_best_chain(tip, |header: &TestHeader| *header,
			|number, hash| std::future::ready((number, hash) == boundary),
			|_| std::future::ready(Err::<Option<TestHeader>, _>(ClientError::BlockNotFound)),
		).await.unwrap();
		assert_eq!(pending, vec![tip]);
		let fork = (18, tip.1, H256::from_low_u64_be(117));
		assert!(matches!(collect_best_chain(fork, |header: &TestHeader| *header,
			|number, hash| std::future::ready((number, hash) == boundary),
			|_| std::future::ready(Err::<Option<TestHeader>, _>(ClientError::BlockNotFound)),
		).await, Err(ClientError::BlockNotFound)));
	}

	#[tokio::test]
	async fn best_chain_includes_skipped_fork_parent_in_canonical_order() {
		// 已索引 A1/A2，只收到 B3 通知；必须先写 B2，才能触发 A2 的同高分叉清理。 / A1/A2 has been indexed, and only B3 notifications have been received; B2 must be written first to trigger A2's high fork cleaning.
		let a1 = H256::from_low_u64_be(1);
		let a2 = H256::from_low_u64_be(2);
		let b2 = (2, H256::from_low_u64_be(12), a1);
		let b3 = (3, H256::from_low_u64_be(13), b2.1);
		let fetched = std::sync::Mutex::new(Vec::new());
		let pending = collect_best_chain(
			b3,
			|header: &TestHeader| *header,
			|number, hash| {
				std::future::ready((number == 1 && hash == a1) || (number == 2 && hash == a2))
			},
			|hash| {
				fetched.lock().unwrap().push(hash);
				std::future::ready(Ok((hash == b2.1).then_some(b2)))
			},
		)
		.await
		.unwrap();
		assert_eq!(pending, vec![b2, b3]);
		assert_eq!(*fetched.lock().unwrap(), vec![b2.1]);
	}

	#[tokio::test]
	async fn best_chain_duplicate_tip_stops_at_indexed_parent() {
		let parent = H256::from_low_u64_be(2);
		let tip = (3, H256::from_low_u64_be(3), parent);
		let pending = collect_best_chain(
			tip,
			|header: &TestHeader| *header,
			|number, hash| std::future::ready(number == 2 && hash == parent),
			|_| std::future::ready(Err::<Option<TestHeader>, _>(ClientError::BlockNotFound)),
		)
		.await
		.unwrap();
		assert_eq!(pending, vec![tip]);
	}

	#[tokio::test]
	async fn best_chain_rejects_missing_or_invalid_parent_before_returning_a_plan() {
		let parent_hash = H256::from_low_u64_be(2);
		let tip = (3, H256::from_low_u64_be(3), parent_hash);
		for parent in [None, Some((1, parent_hash, H256::zero())), Some((2, tip.1, H256::zero()))] {
			let result = collect_best_chain(
				tip,
				|header: &TestHeader| *header,
				|_, _| std::future::ready(false),
				|_| std::future::ready(Ok(parent)),
			)
			.await;
			if parent.is_none() {
				assert!(matches!(result, Err(ClientError::BlockNotFound)));
			} else {
				assert!(matches!(result, Err(ClientError::SyncBoundaryMismatch)));
			}
		}
		let result = collect_best_chain(
			tip,
			|header: &TestHeader| *header,
			|_, _| std::future::ready(false),
			|_| std::future::ready(Err::<Option<TestHeader>, _>(ClientError::ChainMismatch)),
		)
		.await;
		assert!(matches!(result, Err(ClientError::ChainMismatch)));
	}

	#[tokio::test]
	async fn best_chain_requires_a_verified_boundary_within_the_recent_window() {
		// 窗口恰满时允许已索引父块；再多一块必须拒绝，不能返回残缺的写入计划。 / An indexed parent is allowed exactly at the window limit; reject one block beyond it instead of returning an incomplete write plan.
		let limit = crate::receipt_provider::MAX_CACHED_BLOCKS as u32;
		let header = |number: u32| {
			(
				number,
				H256::from_low_u64_be(number.into()),
				H256::from_low_u64_be((number - 1).into()),
			)
		};
		for (tip, succeeds) in [(limit + 1, true), (limit + 2, false)] {
			let result = collect_best_chain(
				header(tip),
				|header: &TestHeader| *header,
				|number, hash| std::future::ready(number == 1 && hash == H256::from_low_u64_be(1)),
				|hash| std::future::ready(Ok(Some(header(hash.to_low_u64_be() as u32)))),
			)
			.await;
			if succeeds {
				let pending = result.unwrap();
				assert_eq!(pending.len(), limit as usize);
				assert_eq!(pending.first().unwrap().0, 2);
				assert_eq!(pending.last().unwrap().0, tip);
			} else {
				assert!(matches!(result, Err(ClientError::SyncBoundaryMismatch)));
			}
		}
	}

	#[tokio::test]
	async fn best_chain_genesis_does_not_underflow_or_fetch_a_parent() {
		let genesis = (0, H256::from_low_u64_be(1), H256::zero());
		let pending = collect_best_chain(
			genesis,
			|header: &TestHeader| *header,
			|_, _| std::future::ready(false),
			|_| std::future::ready(Err::<Option<TestHeader>, _>(ClientError::BlockNotFound)),
		)
		.await
		.unwrap();
		assert_eq!(pending, vec![genesis]);
	}

	#[test]
	fn mixed_transactions_keep_native_positions_for_weight_and_tracing() {
		// 固定 Keccak 向量验证 payload 哈希，并证明筛选后不能把原生位置 1、3 改成 0、1。 / Verify payload hashes with fixed Keccak vectors and prove that filtering cannot renumber native positions 1 and 3 as 0 and 1.
		let positions =
			ethereum_payload_positions([None, Some(b"abc".to_vec()), None, Some(vec![])]);
		let abc: H256 = "0x4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45"
			.parse()
			.unwrap();
		let empty: H256 = "0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
			.parse()
			.unwrap();
		assert_eq!(positions, vec![(1, abc), (3, empty)]);
		assert!(ethereum_payload_positions([None, None]).is_empty());
		assert!(ethereum_payload_positions([]).is_empty());
	}

	#[test]
	fn response_decoder_preserves_raw_payload_and_error_data() {
		// 数值不经过浮点或 Value 转换；缺项、重复字段和互斥字段继续拒绝。 / Do not pass numeric values through floating point or Value conversions; continue rejecting missing, duplicate, and mutually exclusive fields.
		for raw in ["null", "18446744073709551616", "1e400", r#"{"items":[true,null,"x"]}"#] {
			let response = format!(r#"{{"jsonrpc":"2.0","id":1,"result":{raw}}}"#);
			assert_eq!(decode_in_process_response(&response).unwrap().get(), raw);
		}
		let Err(TransportError::User(error)) = decode_in_process_response(
			r#"{"jsonrpc":"2.0","id":1,"error":{"code":3,"message":"reverted","data":"0xdead"}}"#,
		) else {
			panic!("应保留官方 RPC 错误");
		};
		assert_eq!(error.code, 3);
		assert_eq!(error.message, "reverted");
		assert_eq!(error.data.unwrap().get(), r#""0xdead""#);
		for response in [
			r#"{"jsonrpc":"2.0","id":1}"#,
			r#"{"jsonrpc":"2.0","id":1,"result":1,"result":2}"#,
			r#"{"jsonrpc":"2.0","id":1,"result":null,"error":{"code":3,"message":"reverted"}}"#,
		] {
			assert!(decode_in_process_response(response).is_err());
		}
	}

	#[tokio::test]
	async fn transport_preserves_values_null_and_errors_without_a_listener() {
		let mut module = jsonrpsee::RpcModule::new(());
		module
			.register_method("sum", |params, _, _| {
				let values: Vec<u64> = params.parse()?;
				Ok::<_, jsonrpsee::types::ErrorObjectOwned>(values.into_iter().sum::<u64>())
			})
			.unwrap();
		module.register_method("empty", |_, _, _| Option::<u64>::None).unwrap();
		let transport = InProcessRpc { module };
		let params = serde_json::value::RawValue::from_string("[2,3]".into()).unwrap();
		assert_eq!(transport.request_raw("sum", Some(params)).await.unwrap().get(), "5");
		assert_eq!(transport.request_raw("empty", None).await.unwrap().get(), "null");
		assert!(matches!(
			transport.request_raw("unknown", None).await,
			Err(TransportError::User(_))
		));
		assert!(decode_in_process_response(r#"{"jsonrpc":"2.0","id":1}"#).is_err());
	}

	#[tokio::test]
	async fn transport_subscription_forwards_results_and_releases_the_server_sink() {
		let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let active_server = active.clone();
		let mut module = jsonrpsee::RpcModule::new(());
		module
			.register_subscription("heads", "heads", "unheads", move |_, pending, _, _| {
				let active = active_server.clone();
				async move {
					let sink = pending.accept().await?;
					active.fetch_add(1, Ordering::SeqCst);
					sink.send(jsonrpsee::SubscriptionMessage::from_json(&42u64).unwrap()).await?;
					sink.closed().await;
					active.fetch_sub(1, Ordering::SeqCst);
					Ok::<_, jsonrpsee::core::StringError>(())
				}
			})
			.unwrap();
		let transport = InProcessRpc { module };
		let mut subscription = transport.subscribe_raw("heads", None, "unheads").await.unwrap();
		assert_eq!(subscription.stream.next().await.unwrap().unwrap().get(), "42");
		assert_eq!(active.load(Ordering::SeqCst), 1);
		drop(subscription);
		tokio::time::timeout(Duration::from_secs(1), async {
			while active.load(Ordering::SeqCst) != 0 {
				tokio::task::yield_now().await;
			}
		})
		.await
		.unwrap();
	}
}
