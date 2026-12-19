use crate::config::is_valid_evm_address;

/// `keccak256("DbCodeInEvent(bytes32,bytes32,address,string,string)")`
pub const TOPIC0_DB_CODE_IN_EVENT: &str =
    "0x562a46c89d3b04d2ed4a984a3a74d3dd31a72b64040a493094c087e6c2b051f1";

/// `keccak256("UserInventoryCodeInEvent(address,string,string,string)")`
pub const TOPIC0_USER_INVENTORY_CODE_IN_EVENT: &str =
    "0x305b8d55f0cae6ede9c2e71cc7fb2c9b6d2d9d43765e57c5cd7a7c8aa5e178ac";

/// `userInventoryCodeIn(string,string,string,string,string)` (v0.2.0+)
pub const SEL_USER_INVENTORY_CODE_IN: [u8; 4] = [0x51, 0x9c, 0x11, 0x5a];
/// `userInventoryCodeIn(string,string,string,string)` (v0.1.x legacy)
pub const SEL_USER_INVENTORY_CODE_IN_V1: [u8; 4] = [0x29, 0xd6, 0xff, 0xd4];
/// `sendCode(string[],string,uint8,uint8)`
pub const SEL_SEND_CODE: [u8; 4] = [0x1a, 0xe9, 0x84, 0x42];
/// `dbCodeIn(bytes32,bytes32,string,string,string)` (v0.2.0+)
pub const SEL_DB_CODE_IN: [u8; 4] = [0xfc, 0xee, 0xd9, 0xce];
/// `dbCodeIn(bytes32,bytes32,string,string)` (v0.1.x legacy)
pub const SEL_DB_CODE_IN_V1: [u8; 4] = [0x78, 0x7e, 0xa8, 0xf8];
/// `dbInstructionCodeIn(bytes32,bytes32,string,string,string,string)` (v0.2.0+)
pub const SEL_DB_INSTRUCTION_CODE_IN: [u8; 4] = [0x80, 0x65, 0x83, 0xe1];
/// `dbInstructionCodeIn(bytes32,bytes32,string,string,string)` (v0.1.x legacy)
pub const SEL_DB_INSTRUCTION_CODE_IN_V1: [u8; 4] = [0x50, 0xdc, 0x03, 0xb1];
/// `walletConnectionCodeIn(address,bytes32,bytes32,string,string,string)` (v0.2.0+)
pub const SEL_WALLET_CONNECTION_CODE_IN: [u8; 4] = [0x3e, 0xbc, 0x60, 0x98];
/// `walletConnectionCodeIn(address,bytes32,bytes32,string,string)` (v0.1.x legacy)
pub const SEL_WALLET_CONNECTION_CODE_IN_V1: [u8; 4] = [0x8d, 0xcc, 0xd7, 0x76];
/// `codeIn(string,string,string,string)`
pub const SEL_CODE_IN_4: [u8; 4] = [0xac, 0x64, 0x0a, 0xfb];
/// `codeIn(string,string,string)`
pub const SEL_CODE_IN_3: [u8; 4] = [0x15, 0xd1, 0x16, 0x29];
/// `codeIn(string,string)`
pub const SEL_CODE_IN_2: [u8; 4] = [0x0f, 0x81, 0xfc, 0x35];
/// `userMetadata(address)` view selector
pub const SEL_USER_METADATA: [u8; 4] = [0xd4, 0x61, 0x8a, 0xab];
/// `userTxChainTail(address)` view selector
pub const SEL_USER_TX_CHAIN_TAIL: [u8; 4] = [0xb3, 0xe0, 0x51, 0x50];

const MAX_ABI_ARRAY_ITEMS: usize = 65_536;
const MAX_ABI_BYTES_LEN: usize = 16 * 1024 * 1024;

/// Decoded calldata for IQ CodeIn EVM contract functions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodedEvmCall {
    UserInventoryCodeIn {
        handle: String,
        tail_tx: String,
        type_field: String,
        offset: String,
        before_user_tx: String,
    },
    SendCode {
        codes: Vec<String>,
        before_tx: String,
        method: u8,
        decode_break: u8,
    },
    DbCodeIn {
        db_root_id: [u8; 32],
        table_seed: [u8; 32],
        on_chain_path: String,
        metadata: String,
        before_data_tx: String,
    },
    DbInstructionCodeIn {
        db_root_id: [u8; 32],
        table_seed: [u8; 32],
        target_tx: String,
        on_chain_path: String,
        metadata: String,
        before_data_tx: String,
    },
    WalletConnectionCodeIn {
        other_party: String,
        db_root_id: [u8; 32],
        connection_seed: [u8; 32],
        on_chain_path: String,
        metadata: String,
        before_data_tx: String,
    },
}

