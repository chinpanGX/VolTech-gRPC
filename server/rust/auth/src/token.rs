use sha2::{Digest, Sha256};

/// アクセストークンにする、256 ビットのランダムな値の 16 進文字列を作る。
pub(crate) fn generate() -> String {
    let bytes: [u8; 32] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// アクセストークンのSHA-256のハッシュを16進数の文字列で返す
pub(crate) fn hash(token: &str) -> String {
    let bytes = Sha256::digest(token);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
