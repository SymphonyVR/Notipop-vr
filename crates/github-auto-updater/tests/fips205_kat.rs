//! Official NIST ACVP-Server FIPS 205 `SLH-DSA-SHA2-128s` pure external test vectors.
//!
//! Vectors loaded from `tests/vectors/fips205_slh_dsa_sha2_128s_kat.txt` (generated from
//! `https://github.com/usnistgov/ACVP-Server`, `SLH-DSA-sigVer-FIPS205` and
//! `SLH-DSA-sigGen-FIPS205` `tgId=19`, `parameterSet=SLH-DSA-SHA2-128s`,
//! `signatureInterface=external`, `preHash=pure`).

use std::collections::BTreeMap;

use github_auto_updater::slh_dsa::{PK_BYTES, SIG_BYTES, verify_slh_dsa_sha2_128s};

fn decode_hex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0, "hex length must be even");
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let val = |b: u8| match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => panic!("invalid hex byte: {b}"),
    };
    for pair in bytes.as_chunks::<2>().0 {
        out.push((val(pair[0]) << 4) | val(pair[1]));
    }
    out
}

fn load_vectors() -> BTreeMap<String, String> {
    let raw = include_str!("vectors/fips205_slh_dsa_sha2_128s_kat.txt");
    let mut map = BTreeMap::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (k, v) = line.split_once('=').expect("key=value line");
        assert!(
            map.insert(k.to_owned(), v.to_owned()).is_none(),
            "duplicate vector key `{k}`"
        );
    }
    map
}

fn to_pk(hex: &str) -> [u8; PK_BYTES] {
    decode_hex(hex).try_into().expect("32-byte PK")
}

fn to_sig(hex: &str) -> Box<[u8; SIG_BYTES]> {
    decode_hex(hex)
        .into_boxed_slice()
        .try_into()
        .expect("7856-byte SIG")
}

#[test]
fn nist_fips205_sigver_128s_pure_with_context_and_tamper_rejection() {
    let v = load_vectors();

    // Positive: SLH-DSA-sigVer-FIPS205 tgId=19 tcId=258 (testPassed=True)
    assert_eq!(v["pos_ctx.expected"], "True");
    let pk = to_pk(&v["pos_ctx.pk"]);
    let msg = decode_hex(&v["pos_ctx.msg"]);
    let ctx = decode_hex(&v["pos_ctx.ctx"]);
    let sig = to_sig(&v["pos_ctx.sig"]);
    assert!(
        verify_slh_dsa_sha2_128s(&pk, &msg, &ctx, &sig),
        "official NIST FIPS 205 sigVer tcId=258 MUST verify"
    );

    // Tamper checks on pk, msg, ctx, and sig.
    let mut bad_pk = pk;
    bad_pk[0] ^= 0x01;
    assert!(!verify_slh_dsa_sha2_128s(&bad_pk, &msg, &ctx, &sig));

    let mut bad_msg = msg.clone();
    bad_msg[0] ^= 0x01;
    assert!(!verify_slh_dsa_sha2_128s(&pk, &bad_msg, &ctx, &sig));

    let mut bad_ctx = ctx.clone();
    bad_ctx[0] ^= 0x01;
    assert!(!verify_slh_dsa_sha2_128s(&pk, &msg, &bad_ctx, &sig));

    let mut bad_sig = sig.clone();
    bad_sig[SIG_BYTES - 1] ^= 0x01;
    assert!(!verify_slh_dsa_sha2_128s(&pk, &msg, &ctx, &bad_sig));

    // Negative: SLH-DSA-sigVer-FIPS205 tgId=19 tcId=256 (testPassed=False, valid byte lengths)
    assert_eq!(v["neg_ctx.expected"], "False");
    let neg_pk = to_pk(&v["neg_ctx.pk"]);
    let neg_msg = decode_hex(&v["neg_ctx.msg"]);
    let neg_ctx = decode_hex(&v["neg_ctx.ctx"]);
    let neg_sig = to_sig(&v["neg_ctx.sig"]);
    assert!(
        !verify_slh_dsa_sha2_128s(&neg_pk, &neg_msg, &neg_ctx, &neg_sig),
        "official NIST FIPS 205 sigVer tcId=256 MUST fail"
    );
}

#[test]
fn nist_fips205_siggen_128s_pure_empty_context_and_tamper_rejection() {
    let v = load_vectors();

    // Positive: SLH-DSA-sigGen-FIPS205 tgId=19 tcId=159 (empty context, matches runtime usage)
    assert_eq!(v["pos_empty_ctx.expected"], "True");
    let pk = to_pk(&v["pos_empty_ctx.pk"]);
    let msg = decode_hex(&v["pos_empty_ctx.msg"]);
    let ctx = decode_hex(&v["pos_empty_ctx.ctx"]);
    let sig = to_sig(&v["pos_empty_ctx.sig"]);
    assert!(ctx.is_empty());
    assert!(
        verify_slh_dsa_sha2_128s(&pk, &msg, &ctx, &sig),
        "official NIST FIPS 205 sigGen tcId=159 MUST verify"
    );

    // Non-empty context mismatch must fail.
    assert!(!verify_slh_dsa_sha2_128s(&pk, &msg, b"x", &sig));

    let mut bad_msg = msg.clone();
    let mid = bad_msg.len() / 2;
    bad_msg[mid] ^= 0x80;
    assert!(!verify_slh_dsa_sha2_128s(&pk, &bad_msg, &ctx, &sig));

    let mut bad_sig = sig.clone();
    bad_sig[0] ^= 0x01;
    assert!(!verify_slh_dsa_sha2_128s(&pk, &msg, &ctx, &bad_sig));
}