/// Returns true when an EVM tx-chain cursor marks end-of-chain (inline or Genesis).
pub fn is_evm_chain_end(cursor: &str) -> bool {
    let trimmed = cursor.trim();
    trimmed.is_empty() || trimmed == "Genesis" || trimmed.eq_ignore_ascii_case("0x")
}

// ---- Pure-Rust Keccak-256 (Ethereum / original Keccak padding 0x01) ----

const KECCAK_RC: [u64; 24] = [
    0x0000_0000_0000_0001,
    0x0000_0000_0000_8082,
    0x8000_0000_0000_808a,
    0x8000_0000_8000_8000,
    0x0000_0000_0000_808b,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8009,
    0x0000_0000_0000_008a,
    0x0000_0000_0000_0088,
    0x0000_0000_8000_8009,
    0x0000_0000_8000_000a,
    0x0000_0000_8000_808b,
    0x8000_0000_0000_008b,
    0x8000_0000_0000_8089,
    0x8000_0000_0000_8003,
    0x8000_0000_0000_8002,
    0x8000_0000_0000_0080,
    0x0000_0000_0000_800a,
    0x8000_0000_8000_000a,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8080,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8008,
];

const KECCAK_RHO: [u32; 24] = [
    1, 3, 6, 10, 15, 21, 28, 36, 45, 55, 2, 14, 27, 41, 56, 8, 25, 43, 62, 18, 39, 61, 20, 44,
];

const KECCAK_PI: [usize; 24] = [
    10, 7, 11, 17, 18, 3, 5, 16, 8, 21, 24, 4, 15, 23, 19, 13, 12, 2, 20, 14, 22, 9, 6, 1,
];

fn keccak_f1600(state: &mut [u64; 25]) {
    for &rc in &KECCAK_RC {
        let mut c = [0u64; 5];
        for x in 0..5 {
            c[x] = state[x] ^ state[x + 5] ^ state[x + 10] ^ state[x + 15] ^ state[x + 20];
        }
        let mut d = [0u64; 5];
        for x in 0..5 {
            d[x] = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
        }
        for y in 0..5 {
            for x in 0..5 {
                state[x + 5 * y] ^= d[x];
            }
        }

        let mut current = state[1];
        for i in 0..24 {
            let target = KECCAK_PI[i];
            let next = state[target];
            state[target] = current.rotate_left(KECCAK_RHO[i]);
            current = next;
        }

        for y in 0..5 {
            let base = 5 * y;
            let row = [
                state[base],
                state[base + 1],
                state[base + 2],
                state[base + 3],
                state[base + 4],
            ];
            for x in 0..5 {
                state[base + x] = row[x] ^ ((!row[(x + 1) % 5]) & row[(x + 2) % 5]);
            }
        }

        state[0] ^= rc;
    }
}

/// Computes Ethereum Keccak-256 (domain separator `0x01`, rate 136 bytes).
pub fn keccak256(input: &[u8]) -> [u8; 32] {
    const RATE: usize = 136;
    let mut state = [0u64; 25];

    let mut chunks = input.chunks_exact(RATE);
    for block in &mut chunks {
        for (i, lane_bytes) in block.chunks_exact(8).enumerate() {
            if let Ok(arr) = <[u8; 8]>::try_from(lane_bytes) {
                state[i] ^= u64::from_le_bytes(arr);
            }
        }
        keccak_f1600(&mut state);
    }

    let rem = chunks.remainder();
    let mut padded = [0u8; RATE];
    padded[..rem.len()].copy_from_slice(rem);
    padded[rem.len()] ^= 0x01;
    padded[RATE - 1] ^= 0x80;

    for (i, lane_bytes) in padded.chunks_exact(8).enumerate() {
        if let Ok(arr) = <[u8; 8]>::try_from(lane_bytes) {
            state[i] ^= u64::from_le_bytes(arr);
        }
    }
    keccak_f1600(&mut state);

    let mut out = [0u8; 32];
    for i in 0..4 {
        let bytes = state[i].to_le_bytes();
        out[i * 8..(i + 1) * 8].copy_from_slice(&bytes);
    }
    out
}

pub fn keccak256_hex(input: &[u8]) -> String {
    format!("0x{}", hex::encode(keccak256(input)))
}

