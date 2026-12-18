//! bincode 1.3 frames the dock reads from `todock.sock`, for legacy, v0, and
//! v1 `VersionedTransaction`s plus poke `Request`s.

use {
    super::{deserialize_requests, process_tx_to_proto_structure, protos::Opcode, Request},
    prost::Message,
    solana_message::{
        compiled_instruction::CompiledInstruction, v0, v1, MessageHeader, VersionedMessage,
    },
    solana_pubkey::Pubkey,
    solana_signature::Signature,
    solana_transaction::versioned::{
        sanitized::SanitizedVersionedTransaction, VersionedTransaction,
    },
};

const LEGACY_PACKET_DATA_SIZE: usize = 1232;
const V1_MAX_TRANSACTION_SIZE: usize = v1::MAX_TRANSACTION_SIZE;

fn pubkey(byte: u8) -> Pubkey {
    Pubkey::new_from_array([byte; 32])
}

fn signature(byte: u8) -> Signature {
    Signature::from([byte; 64])
}

fn header(signers: u8, readonly_unsigned: u8) -> MessageHeader {
    MessageHeader {
        num_required_signatures: signers,
        num_readonly_signed_accounts: 0,
        num_readonly_unsigned_accounts: readonly_unsigned,
    }
}

fn shield() -> Pubkey {
    super::XAND_SHILED_KEY.parse().expect("shield program id")
}

/// `[signer, writable, shield]`. The shield account is the readonly unsigned tail.
fn account_keys() -> Vec<Pubkey> {
    vec![pubkey(0x11), pubkey(0x22), shield()]
}

fn shield_ix(accounts: Vec<u8>, data: Vec<u8>) -> CompiledInstruction {
    CompiledInstruction {
        program_id_index: 2,
        accounts,
        data,
    }
}

fn tx(message: VersionedMessage, sig: Signature) -> VersionedTransaction {
    VersionedTransaction {
        signatures: vec![sig],
        message,
    }
}

fn legacy_tx(data: Vec<u8>, accounts: Vec<u8>) -> VersionedTransaction {
    tx(
        VersionedMessage::Legacy(solana_message::legacy::Message {
            header: header(1, 1),
            account_keys: account_keys(),
            recent_blockhash: solana_message::Hash::new_from_array([0xA1; 32]),
            instructions: vec![shield_ix(accounts, data)],
        }),
        signature(0x11),
    )
}

fn v0_tx(data: Vec<u8>, accounts: Vec<u8>) -> VersionedTransaction {
    tx(
        VersionedMessage::V0(v0::Message {
            header: header(1, 1),
            account_keys: account_keys(),
            recent_blockhash: solana_message::Hash::new_from_array([0xA0; 32]),
            instructions: vec![shield_ix(accounts, data)],
            address_table_lookups: vec![],
        }),
        signature(0x22),
    )
}

fn v1_tx(data: Vec<u8>, accounts: Vec<u8>, config: v1::TransactionConfig) -> VersionedTransaction {
    tx(
        VersionedMessage::V1(v1::Message::new(
            header(1, 1),
            config,
            solana_message::Hash::new_from_array([0xA2; 32]),
            account_keys(),
            vec![shield_ix(accounts, data)],
        )),
        signature(0x33),
    )
}

fn storage_data(opcode: u8, tail: &[u8]) -> Vec<u8> {
    let mut data = vec![0x00, opcode];
    data.extend_from_slice(tail);
    data
}

fn roundtrip(tx: &VersionedTransaction) -> (Vec<u8>, VersionedTransaction) {
    let bytes = bincode::serialize(tx).expect("bincode serialize VersionedTransaction");
    let decoded: VersionedTransaction =
        bincode::deserialize(&bytes).expect("bincode deserialize VersionedTransaction");
    assert_eq!(&decoded, tx);
    (bytes, decoded)
}

