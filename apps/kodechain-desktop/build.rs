fn main() {
    println!("cargo:rerun-if-env-changed=KDC_SEED_TRUST_KEY_HEX");
    if std::env::var("PROFILE").as_deref() == Ok("release") {
        let key = std::env::var("KDC_SEED_TRUST_KEY_HEX").unwrap_or_default();
        if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            panic!(
                "release desktop builds require a 32-byte hex KDC_SEED_TRUST_KEY_HEX trust root"
            );
        }
    }
}