/// Computes `keccak256(utf8(name))`, matching ethers `id(name)` / SDK `toSeed(name)`.
pub fn evm_seed_bytes(name: &str) -> [u8; 32] {
    keccak256(name.as_bytes())
}

pub fn evm_seed_hex(name: &str) -> String {
    keccak256_hex(name.as_bytes())
}

// ---- Low-level ABI reading helpers ----

fn decode_hex_prefixed(hex_str: &str) -> Option<Vec<u8>> {
    let raw = hex_str
        .trim()
        .strip_prefix("0x")
        .or_else(|| hex_str.trim().strip_prefix("0X"))?;
    if !raw.len().is_multiple_of(2) {
        return None;
    }
    hex::decode(raw).ok()
}

fn read_word(body: &[u8], offset: usize) -> Option<&[u8; 32]> {
    let end = offset.checked_add(32)?;
    let slice = body.get(offset..end)?;
    slice.try_into().ok()
}

fn read_u256_usize(body: &[u8], offset: usize) -> Option<usize> {
    let word = read_word(body, offset)?;
    if word[..24].iter().any(|&b| b != 0) {
        return None;
    }
    let tail: [u8; 8] = word[24..32].try_into().ok()?;
    let val = u64::from_be_bytes(tail);
    usize::try_from(val).ok()
}

fn read_u8_word(body: &[u8], head_idx: usize) -> Option<u8> {
    let offset = head_idx.checked_mul(32)?;
    let word = read_word(body, offset)?;
    if word[..31].iter().any(|&b| b != 0) {
        return None;
    }
    Some(word[31])
}

fn read_bytes32_word(body: &[u8], head_idx: usize) -> Option<[u8; 32]> {
    let offset = head_idx.checked_mul(32)?;
    read_word(body, offset).copied()
}

fn read_address_word(body: &[u8], head_idx: usize) -> Option<String> {
    let offset = head_idx.checked_mul(32)?;
    let word = read_word(body, offset)?;
    if word[..12].iter().any(|&b| b != 0) {
        return None;
    }
    Some(format!("0x{}", hex::encode(&word[12..32])))
}

fn read_abi_bytes_at(body: &[u8], base: usize, rel_offset: usize) -> Option<Vec<u8>> {
    let pos = base.checked_add(rel_offset)?;
    let len = read_u256_usize(body, pos)?;
    if len > MAX_ABI_BYTES_LEN {
        return None;
    }
    let start = pos.checked_add(32)?;
    let end = start.checked_add(len)?;
    Some(body.get(start..end)?.to_vec())
}

fn read_abi_string_at(body: &[u8], base: usize, rel_offset: usize) -> Option<String> {
    let raw = read_abi_bytes_at(body, base, rel_offset)?;
    String::from_utf8(raw).ok()
}

fn read_abi_string(body: &[u8], head_idx: usize) -> Option<String> {
    let head_off = head_idx.checked_mul(32)?;
    let rel_offset = read_u256_usize(body, head_off)?;
    read_abi_string_at(body, 0, rel_offset)
}

fn read_abi_string_array(body: &[u8], head_idx: usize) -> Option<Vec<String>> {
    let head_off = head_idx.checked_mul(32)?;
    let arr_off = read_u256_usize(body, head_off)?;
    let count = read_u256_usize(body, arr_off)?;
    if count > MAX_ABI_ARRAY_ITEMS {
        return None;
    }
    let elem_base = arr_off.checked_add(32)?;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let elem_head = elem_base.checked_add(i.checked_mul(32)?)?;
        let elem_rel = read_u256_usize(body, elem_head)?;
        let item = read_abi_string_at(body, elem_base, elem_rel)?;
        out.push(item);
    }
    Some(out)
}

// ---- Calldata decoder ----

