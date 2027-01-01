use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use sqlx::MySqlPool;
use tokio::sync::Semaphore;
use tonic::{Request, Response, Status};
use tracing::Span;
use ulid::Ulid;

use crate::proto::voltech::v1::device_service_server::{DeviceService, DeviceServiceServer};
use crate::proto::voltech::v1::{
    IssueTokenRequest, IssueTokenResponse, RegisterRequest, RegisterResponse,
};
use crate::token::{self, hash};
use voltech_grpc_error::ResultExt;
use voltech_grpc_log::field;

const DEFAULT_TOKEN_TTL: Duration = Duration::from_secs(60 * 60);
const SECRET_KEY_LEN: RangeInclusive<usize> = 16..=128;
const HASH_PERMIT_TIMEOUT: Duration = Duration::from_secs(3);

/// `DeviceService`(デバイス登録とトークンの発行)の実装。
#[derive(Clone)]
pub struct DeviceServiceImpl {
    pool: MySqlPool,
    token_ttl: Duration,
    hash_limit: Arc<Semaphore>,
}

impl DeviceServiceImpl {
    /// トークンの有効期限を 1 時間にしてサービスを作る。
    pub fn new(pool: MySqlPool) -> Self {
        Self {
            pool,
            token_ttl: DEFAULT_TOKEN_TTL,
            hash_limit: Arc::new(Semaphore::new(
                std::thread::available_parallelism().map_or(1, |n| n.get()),
            )),
        }
    }

    /// 発行するトークンの有効期限を変える。
    pub fn with_token_ttl(mut self, token_ttl: Duration) -> Self {
        self.token_ttl = token_ttl;
        self
    }

    /// tonic のルーターに登録できる形にする。
    pub fn into_server(self) -> DeviceServiceServer<Self> {
        DeviceServiceServer::new(self)
    }

    /// Argon2 の計算の上限を返す。
    pub fn hash_limit(&self) -> Arc<Semaphore> {
        Arc::clone(&self.hash_limit)
    }
}

#[tonic::async_trait]
impl DeviceService for DeviceServiceImpl {
    async fn register(
        &self,
        request: Request<RegisterRequest>,
    ) -> Result<Response<RegisterResponse>, Status> {
        let secret_key = request.into_inner().secret_key;
        validate_secret_key(&secret_key)?;

        let secret_hash = hash_secret(secret_key, Arc::clone(&self.hash_limit)).await?;
        let device_id = Ulid::generate().to_string();
        // ID だけを発行し、プレイヤー(初期データ)はアプリのサインアップで作る
        let player_id = Ulid::generate();
        sqlx::query("INSERT INTO devices (device_id, player_id, secret_hash) VALUES (?, ?, ?)")
            .bind(&device_id)
            .bind(player_id.to_bytes().as_slice())
            .bind(&secret_hash)
            .execute(&self.pool)
            .await
            .or_internal()?;
        Span::current().record(field::PLAYER_ID, player_id.to_string());
        tracing::info!(device_id, "device registered");

        Ok(Response::new(RegisterResponse {
            device_id,
            player_id: player_id.to_string(),
        }))
    }

    async fn issue_token(
        &self,
        request: Request<IssueTokenRequest>,
    ) -> Result<Response<IssueTokenResponse>, Status> {
        let IssueTokenRequest {
            device_id,
            secret_key,
        } = request.into_inner();

        let row: Option<(String, Vec<u8>)> =
            sqlx::query_as("SELECT secret_hash, player_id FROM devices WHERE device_id = ?")
                .bind(&device_id)
                .fetch_optional(&self.pool)
                .await
                .or_internal()?;
        let Some((secret_hash, player_id)) = row else {
            tracing::warn!(
                reason = "unknown_device",
                device_id,
                "access token issue failed"
            );
            return Err(invalid_credentials());
        };
        // 誰のデバイスかは、secret_key を確かめる前からログに付ける(失敗の調査に使うため)
        if let Ok(player_id) = <[u8; 16]>::try_from(player_id) {
            Span::current().record(field::PLAYER_ID, Ulid::from_bytes(player_id).to_string());
        }
        if !verify_secret(secret_key, secret_hash, Arc::clone(&self.hash_limit)).await? {
            tracing::warn!(
                reason = "invalid_secret",
                device_id,
                "access token issue failed"
            );
            return Err(invalid_credentials());
        }

        let access_token = token::generate();
        let expires_at = (SystemTime::now() + self.token_ttl)
            .duration_since(UNIX_EPOCH)
            .or_internal()?
            .as_secs() as i64;
        sqlx::query(
            "INSERT INTO access_tokens (device_id, token, expires_at) \
             VALUES (?, ?, FROM_UNIXTIME(?)) AS new \
             ON DUPLICATE KEY UPDATE token = new.token, expires_at = new.expires_at",
        )
        .bind(&device_id)
        .bind(hash(&access_token))
        .bind(expires_at)
        .execute(&self.pool)
        .await
        .or_internal()?;
        // トークンそのものはログに出さない
        tracing::info!(device_id, "access token issued");

        Ok(Response::new(IssueTokenResponse {
            access_token,
            expires_at: Some(prost_types::Timestamp {
                seconds: expires_at,
                nanos: 0,
            }),
        }))
    }
}

fn validate_secret_key(secret_key: &str) -> Result<(), Status> {
    // ASCII だけにして、文字数とバイト数が食い違わないようにする
    let printable_ascii = secret_key.bytes().all(|b| b.is_ascii_graphic());
    if SECRET_KEY_LEN.contains(&secret_key.len()) && printable_ascii {
        Ok(())
    } else {
        Err(Status::invalid_argument(format!(
            "secret_key must be {}..={} printable ASCII characters (no spaces)",
            SECRET_KEY_LEN.start(),
            SECRET_KEY_LEN.end()
        )))
    }
}

