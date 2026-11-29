//! Syntactically valid empty V5 encoding for journal/identity fixtures.
//! This is not a funded or consensus-valid payment.
#[allow(dead_code)]
pub fn raw(expiry: u32) -> Vec<u8> {
    let mut raw = Vec::new();
    for word in [0x80000005u32, 0x26a7270a, 0xc2d6d0b4, 0, expiry] {
        raw.extend(word.to_le_bytes());
    }
    raw.extend([0, 0, 0, 0, 0]);
    raw
}

#[allow(dead_code)]
pub fn txid(expiry: u32) -> String {
    zcash_primitives::transaction::Transaction::read(
        raw(expiry).as_slice(),
        zcash_protocol::consensus::BranchId::Nu5,
    )
    .expect("syntactically valid V5 fixture")
    .txid()
    .to_string()
}

/// Syntactically valid V6 Ironwood transaction encoding for observation fixtures.
/// This is not a funded or consensus-valid payment.
#[allow(dead_code)]
pub fn ironwood_raw(expiry: u32) -> Vec<u8> {
    let sk = orchard::keys::SpendingKey::from_bytes([1u8; 32]).expect("valid test spending key");
    let fvk = orchard::keys::FullViewingKey::from(&sk);
    let rk_bytes: [u8; 32] = fvk.to_bytes()[..32].try_into().unwrap();
    let proof_len = orchard::Proof::expected_proof_size(1);

    let mut raw = Vec::new();
    // V6 overwintered header: version, V6_VERSION_GROUP_ID, BranchId::Nu7, lock_time, expiry.
    for word in [0x8000_0006u32, 0xD884_B698, 0x7719_0ad9, 0, expiry] {
        raw.extend(word.to_le_bytes());
    }
    // Empty transparent (vin=0, vout=0), sapling (spends=0, outputs=0), orchard (actions=0).
    raw.extend([0, 0, 0, 0, 0]);
    // Ironwood bundle: 1 action without auth.
    raw.push(1);
    raw.extend([0u8; 32]); // cv_net (identity)
    raw.extend([0u8; 32]); // nullifier
    raw.extend(rk_bytes); // rk (valid non-identity Pallas point)
    raw.extend([0u8; 32]); // cmx
    raw.extend(rk_bytes); // epk_bytes (valid non-identity Pallas point)
    raw.extend([0u8; 580]); // enc_ciphertext
    raw.extend([0u8; 80]); // out_ciphertext
    // Bundle metadata: flags, value_balance, anchor.
    raw.push(0x03);
    raw.extend(0i64.to_le_bytes());
    raw.extend([0u8; 32]);
    // CompactSize-prefixed canonical-size dummy proof.
    assert!(proof_len >= 253 && proof_len <= u16::MAX as usize);
    raw.push(0xfd);
    raw.extend((proof_len as u16).to_le_bytes());
    raw.resize(raw.len() + proof_len, 0);
    // Spend auth signature (1 action) + binding signature.
    raw.extend([0u8; 64]);
    raw.extend([0u8; 64]);
    raw
}

#[allow(dead_code)]
pub fn ironwood_txid(expiry: u32) -> String {
    let tx = zcash_primitives::transaction::Transaction::read(
        ironwood_raw(expiry).as_slice(),
        zcash_protocol::consensus::BranchId::Nu5,
    )
    .expect("syntactically valid V6 Ironwood fixture");
    assert!(tx.ironwood_bundle().is_some());
    tx.txid().to_string()
}