/// Decodes raw ABI-encoded calldata bytes for supported IQ CodeIn functions.
pub fn decode_evm_calldata(input: &[u8]) -> Option<DecodedEvmCall> {
    if input.len() < 4 {
        return None;
    }
    let selector: [u8; 4] = input[..4].try_into().ok()?;
    let body = &input[4..];

    match selector {
        SEL_USER_INVENTORY_CODE_IN => {
            let handle = read_abi_string(body, 0)?;
            let tail_tx = read_abi_string(body, 1)?;
            let type_field = read_abi_string(body, 2)?;
            let offset = read_abi_string(body, 3)?;
            let before_user_tx = read_abi_string(body, 4)?;
            Some(DecodedEvmCall::UserInventoryCodeIn {
                handle,
                tail_tx,
                type_field,
                offset,
                before_user_tx,
            })
        }
        SEL_USER_INVENTORY_CODE_IN_V1 | SEL_CODE_IN_4 => {
            let handle = read_abi_string(body, 0)?;
            let tail_tx = read_abi_string(body, 1)?;
            let type_field = read_abi_string(body, 2)?;
            let offset = read_abi_string(body, 3)?;
            Some(DecodedEvmCall::UserInventoryCodeIn {
                handle,
                tail_tx,
                type_field,
                offset,
                before_user_tx: String::new(),
            })
        }
        SEL_CODE_IN_3 => {
            let handle = read_abi_string(body, 0)?;
            let tail_tx = read_abi_string(body, 1)?;
            let type_field = read_abi_string(body, 2)?;
            Some(DecodedEvmCall::UserInventoryCodeIn {
                handle,
                tail_tx,
                type_field,
                offset: "0".to_string(),
                before_user_tx: String::new(),
            })
        }
        SEL_CODE_IN_2 => {
            let handle = read_abi_string(body, 0)?;
            let tail_tx = read_abi_string(body, 1)?;
            Some(DecodedEvmCall::UserInventoryCodeIn {
                handle,
                tail_tx,
                type_field: String::new(),
                offset: "0".to_string(),
                before_user_tx: String::new(),
            })
        }
        SEL_SEND_CODE => {
            let codes = read_abi_string_array(body, 0)?;
            let before_tx = read_abi_string(body, 1)?;
            let method = read_u8_word(body, 2)?;
            let decode_break = read_u8_word(body, 3)?;
            Some(DecodedEvmCall::SendCode {
                codes,
                before_tx,
                method,
                decode_break,
            })
        }
        SEL_DB_CODE_IN => {
            let db_root_id = read_bytes32_word(body, 0)?;
            let table_seed = read_bytes32_word(body, 1)?;
            let on_chain_path = read_abi_string(body, 2)?;
            let metadata = read_abi_string(body, 3)?;
            let before_data_tx = read_abi_string(body, 4)?;
            Some(DecodedEvmCall::DbCodeIn {
                db_root_id,
                table_seed,
                on_chain_path,
                metadata,
                before_data_tx,
            })
        }
        SEL_DB_CODE_IN_V1 => {
            let db_root_id = read_bytes32_word(body, 0)?;
            let table_seed = read_bytes32_word(body, 1)?;
            let on_chain_path = read_abi_string(body, 2)?;
            let metadata = read_abi_string(body, 3)?;
            Some(DecodedEvmCall::DbCodeIn {
                db_root_id,
                table_seed,
                on_chain_path,
                metadata,
                before_data_tx: String::new(),
            })
        }
        SEL_DB_INSTRUCTION_CODE_IN => {
            let db_root_id = read_bytes32_word(body, 0)?;
            let table_seed = read_bytes32_word(body, 1)?;
            let target_tx = read_abi_string(body, 2)?;
            let on_chain_path = read_abi_string(body, 3)?;
            let metadata = read_abi_string(body, 4)?;
            let before_data_tx = read_abi_string(body, 5)?;
            Some(DecodedEvmCall::DbInstructionCodeIn {
                db_root_id,
                table_seed,
                target_tx,
                on_chain_path,
                metadata,
                before_data_tx,
            })
        }
        SEL_DB_INSTRUCTION_CODE_IN_V1 => {
            let db_root_id = read_bytes32_word(body, 0)?;
            let table_seed = read_bytes32_word(body, 1)?;
            let target_tx = read_abi_string(body, 2)?;
            let on_chain_path = read_abi_string(body, 3)?;
            let metadata = read_abi_string(body, 4)?;
            Some(DecodedEvmCall::DbInstructionCodeIn {
                db_root_id,
                table_seed,
                target_tx,
                on_chain_path,
                metadata,
                before_data_tx: String::new(),
            })
        }
        SEL_WALLET_CONNECTION_CODE_IN => {
            let other_party = read_address_word(body, 0)?;
            let db_root_id = read_bytes32_word(body, 1)?;
            let connection_seed = read_bytes32_word(body, 2)?;
            let on_chain_path = read_abi_string(body, 3)?;
            let metadata = read_abi_string(body, 4)?;
            let before_data_tx = read_abi_string(body, 5)?;
            Some(DecodedEvmCall::WalletConnectionCodeIn {
                other_party,
                db_root_id,
                connection_seed,
                on_chain_path,
                metadata,
                before_data_tx,
            })
        }
        SEL_WALLET_CONNECTION_CODE_IN_V1 => {
            let other_party = read_address_word(body, 0)?;
            let db_root_id = read_bytes32_word(body, 1)?;
            let connection_seed = read_bytes32_word(body, 2)?;
            let on_chain_path = read_abi_string(body, 3)?;
            let metadata = read_abi_string(body, 4)?;
            Some(DecodedEvmCall::WalletConnectionCodeIn {
                other_party,
                db_root_id,
                connection_seed,
                on_chain_path,
                metadata,
                before_data_tx: String::new(),
            })
        }
        _ => None,
    }
}

