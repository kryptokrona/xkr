//! Wallet sync responses (`Core::getWalletSyncData`, `Core::getGlobalIndexesForRange`) in the
//! exact JSON shape of the C++ `wallet_types::WalletBlockInfo` serializers in `rpc_server.cpp`.

use serde::{Serialize, Serializer};
use xkr_chain::Chain;
use xkr_serialization::{decode_block, decode_transaction_prefix, transaction_hash};
use xkr_types::{Block, Hash, TxInput, TxOutput};

use crate::handlers::{ApiError, top_index};

/// `BLOCKS_SYNCHRONIZING_DEFAULT_COUNT`: blocks per `/getwalletsyncdata` call when the request
/// has no `blockCount` (or 0), as a C++ node answers.
const WALLET_SYNC_DEFAULT_BLOCKS: u64 = 100;

/// Most blocks per `/getwalletsyncdata` call (a C++ node sends at most 100).
const WALLET_SYNC_MAX_BLOCKS: u64 = 1000;

/// Bytes of JSON after which a `/getwalletsyncdata` answer stops: the answer is the only
/// buffer that grows with the block count (one block is decoded at a time), so this bounds the
/// memory of a request. The block that passes it is still included (an answer always has at
/// least one block); the wallet asks again from where the answer ends. 1000 blocks are 2-7 MB.
const WALLET_SYNC_MAX_BYTES: usize = 8 * 1024 * 1024;

/// `Core::getPubKeyFromExtra` (`xkr_types::wallet_tx_public_key`): the fields are read in
/// order, so the key is found whatever comes before it, also a payment id nonce
/// (`WalletBackend` writes the nonce first). When the fields do not parse up to a key, the 32
/// bytes after the first `0x01` byte (all zeros if absent or truncated). The state hashes
/// (`xkr_chain::state`) use the same function.
#[must_use]
pub fn pub_key_from_extra(extra: &[u8]) -> [u8; 32] {
    xkr_types::wallet_tx_public_key(extra)
}

/// `Core::getPaymentIDFromExtra`: the payment id of `extra` as lowercase hex, or an empty
/// string. The fields are read in order (`xkr_types::payment_id`); when they do not parse,
/// the first `0x02 <size> 0x00 <32 bytes>` occurrence.
#[must_use]
pub fn payment_id_from_extra(extra: &[u8]) -> String {
    if let Some(id) = xkr_types::payment_id(extra) {
        return hex::encode(id.0);
    }
    if xkr_types::parse_extra(extra).is_ok() {
        return String::new();
    }
    for (i, b) in extra.iter().enumerate() {
        if *b != 0x02 {
            continue;
        }
        if extra.len() - i - 1 < 32 + 1 + 1 {
            return String::new();
        }
        if extra[i + 2] == 0x00 {
            return hex::encode(&extra[i + 3..i + 35]);
        }
    }
    String::new()
}

// `/getwalletsyncdata` answers are written straight into bytes with these types instead of
// being built as a `serde_json::Value` first: on a small node, building and dropping that tree
// took more time than reading the blocks. Fields are listed in alphabetical order, the order a
// `Value` map writes them in, so the bytes are the same as before (clients do not depend on it).

/// A hash, key or view tag (at most 32 bytes) as a lowercase hex string.
struct Hex<const N: usize>([u8; N]);

impl<const N: usize> Serialize for Hex<N> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut buf = [0u8; 64];
        let out = &mut buf[..N * 2];
        hex::encode_to_slice(self.0, out).map_err(serde::ser::Error::custom)?;
        s.serialize_str(std::str::from_utf8(out).map_err(serde::ser::Error::custom)?)
    }
}

/// One block of the answer.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncBlock<'a> {
    block_hash: Hex<32>,
    block_height: u64,
    block_timestamp: u64,
    #[serde(rename = "coinbaseTX")]
    coinbase_tx: SyncCoinbase<'a>,
    transactions: Vec<SyncTransaction<'a>>,
}

/// The miner transaction of a block.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncCoinbase<'a> {
    hash: Hex<32>,
    outputs: SyncOutputs<'a>,
    tx_public_key: Hex<32>,
    unlock_time: u64,
}

/// Any other transaction of a block.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncTransaction<'a> {
    hash: Hex<32>,
    inputs: SyncInputs<'a>,
    outputs: SyncOutputs<'a>,
    #[serde(rename = "paymentID")]
    payment_id: String,
    tx_public_key: Hex<32>,
    unlock_time: u64,
}

/// `[{ "amount", "k_image", "key_offsets" }]` of the key inputs (a coinbase input is left out).
struct SyncInputs<'a>(&'a [TxInput]);

impl Serialize for SyncInputs<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Input<'a> {
            amount: u64,
            k_image: Hex<32>,
            key_offsets: &'a [u32],
        }
        s.collect_seq(self.0.iter().filter_map(|i| match i {
            TxInput::Key {
                amount,
                output_indexes,
                key_image,
            } => Some(Input {
                amount: *amount,
                k_image: Hex(key_image.0),
                key_offsets: output_indexes,
            }),
            TxInput::Coinbase { .. } => None,
        }))
    }
}