fn invalid_credentials() -> Status {
    Status::unauthenticated("invalid device credentials")
}

async fn run_limited<T, F>(limit: Arc<Semaphore>, wait: Duration, work: F) -> Result<T, Status>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let permit = tokio::time::timeout(wait, limit.acquire_owned())
        .await
        .map_err(|_| Status::resource_exhausted("server is busy"))?
        .or_internal()?;

    let result = tokio::task::spawn_blocking(move || {
        // permit は、計算を 1 つ動かしてよいという許可。変数が破棄されると limit に戻る。
        // 通信が切れても、spawn_blocking で始めた計算は止まらない。
        // そのため、permit をクロージャの中に移し、計算が終わるまで破棄されないようにする。
        // この行を消すと、計算の途中で許可が戻り、limit を超える数の計算が同時に動く
        let _permit = permit;
        work()
    })
    .await
    .or_internal()?;

    Ok(result)
}

/// 平文の `secret` の Argon2 のハッシュを作る。混雑しているときは RESOURCE_EXHAUSTED を返す。
pub async fn hash_secret(secret: String, limit: Arc<Semaphore>) -> Result<String, Status> {
    // Argon2 は意図的に重い計算なので、非同期のワーカーを塞がないように別スレッドで行う
    run_limited(limit, HASH_PERMIT_TIMEOUT, move || {
        Argon2::default()
            .hash_password(secret.as_bytes())
            .map(|hash| hash.to_string())
    })
    .await?
    .or_internal()
}

/// 平文の `secret` が、保存したハッシュと合うかを返す。混雑しているときは RESOURCE_EXHAUSTED を返す。
pub async fn verify_secret(
    secret: String,
    secret_hash: String,
    limit: Arc<Semaphore>,
) -> Result<bool, Status> {
    run_limited(limit, HASH_PERMIT_TIMEOUT, move || {
        let parsed = PasswordHash::new(&secret_hash)?;
        Ok::<_, argon2::password_hash::Error>(
            Argon2::default()
                .verify_password(secret.as_bytes(), &parsed)
                .is_ok(),
        )
    })
    .await?
    .or_internal()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// 許可が空かないまま期限を過ぎると、RESOURCE_EXHAUSTED になる。
    #[tokio::test]
    async fn hash_secret_without_permit_is_resource_exhausted() {
        let limit = Arc::new(Semaphore::new(0));
        let mock_secret_key = "test-secret-key-0001".to_string();
        let error = hash_secret(mock_secret_key, limit).await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::ResourceExhausted)
    }

    /// `hash_limit` で取り出した上限の許可を使い切ると、デバイス登録も RESOURCE_EXHAUSTED になる。
    #[tokio::test]
    async fn register_shares_limit_with_hash_limit() {
        // 計算の前に断られるので、DB にはつながない
        let pool = MySqlPool::connect_lazy("mysql://unused@127.0.0.1/unused").unwrap();
        let service = DeviceServiceImpl::new(pool);
        let limit = service.hash_limit();
        let _permits = limit
            .try_acquire_many(limit.available_permits() as u32)
            .unwrap();

        let error = service
            .register(Request::new(RegisterRequest {
                secret_key: "test-secret-key-0001".to_owned(),
            }))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::ResourceExhausted);
    }

    /// 期限までに許可を取れなかった計算は、1回も動かない。
    #[tokio::test]
    async fn run_limited_does_not_run_work_after_timeout() {
        let limit = Arc::new(Semaphore::new(1));
        let _held = Arc::clone(&limit).try_acquire_owned().unwrap();
        let ran = Arc::new(AtomicBool::new(false));
        let ran_in_work = Arc::clone(&ran);
        run_limited(limit, Duration::from_millis(10), move || {
            ran_in_work.store(true, Ordering::SeqCst)
        })
        .await
        .unwrap_err();
        assert!(!ran.load(Ordering::SeqCst))
    }

    /// 上限が 1 のとき、2 つの計算を同時に渡しても、1 つずつ動く。
    #[tokio::test]
    async fn run_limited_does_not_exceed_limit() {
        let limit = Arc::new(Semaphore::new(1));
        let running = Arc::new(AtomicUsize::new(0));
        let max = Arc::new(AtomicUsize::new(0));
        let max_in_work = Arc::clone(&max);
        let work = move || {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            max_in_work.fetch_max(now, Ordering::SeqCst);
            // 上限が働いていないときに、2 つの計算が重なる時間を作る
            std::thread::sleep(Duration::from_millis(50));
            running.fetch_sub(1, Ordering::SeqCst);
        };
        let wait = Duration::from_secs(3);

        let (first, second) = tokio::join!(
            run_limited(Arc::clone(&limit), wait, work.clone()),
            run_limited(limit, wait, work),
        );

        first.unwrap();
        second.unwrap();
        assert_eq!(max.load(Ordering::SeqCst), 1);
    }

    /// 呼び出しが途中で捨てられても、始まった計算が終わるまで、次の計算は始まらない。
    #[tokio::test]
    async fn run_limited_keeps_permit_after_caller_is_dropped() {
        let limit = Arc::new(Semaphore::new(1));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel::<()>();
        let caller = tokio::spawn(run_limited(
            Arc::clone(&limit),
            Duration::from_secs(3),
            move || {
                started_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
            },
        ));
        started_rx.await.unwrap();

        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());

        let error = run_limited(Arc::clone(&limit), Duration::from_millis(10), || ())
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::ResourceExhausted);

        finish_tx.send(()).unwrap();
        run_limited(limit, Duration::from_secs(3), || ())
            .await
            .unwrap();
    }
}