/// Decodes a `0x`-prefixed hex calldata string for supported IQ CodeIn functions.
pub fn decode_evm_calldata_hex(input_hex: &str) -> Option<DecodedEvmCall> {
    let bytes = decode_hex_prefixed(input_hex)?;
    decode_evm_calldata(&bytes)
}

// ---- View-call & log helpers ----

/// Encodes `selector(address)` calldata for `eth_call` (e.g. `userMetadata`, `userTxChainTail`).
pub fn encode_address_call(selector: [u8; 4], address: &str) -> Option<String> {
    if !is_valid_evm_address(address) {
        return None;
    }
    let hex_part = address.strip_prefix("0x")?.to_ascii_lowercase();
    Some(format!("0x{}{:0>64}", hex::encode(selector), hex_part))
}

/// Decodes an ABI-encoded single `bytes` return value from `eth_call`.
pub fn decode_abi_bytes_return(hex_data: &str) -> Option<Vec<u8>> {
    let body = decode_hex_prefixed(hex_data)?;
    if body.is_empty() {
        return Some(Vec::new());
    }
    let rel_offset = read_u256_usize(&body, 0)?;
    read_abi_bytes_at(&body, 0, rel_offset)
}

/// Decodes an ABI-encoded single `string` return value from `eth_call`.
pub fn decode_abi_string_return(hex_data: &str) -> Option<String> {
    let raw = decode_abi_bytes_return(hex_data)?;
    String::from_utf8(raw).ok()
}

/// Extracts a lowercase `0x`-prefixed 20-byte EVM address from a 32-byte indexed log topic.
pub fn parse_address_from_topic(topic: &str) -> Option<String> {
    let bytes = decode_hex_prefixed(topic)?;
    if bytes.len() != 32 {
        return None;
    }
    Some(format!("0x{}", hex::encode(&bytes[12..32])))
}

/// Decodes non-indexed `DbCodeInEvent` data payload: `(string onChainPath, string beforeDataTx)`.
pub fn decode_db_code_in_event_data(data_hex: &str) -> Option<(String, String)> {
    let body = decode_hex_prefixed(data_hex)?;
    let on_chain_path = read_abi_string(&body, 0)?;
    let before_data_tx = read_abi_string(&body, 1)?;
    Some((on_chain_path, before_data_tx))
}

// ---- ABI encoding helpers (used in tests and verification) ----

fn push_u256_usize(out: &mut Vec<u8>, value: usize) {
    let mut word = [0u8; 32];
    let bytes = (value as u64).to_be_bytes();
    word[24..32].copy_from_slice(&bytes);
    out.extend_from_slice(&word);
}

fn push_abi_bytes_body(out: &mut Vec<u8>, bytes: &[u8]) {
    push_u256_usize(out, bytes.len());
    out.extend_from_slice(bytes);
    let rem = bytes.len() % 32;
    if rem != 0 {
        out.extend(std::iter::repeat_n(0u8, 32 - rem));
    }
}

fn encode_string_array_body(items: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    push_u256_usize(&mut out, items.len());
    let head_len = items.len().saturating_mul(32);
    let mut tail = Vec::new();
    for item in items {
        push_u256_usize(&mut out, head_len.saturating_add(tail.len()));
        push_abi_bytes_body(&mut tail, item.as_bytes());
    }
    out.extend_from_slice(&tail);
    out
}

