use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

// Reference values from Python hashlib and hmac for repeated ASCII 'a'.
const BOUNDARY_VECTORS: &[(usize, &str, &str)] = &[
    (
        0,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        "923598ca6d64af2a5dba79dcd021a8a0fe5c5f557519adaaf0ad532d4506dd30",
    ),
    (
        55,
        "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318",
        "290d2fb7eb5dfb608a006bada9a090a9b6d03702b321a59375214b24e0f8e265",
    ),
    (
        56,
        "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a",
        "cca8b237675f240577a563326cdb3c4dcc8025863d4bde2f80b791ae487157dd",
    ),
    (
        63,
        "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34",
        "d5a2cc4f5249d473b4f091c95456f7a893b3729d206317c398d92c0a50f4de00",
    ),
    (
        64,
        "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb",
        "2213fe4597fb22997da920e89da4e545b17a89b729261d708d75833af149fe53",
    ),
    (
        65,
        "635361c48bb9eab14198e76ea8ab7f1a41685d6ad62aa9146d301d4f17eb0ae0",
        "753d6462cb31d31af5783757c0bdca5aa8bf1cde4a413aebf5814f817e3ed42a",
    ),
    (
        127,
        "c57e9278af78fa3cab38667bef4ce29d783787a2f731d4e12200270f0c32320a",
        "61f97973717feeea385b85fa120dd9a4da8eb9605f05ac7cda95041f1400ecff",
    ),
    (
        128,
        "6836cf13bac400e9105071cd6af47084dfacad4e5e302c94bfed24e013afb73e",
        "27fea4a11fc9c6cc9b8e0c58033fc575f6885b2c3d6569f7d9fb9e3edb1a7766",
    ),
    (
        129,
        "c12cb024a2e5551cca0e08fce8f1c5e314555cc3fef6329ee994a3db752166ae",
        "eda78a19c13e60482ac337dafd3b0a90fcd28cbb716f942cc8887ff8c8707418",
    ),
    (
        1000000,
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0",
        "abce68067d665c96b6f4491fdc3de999dc09731b2d50a1f5e758d9ed583319d6",
    ),
];

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn standard_sha256_and_hmac_vectors() {
    assert_eq!(
        hex(&Sha256::digest(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    // RFC 4231, test case 1.
    let mut mac = Hmac::<Sha256>::new_from_slice(&[0x0b; 20]).unwrap();
    mac.update(b"Hi There");
    let tag = mac.clone().finalize().into_bytes();
    assert_eq!(
        hex(&tag),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert!(mac.clone().verify_slice(&tag).is_ok());
    let mut bad_tag = tag;
    bad_tag[0] ^= 1;
    assert!(mac.verify_slice(&bad_tag).is_err());
}

#[test]
fn sha256_and_hmac_match_reference_across_block_and_padding_boundaries() {
    for &(len, expected_sha, expected_hmac) in BOUNDARY_VECTORS {
        let input = vec![b'a'; len];
        assert_eq!(hex(&Sha256::digest(&input)), expected_sha, "{len}");
        let mut hash = Sha256::new();
        let mut whole_mac = Hmac::<Sha256>::new_from_slice(b"Jefe").unwrap();
        let mut split_mac = whole_mac.clone();
        whole_mac.update(&input);
        for chunk in input.chunks(13) {
            hash.update(chunk);
            split_mac.update(chunk);
        }
        assert_eq!(hex(&hash.finalize()), expected_sha, "{len}");
        let tag = whole_mac.finalize().into_bytes();
        assert_eq!(hex(&tag), expected_hmac, "{len}");
        assert!(split_mac.verify_slice(&tag).is_ok(), "{len}");
    }
}
