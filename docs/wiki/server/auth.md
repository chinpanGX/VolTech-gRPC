---
title: "認証(サーバー)"
status: confirmed
area: server
related: [guide/roles, api/auth, api/device-service, server/logging]
proto: [server/rust/auth/proto/voltech/v1/device.proto]
code: [server/rust/auth]
updated: 2027-01-01
---

# 認証(サーバー)

パッケージの `voltech-grpc-auth` クレート(当面は `server/rust/auth`)が持つ。アプリとのつなぎ目は `PlayerResolver` の trait だけ。クライアントから呼ぶ API の仕様は [API: DeviceService](../api/device-service.md) にある。

- テーブル(`devices`・`access_tokens`)のマイグレーションはクレートに埋め込み(sqlx の `migrate!()`)、アプリは起動時に実行する
- **デバイス登録**: `secret_key` は Argon2 でハッシュ化して保存する(平文は保存しない)
- **Argon2 の上限**: 同時に動く計算の数を、CPU の並列数までにする。認証の前に呼べる重い計算なので、リクエストが集中しても CPU とメモリを使い切らないようにするため。3 秒待っても空かなければ `RESOURCE_EXHAUSTED` を返す
- **トークン**: 256 ビットの乱数。DB には SHA-256 のハッシュだけを、`device_id` と有効期限と一緒に保存する。DB を読まれても、保存した値ではなりすませない。総当たりでは当てられない長さの乱数なので、Argon2 は使わない。有効期限は1時間、1デバイスにつき1つ(発行し直すと上書き)
- **`player_id`**: デバイス登録で ULID を発行し、`devices.player_id`(`BINARY(16)`)に保存する。デバイスとプレイヤーの対応はここだけで持ち、`players` は `device_id` を持たない([基盤とアプリの役割分担](../guide/roles.md))
- **検証**: `AuthLayer` がメタデータ `authorization` を検証する。BAN・アカウント停止もここで判定する
- トークンは有効だがプレイヤーがまだいない状態(サインアップの前)を、`PlayerResolver`([基盤とアプリの役割分担](../guide/roles.md))が扱えるようにする
- **サーバーがプレイヤーを特定する根拠は、トークンだけ**。`device_id`・`player_id` はクライアントから受け取らない(秘密の値ではないので、信じるとなりすましができる)
- **`skip_auth` は v1 では読まず、ルーターで要認証のサービスにだけ `AuthLayer` を付ける**。付け分けのずれは結合テストで確かめる([API を足す](../guide/add-api.md))。ずれても `UNAUTHENTICATED` になってすぐ気づける(冪等性のずれのように、エラーが出ないまま二重実行になることは無い)

## アプリから使う

| 公開しているもの | 内容 |
|---|---|
| `migrate(&pool)` | テーブル(`devices`・`access_tokens`)を作成・更新する。起動時に呼ぶ。履歴は `_auth_migrations` に入る |
| `DeviceServiceImpl::new(pool).into_server()` | `DeviceService` をルーターに登録できる形にする。トークンの有効期限は `with_token_ttl` で変えられる(既定は1時間) |
| `hash_secret`・`verify_secret` | パスワードなど、アプリの秘密の値を Argon2 でハッシュにする・照合する。基盤の計算と合わせて上限を守るため、次の `hash_limit()` で取り出した上限を渡す |
| `DeviceServiceImpl::hash_limit()` | Argon2 の計算の上限を取り出す。`into_server()` の前に呼ぶ |
| `AuthLayer::new(pool, resolver)` | 認証が必要なサービスに付ける Layer |
| `PlayerResolver` | `player_id` からプレイヤーの状態(`NotCreated`・`Active`・`Suspended`)を返す trait。アプリが実装する。`PlayerId` は ULID(`ulid::Ulid`) |
| `AuthContext` | 認証を通ったリクエストの `extensions()` に入る。`device_id`、`player_id`(サインアップの前からある)、`player_created`(サインアップ済みか) |
| `FILE_DESCRIPTOR_SET` | gRPC リフレクションに登録する FileDescriptorSet |

## テーブル

| テーブル | 内容 |
|---|---|
| `devices` | `device_id`、`player_id`、`secret_key` のハッシュ |
| `access_tokens` | デバイスごとに1行。トークンの SHA-256 のハッシュ(16 進の 64 文字)と有効期限 |

## 実装で決めたこと

- `AuthLayer` は `access_tokens` と `devices` を結合して、トークンから `device_id` と `player_id` を1回の問い合わせで引く。期限切れかどうかは条件ではなく値として読み、期限切れと知らないトークンをログで見分ける(どちらも `UNAUTHENTICATED` を返す)
- `AuthLayer` は、受け取ったトークンのハッシュを作ってから検索する
- Argon2 の計算の許可は、別スレッドの計算が終わるまで持ち続ける。クライアントが切断しても始まった計算は止まらず、先に戻すと上限を超えるため
- 前に平文で保存したトークンは、マイグレーション(`20261004000004_delete_plaintext_access_tokens.sql`)で消した。クライアントは `UNAUTHENTICATED` を受けてトークンを取り直す
- 認証した `player_id` は、`AuthLayer` が RPC の span に書く。デバイス登録・トークンの発行・認証の失敗はログに出す。トークンと `secret_key` は出さない(出来事とレベルの一覧は [運用ログ](logging.md))
- `PlayerResolver::resolve` は `player_id` を受け取り、`PlayerStatus`(`NotCreated` / `Active` / `Suspended`)を返す。`Suspended` なら `AuthLayer` が `ACCOUNT_SUSPENDED` で弾く
- `AuthContext` は `player_id` を必ず持ち、サインアップ済みかを `player_created` で持つ。作成済みのプレイヤーが要るハンドラーは、未作成なら `PLAYER_NOT_FOUND` を返す(アプリの `api::context::player_id`)。サインアップだけは、作成済みかを問わずに `player_id` を使う
- 既存のデバイスには `player_id` を決められないので、マイグレーション(`20261004000003_add_player_id_to_devices.sql`)で開発・テストのデータを消してから列を足した。アプリ側も `20261004100005_remove_device_id_from_players.sql` で `players` から `device_id` を外した