fn encode_abi_tuple(selector: [u8; 4], head_items: &[AbiHeadItem<'_>]) -> String {
    let head_total_bytes = head_items.len().saturating_mul(32);
    let mut head = Vec::with_capacity(head_total_bytes);
    let mut tail = Vec::new();

    for item in head_items {
        match item {
            AbiHeadItem::Bytes32(b) => head.extend_from_slice(b),
            AbiHeadItem::Address(addr) => {
                let mut word = [0u8; 32];
                if let Some(raw) = decode_hex_prefixed(addr)
                    && raw.len() == 20
                {
                    word[12..32].copy_from_slice(&raw);
                }
                head.extend_from_slice(&word);
            }
            AbiHeadItem::U8(v) => {
                let mut word = [0u8; 32];
                word[31] = *v;
                head.extend_from_slice(&word);
            }
            AbiHeadItem::String(s) => {
                push_u256_usize(&mut head, head_total_bytes.saturating_add(tail.len()));
                push_abi_bytes_body(&mut tail, s.as_bytes());
            }
            AbiHeadItem::StringArray(items) => {
                push_u256_usize(&mut head, head_total_bytes.saturating_add(tail.len()));
                tail.extend_from_slice(&encode_string_array_body(items));
            }
        }
    }

    let mut full = Vec::with_capacity(4 + head.len() + tail.len());
    full.extend_from_slice(&selector);
    full.extend_from_slice(&head);
    full.extend_from_slice(&tail);
    format!("0x{}", hex::encode(full))
}

enum AbiHeadItem<'a> {
    Bytes32([u8; 32]),
    Address(&'a str),
    U8(u8),
    String(&'a str),
    StringArray(&'a [&'a str]),
}

pub fn encode_send_code(codes: &[&str], before_tx: &str, method: u8, decode_break: u8) -> String {
    encode_abi_tuple(
        SEL_SEND_CODE,
        &[
            AbiHeadItem::StringArray(codes),
            AbiHeadItem::String(before_tx),
            AbiHeadItem::U8(method),
            AbiHeadItem::U8(decode_break),
        ],
    )
}

pub fn encode_user_inventory_code_in(
    handle: &str,
    tail_tx: &str,
    type_field: &str,
    offset: &str,
    before_user_tx: &str,
) -> String {
    encode_abi_tuple(
        SEL_USER_INVENTORY_CODE_IN,
        &[
            AbiHeadItem::String(handle),
            AbiHeadItem::String(tail_tx),
            AbiHeadItem::String(type_field),
            AbiHeadItem::String(offset),
            AbiHeadItem::String(before_user_tx),
        ],
    )
}

pub fn encode_code_in_3(handle: &str, tail_tx: &str, type_field: &str) -> String {
    encode_abi_tuple(
        SEL_CODE_IN_3,
        &[
            AbiHeadItem::String(handle),
            AbiHeadItem::String(tail_tx),
            AbiHeadItem::String(type_field),
        ],
    )
}

pub fn encode_db_code_in(
    db_root_id: &str,
    table_name: &str,
    on_chain_path: &str,
    metadata: &str,
    before_data_tx: &str,
) -> String {
    encode_abi_tuple(
        SEL_DB_CODE_IN,
        &[
            AbiHeadItem::Bytes32(evm_seed_bytes(db_root_id)),
            AbiHeadItem::Bytes32(evm_seed_bytes(table_name)),
            AbiHeadItem::String(on_chain_path),
            AbiHeadItem::String(metadata),
            AbiHeadItem::String(before_data_tx),
        ],
    )
}

pub fn encode_db_instruction_code_in(
    db_root_id: &str,
    table_name: &str,
    target_tx: &str,
    on_chain_path: &str,
    metadata: &str,
    before_data_tx: &str,
) -> String {
    encode_abi_tuple(
        SEL_DB_INSTRUCTION_CODE_IN,
        &[
            AbiHeadItem::Bytes32(evm_seed_bytes(db_root_id)),
            AbiHeadItem::Bytes32(evm_seed_bytes(table_name)),
            AbiHeadItem::String(target_tx),
            AbiHeadItem::String(on_chain_path),
            AbiHeadItem::String(metadata),
            AbiHeadItem::String(before_data_tx),
        ],
    )
}

pub fn encode_wallet_connection_code_in(
    other_party: &str,
    db_root_id: &str,
    connection_seed: [u8; 32],
    on_chain_path: &str,
    metadata: &str,
    before_data_tx: &str,
) -> String {
    encode_abi_tuple(
        SEL_WALLET_CONNECTION_CODE_IN,
        &[
            AbiHeadItem::Address(other_party),
            AbiHeadItem::Bytes32(evm_seed_bytes(db_root_id)),
            AbiHeadItem::Bytes32(connection_seed),
            AbiHeadItem::String(on_chain_path),
            AbiHeadItem::String(metadata),
            AbiHeadItem::String(before_data_tx),
        ],
    )
}

pub fn encode_abi_bytes_return(bytes: &[u8]) -> String {
    let mut out = Vec::new();
    push_u256_usize(&mut out, 32);
    push_abi_bytes_body(&mut out, bytes);
    format!("0x{}", hex::encode(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keccak256_matches_canonical_ethereum_and_cast_vectors() {
        assert_eq!(
            keccak256_hex(b""),
            "0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
        );
        assert_eq!(
            keccak256_hex(b"abc"),
            "0x4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45"
        );
        assert_eq!(
            evm_seed_hex("iq6900-codein-feed-v1"),
            "0x2f6d7f590eea1a5e642786f6f978b867156dbdf2c9a62a81ed9582bb14a57321"
        );
        assert_eq!(
            evm_seed_hex("global-feed"),
            "0x23b328f09f285d0cd181a4d2fefecd72a9a0f561ac4c00566eda2d0263568739"
        );
        // Exact rate boundary (136 bytes) and multi-block (200 bytes)
        let exact_block = vec![b'a'; 136];
        assert_eq!(
            keccak256_hex(&exact_block),
            "0xa6c4d403279fe3e0af03729caada8374b5ca54d8065329a3ebcaeb4b60aa386e"
        );
        let multi_block = vec![b'b'; 200];
        assert_eq!(
            keccak256_hex(&multi_block),
            "0xdbd0c053f63c64c156e3a86a2f0a64fa9cfaa347e61e7d28f7b591b4a6d5d17d"
        );

        assert_eq!(
            keccak256_hex(b"DbCodeInEvent(bytes32,bytes32,address,string,string)"),
            TOPIC0_DB_CODE_IN_EVENT
        );
        assert_eq!(
            keccak256_hex(b"UserInventoryCodeInEvent(address,string,string,string)"),
            TOPIC0_USER_INVENTORY_CODE_IN_EVENT
        );
        assert_eq!(
            &keccak256(b"userInventoryCodeIn(string,string,string,string,string)")[..4],
            &SEL_USER_INVENTORY_CODE_IN
        );
        assert_eq!(
            &keccak256(b"sendCode(string[],string,uint8,uint8)")[..4],
            &SEL_SEND_CODE
        );
        assert_eq!(
            &keccak256(b"dbCodeIn(bytes32,bytes32,string,string,string)")[..4],
            &SEL_DB_CODE_IN
        );
        assert_eq!(
            &keccak256(b"dbInstructionCodeIn(bytes32,bytes32,string,string,string,string)")[..4],
            &SEL_DB_INSTRUCTION_CODE_IN
        );
        assert_eq!(
            &keccak256(b"walletConnectionCodeIn(address,bytes32,bytes32,string,string,string)")
                [..4],
            &SEL_WALLET_CONNECTION_CODE_IN
        );
        assert_eq!(
            &keccak256(b"userMetadata(address)")[..4],
            &SEL_USER_METADATA
        );
        assert_eq!(
            &keccak256(b"userTxChainTail(address)")[..4],
            &SEL_USER_TX_CHAIN_TAIL
        );
    }

    #[test]
    fn abi_calldata_matches_cast_byte_for_byte_and_roundtrips() {
        let cast_send_code = "0x1ae98442000000000000000000000000000000000000000000000000000000000000008000000000000000000000000000000000000000000000000000000000000001600000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000040000000000000000000000000000000000000000000000000000000000000008000000000000000000000000000000000000000000000000000000000000000076368756e6b2d310000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000076368756e6b2d3200000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000747656e6573697300000000000000000000000000000000000000000000000000";
        assert_eq!(
            encode_send_code(&["chunk-1", "chunk-2"], "Genesis", 0, 0),
            cast_send_code
        );
        assert_eq!(
            decode_evm_calldata_hex(cast_send_code),
            Some(DecodedEvmCall::SendCode {
                codes: vec!["chunk-1".to_string(), "chunk-2".to_string()],
                before_tx: "Genesis".to_string(),
                method: 0,
                decode_break: 0,
            })
        );

        let cast_inv = "0x519c115a00000000000000000000000000000000000000000000000000000000000000a000000000000000000000000000000000000000000000000000000000000000e0000000000000000000000000000000000000000000000000000000000000016000000000000000000000000000000000000000000000000000000000000001a000000000000000000000000000000000000000000000000000000000000001e00000000000000000000000000000000000000000000000000000000000000008746573742e706e6700000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000423078313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131310000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000009696d6167652f706e670000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000130000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";
        let tail_tx = "0x1111111111111111111111111111111111111111111111111111111111111111";
        assert_eq!(
            encode_user_inventory_code_in("test.png", tail_tx, "image/png", "0", ""),
            cast_inv
        );
        assert_eq!(
            decode_evm_calldata_hex(cast_inv),
            Some(DecodedEvmCall::UserInventoryCodeIn {
                handle: "test.png".to_string(),
                tail_tx: tail_tx.to_string(),
                type_field: "image/png".to_string(),
                offset: "0".to_string(),
                before_user_tx: String::new(),
            })
        );

        let cast_db = "0xfceed9ce2f6d7f590eea1a5e642786f6f978b867156dbdf2c9a62a81ed9582bb14a5732123b328f09f285d0cd181a4d2fefecd72a9a0f561ac4c00566eda2d026356873900000000000000000000000000000000000000000000000000000000000000a000000000000000000000000000000000000000000000000000000000000000c000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000001b7b226b696e64223a2274657874222c22626f6479223a226869227d00000000000000000000000000000000000000000000000000000000000000000000000000";
        assert_eq!(
            encode_db_code_in(
                "iq6900-codein-feed-v1",
                "global-feed",
                "",
                "{\"kind\":\"text\",\"body\":\"hi\"}",
                ""
            ),
            cast_db
        );
        assert_eq!(
            decode_evm_calldata_hex(cast_db),
            Some(DecodedEvmCall::DbCodeIn {
                db_root_id: evm_seed_bytes("iq6900-codein-feed-v1"),
                table_seed: evm_seed_bytes("global-feed"),
                on_chain_path: String::new(),
                metadata: "{\"kind\":\"text\",\"body\":\"hi\"}".to_string(),
                before_data_tx: String::new(),
            })
        );

        let instr = encode_db_instruction_code_in(
            "root1",
            "tbl1",
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "{\"total_chunks\":2}",
            "Genesis",
        );
        assert_eq!(
            decode_evm_calldata_hex(&instr),
            Some(DecodedEvmCall::DbInstructionCodeIn {
                db_root_id: evm_seed_bytes("root1"),
                table_seed: evm_seed_bytes("tbl1"),
                target_tx: "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_string(),
                on_chain_path: "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                    .to_string(),
                metadata: "{\"total_chunks\":2}".to_string(),
                before_data_tx: "Genesis".to_string(),
            })
        );

        let conn_seed = evm_seed_bytes("dm-seed");
        let conn = encode_wallet_connection_code_in(
            "0x1234567890abcdef1234567890abcdef12345678",
            "dm-root",
            conn_seed,
            "",
            "{\"msg\":\"hello dm\"}",
            "",
        );
        assert_eq!(
            decode_evm_calldata_hex(&conn),
            Some(DecodedEvmCall::WalletConnectionCodeIn {
                other_party: "0x1234567890abcdef1234567890abcdef12345678".to_string(),
                db_root_id: evm_seed_bytes("dm-root"),
                connection_seed: conn_seed,
                on_chain_path: String::new(),
                metadata: "{\"msg\":\"hello dm\"}".to_string(),
                before_data_tx: String::new(),
            })
        );

        let code_in_3 = encode_code_in_3("inline text", "", "text/plain");
        assert_eq!(
            decode_evm_calldata_hex(&code_in_3),
            Some(DecodedEvmCall::UserInventoryCodeIn {
                handle: "inline text".to_string(),
                tail_tx: String::new(),
                type_field: "text/plain".to_string(),
                offset: "0".to_string(),
                before_user_tx: String::new(),
            })
        );
    }

    #[test]
    fn topic_address_and_return_decoders_work_safely() {
        assert_eq!(
            parse_address_from_topic(
                "0x000000000000000000000000f39fd6e51aad88f6f4ce6ab8827279cfffb92266"
            ),
            Some("0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266".to_string())
        );
        assert_eq!(parse_address_from_topic("0x1234"), None);

        let ret_hex = encode_abi_bytes_return(b"{\"handle\":\"nubs\"}");
        assert_eq!(
            decode_abi_string_return(&ret_hex),
            Some("{\"handle\":\"nubs\"}".to_string())
        );
        assert_eq!(decode_abi_bytes_return("0x"), Some(Vec::new()));
        assert_eq!(decode_evm_calldata_hex("0xdeadbeef"), None);
    }
}