/// `[{ "amount", "key" }]` as C++; a version-2 tagged output (fork 14, `docs/tx-v2.md` §9)
/// adds `"view_tag"` (two lowercase hex digits), so version-1 responses are unchanged and old
/// wallets that ignore unknown fields keep working (they just scan without the fast path).
struct SyncOutputs<'a>(&'a [TxOutput]);

impl Serialize for SyncOutputs<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Output {
            amount: u64,
            key: Hex<32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            view_tag: Option<Hex<1>>,
        }
        s.collect_seq(self.0.iter().map(|o| Output {
            amount: o.amount,
            key: Hex(o.key().0),
            view_tag: o.view_tag().map(|t| Hex([t])),
        }))
    }
}

/// `Core::getWalletSyncData`: the whole answer, `{"items":[...],"status":"OK"}`. `None` =
/// "Failed to perform query" (none of the checkpoint hashes is on the main chain).
pub fn wallet_sync_data(
    chain: &Chain,
    checkpoints: &[Hash],
    start_height: u64,
    start_timestamp: u64,
    block_count: u64,
) -> Result<Option<Vec<u8>>, ApiError> {
    const EMPTY: &[u8] = br#"{"items":[],"status":"OK"}"#;
    let reader = chain.reader()?;
    let current = top_index(&reader)?;
    let count = match block_count.min(WALLET_SYNC_MAX_BLOCKS) {
        0 => WALLET_SYNC_DEFAULT_BLOCKS,
        n => n,
    };

    // C++ getBlockHeightForTimestamp works on timestamps rounded down to midnight.
    let timestamp_height = if start_timestamp == 0 {
        0
    } else {
        match reader.height_by_timestamp(start_timestamp - start_timestamp % 86_400)? {
            Some(h) => h,
            // Not synced that far yet: nothing to return.
            None => return Ok(Some(EMPTY.to_vec())),
        }
    };
    let first_height = if start_height == 0 {
        timestamp_height
    } else {
        start_height
    };

    let mut last_known = 0;
    if !checkpoints.is_empty() {
        let mut found = None;
        for h in checkpoints {
            if let Some(height) = reader.height_of(h)? {
                found = Some(height);
                break;
            }
        }
        match found {
            Some(h) => last_known = h,
            None => return Ok(None),
        }
    }
    let start = (if last_known == 0 { 0 } else { last_known + 1 }).max(first_height);
    if current < start {
        return Ok(Some(EMPTY.to_vec()));
    }
    let end = count.min(current - start + 1) + start;

    let mut out = Vec::with_capacity(64 * 1024);
    out.extend_from_slice(br#"{"items":["#);
    for height in start..end {
        if out.len() >= WALLET_SYNC_MAX_BYTES {
            break;
        }
        let info = reader
            .block_info(height)?
            .ok_or_else(|| ApiError::Internal(format!("no block at {height}")))?;
        let blob = chain
            .with_compressor(|c| reader.block_blob(height, c))??
            .ok_or_else(|| ApiError::Internal(format!("no block blob at {height}")))?;
        let block = decode_block(&blob)?;
        let mut prefixes = Vec::with_capacity(block.tx_hashes.len());
        for i in 0..block.tx_hashes.len() {
            let index = u32::try_from(i + 1)
                .map_err(|_| ApiError::Internal("too many transactions".into()))?;
            let prefix = chain
                .with_compressor(|c| reader.tx_prefix_at(height, index, c))??
                .ok_or_else(|| {
                    ApiError::Internal(format!("no transaction {index} in block {height}"))
                })?;
            prefixes.push(decode_transaction_prefix(&prefix)?);
        }
        let miner = &block.miner_tx.prefix;
        let item = SyncBlock {
            block_hash: Hex(info.hash),
            block_height: height,
            block_timestamp: block.header.timestamp,
            coinbase_tx: SyncCoinbase {
                hash: Hex(transaction_hash(&block.miner_tx)?.0),
                outputs: SyncOutputs(&miner.outputs),
                tx_public_key: Hex(pub_key_from_extra(&miner.extra)),
                unlock_time: miner.unlock_time,
            },
            transactions: block
                .tx_hashes
                .iter()
                .zip(&prefixes)
                .map(|(hash, p)| SyncTransaction {
                    hash: Hex(hash.0),
                    inputs: SyncInputs(&p.inputs),
                    outputs: SyncOutputs(&p.outputs),
                    payment_id: payment_id_from_extra(&p.extra),
                    tx_public_key: Hex(pub_key_from_extra(&p.extra)),
                    unlock_time: p.unlock_time,
                })
                .collect(),
        };
        if height > start {
            out.push(b',');
        }
        serde_json::to_writer(&mut out, &item).map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    out.extend_from_slice(br#"],"status":"OK"}"#);
    Ok(Some(out))
}

/// Heights read from storage at once by [`global_indexes_for_range`].
const INDEX_RANGE_CHUNK: u64 = 500;

/// `Core::getGlobalIndexesForRange(start, end)` (end exclusive): the whole answer,
/// `{"indexes":[...],"status":"OK"}`, with every transaction of the blocks and its global
/// output indexes as the C++ map serialization `[{ "key": hash, "value": [indexes] }]`, written
/// straight into bytes like the `/getwalletsyncdata` answer.
///
/// Memory: storage rows are read [`INDEX_RANGE_CHUNK`] heights at a time and only the block being
/// answered is kept decoded (rows come in height order), instead of every block of the range (up to
/// 10 000 decoded blocks before). One read snapshot serves the whole range, so the answer is the
/// same.
pub fn global_indexes_for_range(chain: &Chain, start: u64, end: u64) -> Result<Vec<u8>, ApiError> {
    /// One entry of the answer.
    #[derive(Serialize)]
    struct Entry<'a> {
        key: Hex<32>,
        value: &'a [u32],
    }
    let reader = chain.reader()?;
    let mut out = Vec::with_capacity(16 * 1024);
    out.extend_from_slice(br#"{"indexes":["#);
    let mut first = true;
    let mut from = start;
    while from < end {
        let to = from.saturating_add(INDEX_RANGE_CHUNK).min(end);
        let rows = chain.with_compressor(|c| reader.global_indexes_for_range(from, to, c))??;
        if rows.is_empty() {
            // Above the top block: nothing further either.
            break;
        }
        let mut current: Option<(u64, Block)> = None;
        for ((height, tx_index), indexes) in rows {
            if current.as_ref().is_none_or(|(h, _)| *h != height) {
                let blob = chain
                    .with_compressor(|c| reader.block_blob(height, c))??
                    .ok_or_else(|| ApiError::Internal(format!("no block blob at {height}")))?;
                current = Some((height, decode_block(&blob)?));
            }
            let Some((_, block)) = current.as_ref() else {
                continue;
            };
            let hash = if tx_index == 0 {
                transaction_hash(&block.miner_tx)?
            } else {
                match block.tx_hashes.get(tx_index as usize - 1) {
                    Some(h) => *h,
                    None => continue,
                }
            };
            if !first {
                out.push(b',');
            }
            first = false;
            let entry = Entry {
                key: Hex(hash.0),
                value: &indexes,
            };
            serde_json::to_writer(&mut out, &entry)
                .map_err(|e| ApiError::Internal(e.to_string()))?;
        }
        from = to;
    }
    out.extend_from_slice(br#"],"status":"OK"}"#);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tagged_outputs_carry_their_view_tag() {
        use xkr_types::{PublicKey, TransactionPrefix, TxOutputTarget};
        let key = PublicKey([9u8; 32]);
        let prefix = TransactionPrefix {
            version: 2,
            outputs: vec![
                TxOutput {
                    amount: 5,
                    target: TxOutputTarget::TaggedKey {
                        key,
                        view_tag: 0x0a,
                    },
                },
                TxOutput {
                    amount: 6,
                    target: TxOutputTarget::Key(key),
                },
            ],
            ..TransactionPrefix::default()
        };
        let out = serde_json::to_value(SyncOutputs(&prefix.outputs)).expect("outputs");
        assert_eq!(out[0]["view_tag"], "0a");
        assert_eq!(out[0]["key"], key.to_string());
        assert_eq!(out[0]["amount"], 5);
        assert!(out[1].get("view_tag").is_none());
        let t = crate::explorer::target_json(&prefix.outputs[0].target);
        assert_eq!(t["type"], "03");
        assert_eq!(t["data"]["view_tag"], "0a");
        assert_eq!(
            crate::explorer::target_json(&prefix.outputs[1].target)["type"],
            "02"
        );
    }

    #[test]
    fn extra_scanners_match_cpp() {
        let mut extra = vec![0x01];
        extra.extend_from_slice(&[7u8; 32]);
        extra.extend_from_slice(&[0x02, 33, 0x00]);
        extra.extend_from_slice(&[0xab; 32]);
        assert_eq!(pub_key_from_extra(&extra), [7u8; 32]);
        assert_eq!(payment_id_from_extra(&extra), "ab".repeat(32));
        assert_eq!(pub_key_from_extra(&[0x01, 1, 2]), [0u8; 32]);
        assert_eq!(payment_id_from_extra(&[0x02, 1, 0x00]), "");
        // the payment id nonce first (`WalletBackend`), with 0x01 bytes in the payment id
        let mut nonce_first = vec![0x02, 33, 0x00];
        nonce_first.extend_from_slice(&[0x01; 32]);
        nonce_first.push(0x01);
        nonce_first.extend_from_slice(&[7u8; 32]);
        assert_eq!(pub_key_from_extra(&nonce_first), [7u8; 32]);
        assert_eq!(payment_id_from_extra(&nonce_first), "01".repeat(32));
        // a key with 0x02 0x?? 0x00 inside and no payment id
        let mut key = [9u8; 32];
        key[3..6].copy_from_slice(&[0x02, 0x21, 0x00]);
        let mut no_id = vec![0x01];
        no_id.extend_from_slice(&key);
        no_id.extend_from_slice(&[0u8; 8]);
        assert_eq!(pub_key_from_extra(&no_id), key);
        assert_eq!(payment_id_from_extra(&no_id), "");
    }
}
