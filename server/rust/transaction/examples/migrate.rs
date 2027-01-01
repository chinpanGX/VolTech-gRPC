//! 基盤のマイグレーションを、開発用の DB に適用する。
//! 履歴のテーブルをクレートごとに分けているので、`sqlx migrate run` ではなく各クレートの `migrate` を呼ぶ。

use sqlx::MySqlPool;

const DEFAULT_DATABASE_URL: &str = "mysql://app:app@127.0.0.1:13306/app";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let database_url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| DEFAULT_DATABASE_URL.to_owned());
    let pool = MySqlPool::connect(&database_url).await?;
    voltech_grpc_auth::migrate(&pool).await?;
    voltech_grpc_transaction::migrate(&pool).await?;
    Ok(())
}
