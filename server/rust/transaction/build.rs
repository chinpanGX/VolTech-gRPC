fn main() {
    // sqlx::migrate! は新しく足した SQL のファイルに気づかないので、ここで再ビルドさせる
    println!("cargo:rerun-if-changed=migrations");
}