fn assert_extracted(tx: &VersionedTransaction, opcode: Opcode, tail: &[u8], sig_byte: u8) {
    let requests = process_tx_to_proto_structure(tx.clone()).expect("sanitize");
    assert_eq!(requests.len(), 1, "one shield storage instruction");
    let request = &requests[0];
    assert_eq!(request.op, opcode as i32);
    assert_eq!(request.pubkey, pubkey(0x11).to_bytes());
    assert_eq!(request.data, tail);
    assert_eq!(request.signature, signature(sig_byte).to_string());

    let bytes = bincode::serialize(tx).unwrap();
    assert_eq!(deserialize_requests(bytes), requests);

    // Atlas receives a protobuf `Request`, not the bincode frame.
    let mut prost_bytes = Vec::new();
    request.encode(&mut prost_bytes).unwrap();
    let decoded = Request::decode(prost_bytes.as_slice()).unwrap();
    assert_eq!(decoded.op, request.op);
    assert_eq!(decoded.pubkey, request.pubkey);
    assert_eq!(decoded.data, request.data);
    assert_eq!(decoded.signature, request.signature);
    assert_ne!(prost_bytes, bincode::serialize(request).unwrap());
}

/// bincode 1.3 of a prost `Request`: fixed-width i32, then u64-prefixed bytes
/// and string. This is what `xandeum-agave` writes for a poke.
fn manual_bincode_request(request: &Request) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&request.op.to_le_bytes());
    for bytes in [&request.pubkey[..], &request.data[..]] {
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(bytes);
    }
    let signature = request.signature.as_bytes();
    out.extend_from_slice(&(signature.len() as u64).to_le_bytes());
    out.extend_from_slice(signature);
    out
}

#[test]
fn legacy_v0_and_v1_bincode_roundtrip_and_extract_accounts() {
    let tail = [0x07, 0x08];
    let data = storage_data(Opcode::Peek as u8, &tail);
    let accounts = vec![1, 0];
    let cases = [
        (legacy_tx(data.clone(), accounts.clone()), 0x11u8, 1u8),
        (v0_tx(data.clone(), accounts.clone()), 0x22, 0x80),
        (
            v1_tx(
                data.clone(),
                accounts,
                v1::TransactionConfig::empty()
                    .with_priority_fee(1_000)
                    .with_compute_unit_limit(200_000),
            ),
            0x33,
            v1::V1_PREFIX,
        ),
    ];

    for (transaction, sig_byte, message_prefix) in cases {
        let (bytes, decoded) = roundtrip(&transaction);
        assert!(
            bytes.len() <= LEGACY_PACKET_DATA_SIZE,
            "small fixture should fit a legacy packet, got {}",
            bytes.len()
        );
        // Serde/bincode writes the signature short-vec first. One signature is
        // a single length byte, then 64 signature bytes, then the message.
        assert_eq!(bytes[0], 1);
        assert_eq!(&bytes[1..65], &[sig_byte; 64]);
        assert_eq!(bytes[65], message_prefix);
        assert_eq!(decoded.signatures, vec![signature(sig_byte)]);
        assert_eq!(decoded.message.static_account_keys(), account_keys());
        assert!(decoded.message.is_signer(0));
        assert!(!decoded.message.is_signer(1));
        let ix = &decoded.message.instructions()[0];
        assert_eq!(ix.program_id_index, 2);
        assert_eq!(ix.accounts, vec![1, 0]);
        assert_eq!(ix.data, data);

        // Account 1 is listed first but is not a signer. The request pubkey is
        // the first signer in the instruction account list (account 0).
        assert_extracted(&transaction, Opcode::Peek, &tail, sig_byte);
    }
}

#[test]
fn v1_transaction_larger_than_legacy_packet_decodes() {
    let mut tail = vec![0x5A; 3600];
    tail[0] = 0x01;
    tail[3599] = 0x02;
    let data = storage_data(Opcode::Find as u8, &tail);
    let transaction = v1_tx(data, vec![0], v1::TransactionConfig::empty());
    let (bytes, decoded) = roundtrip(&transaction);
    assert!(
        bytes.len() > LEGACY_PACKET_DATA_SIZE,
        "v1 fixture must exceed the legacy 1232-byte packet, got {}",
        bytes.len()
    );
    assert!(
        bytes.len() <= V1_MAX_TRANSACTION_SIZE,
        "v1 fixture must stay within the 4096-byte v1 cap, got {}",
        bytes.len()
    );
    assert_eq!(bytes[0], 1, "signatures come first in the bincode frame");
    assert_ne!(
        bytes[0],
        v1::V1_PREFIX,
        "SIMD-0385 wire bytes start with the v1 prefix; the dock frame does not"
    );
    assert_eq!(
        *bytes.last().unwrap(),
        0x02,
        "frame ends with the instruction payload"
    );
    let ix_data = &decoded.message.instructions()[0].data;
    assert_eq!(ix_data.len(), 2 + 3600);
    assert_eq!(&ix_data[..3], &[0x00, Opcode::Find as u8, 0x01]);
    assert_eq!(*ix_data.last().unwrap(), 0x02);
    assert!(matches!(decoded.message, VersionedMessage::V1(_)));
    assert_extracted(&transaction, Opcode::Find, &tail, 0x33);

    // The raw v1 wire form is not what Agave puts on the socket, and bincode
    // cannot recover a transaction from a buffer that starts with the version
    // prefix instead of the signature short-vec.
    let mut wire_shaped = vec![v1::V1_PREFIX];
    wire_shaped.extend_from_slice(&bytes[65..]);
    wire_shaped.extend_from_slice(&[0x33; 64]);
    assert!(bincode::deserialize::<VersionedTransaction>(&wire_shaped).is_err());
}

#[test]
fn v0_lookup_account_is_not_treated_as_a_signer() {
    let signer = pubkey(0x11);
    let program = shield();
    let transaction = tx(
        VersionedMessage::V0(v0::Message {
            header: header(1, 1),
            account_keys: vec![signer, program],
            recent_blockhash: solana_message::Hash::default(),
            instructions: vec![CompiledInstruction {
                program_id_index: 1,
                // 0 = static signer, 2 = address loaded from the lookup table.
                accounts: vec![2, 0],
                data: storage_data(Opcode::Rm as u8, &[0x44]),
            }],
            address_table_lookups: vec![v0::MessageAddressTableLookup {
                account_key: pubkey(0x55),
                writable_indexes: vec![0],
                readonly_indexes: vec![],
            }],
        }),
        signature(0x44),
    );

    let (bytes, decoded) = roundtrip(&transaction);
    assert!(bytes.len() <= LEGACY_PACKET_DATA_SIZE);
    assert_eq!(decoded.message.static_account_keys().len(), 2);
    assert!(decoded.message.address_table_lookups().unwrap().len() == 1);
    assert!(decoded.message.is_signer(0));
    assert!(!decoded.message.is_signer(2));

    let requests = process_tx_to_proto_structure(decoded).unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].op, Opcode::Rm as i32);
    assert_eq!(requests[0].pubkey, signer.to_bytes());
    assert_eq!(requests[0].data, vec![0x44]);
}

#[test]
fn non_shield_and_unsupported_instructions_produce_no_request() {
    let mut other_program = legacy_tx(storage_data(Opcode::Peek as u8, &[1]), vec![0]);
    if let VersionedMessage::Legacy(message) = &mut other_program.message {
        message.instructions[0].program_id_index = 1;
        message.account_keys[1] = pubkey(0x99);
        message.header.num_readonly_unsigned_accounts = 0;
    }
    assert!(process_tx_to_proto_structure(other_program.clone())
        .unwrap()
        .is_empty());
    assert!(deserialize_requests(bincode::serialize(&other_program).unwrap()).is_empty());

    for transaction in [
        legacy_tx(vec![0x01, Opcode::Peek as u8], vec![0]),
        v0_tx(vec![0x00], vec![0]),
        v1_tx(vec![0x00, 99], vec![0], v1::TransactionConfig::empty()),
        v1_tx(vec![], vec![0], v1::TransactionConfig::empty()),
    ] {
        assert!(
            process_tx_to_proto_structure(transaction)
                .unwrap()
                .is_empty(),
            "non-storage, truncated, unsupported, and empty instructions are skipped"
        );
    }
}

#[test]
fn poke_request_frame_falls_through_after_versioned_transaction() {
    let request = Request {
        op: Opcode::Poke as i32,
        pubkey: pubkey(0x07).to_bytes().to_vec(),
        data: vec![0x11, 0x22, 0x33, 0xAA],
        signature: "poke-sig".to_string(),
    };
    let bytes = bincode::serialize(&request).unwrap();
    assert_eq!(bytes, manual_bincode_request(&request));

    match bincode::deserialize::<VersionedTransaction>(&bytes) {
        Err(_) => {}
        Ok(decoded) => assert!(
            SanitizedVersionedTransaction::try_new(decoded).is_err(),
            "a poke Request must not also be a sanitized transaction; the dock tries that first"
        ),
    }

    assert_eq!(deserialize_requests(bytes), vec![request]);
    assert!(deserialize_requests(vec![0xFF; 8]).is_empty());
}
