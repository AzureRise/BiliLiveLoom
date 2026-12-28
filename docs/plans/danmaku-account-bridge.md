# Recording-account credential bridge for danmaku — implementation design

Status (2026-12-28): design task `task-12`, read-only; **not implemented**.
Decision R8 keeps danmaku anonymous-only until this lease bridge is wired. The
upload default `Settings.biliup_account` and biliup's active account must never
be reused silently.

## Recommendation

* Do **not** add a new account kind or provider. Reuse the existing biliup-backed
  `Account` records and add an **explicit, opt-in selection** for danmaku.
* biliup 1.5.1 has no supported raw-secret export. The only small bridge is the
  core reading a named managed-account credential file read-only into memory.
  That couples to biliup's private on-disk layout and needs a spike. If the lead
  rejects the coupling (or the spike shows the file is encrypted/unparseable),
  keep authenticated danmaku deferred (R8) and land only the safe groundwork
  plus the crate auth-stage fix.
* Phase 1 lease = **one in-memory credential snapshot per LiveSession** (frozen
  like R11), not per connection attempt. Per-attempt refresh/revocation needs a
  later crate API.

## Current state (evidence)

* Accounts are metadata only: `Account { id, provider, backend_key, uid, ... }`
  in `crates/bililiveloom-core/src/models.rs`; `AccountStore` in
  `accounts.json`; `accounts.rs` never reads/stores secrets; UI says so
  (`apps/desktop/src/pages/accounts.rs`). biliup CLI owns cookies; the app keeps
  none. `Settings.biliup_account` is only the legacy upload default.
* Crate support exists and is unwired: `DanmakuCredentials::from_cookie`
  (SESSDATA + positive DedeUserID, optional buvid3; redacted Debug, no serde),
  `LiveSessionConfig.credentials`/`anonymous_fallback`, per-attempt token fetch
  with Cookie only on `getDanmuInfo`, `LiveAuthMode`; core starts sessions with
  `LiveSessionConfig::new(runtime.options)` (`danmaku_binding.rs`).
  `DanmakuSession.auth` is currently the string `"anonymous"`.
* Auth crate limitation (independent review H1): a credentials-token WS server
  that closes before sending an auth reply (~40 ms EOF) is classified as
  `UpstreamClosed`, not `AuthRejected`, so the one-time anonymous degradation
  never triggers. This must be fixed before any credentialed path is enabled.

## Selection and boundary

* Add `Settings.recorder_danmaku_account_id: String` (`""` = anonymous,
  default), next to `recorder_danmaku_*`. Later per-room override in
  `RoomOverrides`: `danmaku_account: Option<DanmakuAccountChoice>` with
  `Anonymous` / `Account { id }`; `None` inherits global.
* Resolution: explicit id → Account (provider Biliup, usable) → `backend_key` →
  credential provider. Missing/unusable at session start → capture still runs
  anonymously and is visibly marked degraded; never pick another account.
  Never add/adjust `biliup_account`, never read biliup's active account.
* Credentials needed: one cookie string from the account file's cookie list
  (skip OAuth refresh tokens; require `SESSDATA`, positive `DedeUserID`; keep
  `buvid3` if present). The file's UID must equal `Account.uid`; reject
  otherwise. The crate strips refresh tokens.

## Provider boundary

Minimal trait in a new `crates/bililiveloom-core/src/recording_credentials.rs`
(or similar), with no caching/logging/network:

```rust
pub(crate) trait RecordingCredentialProvider: Send + Sync {
    fn load(&self, backend_key: &str) -> Result<DanmakuCredentials, CredentialError>;
}
pub(crate) struct BiliupAccountFileProvider { accounts_dir: PathBuf }
```

* Config dir resolution: optional `Settings.biliup_config_dir` →
  `BILIUP_CONFIG_DIR` → OS config dir + `biliup`. Managed accounts live in
  `<config_dir>/accounts/<name>.json` (0600, unencrypted, biliup 1.5.1 likely);
  verify exact location/shape in the spike. Use only `backend_key` (validated by
  `biliup::validate_account_name`) to build the file name; never follow a
  `credential_file` from JSON. Reject symlinks, oversized (> ~1 MiB), malformed
  files; fixed error variants without paths/cookies.
* The legacy `<config_dir>/cookies.json` and the default account are never
  consulted. Do not call `biliup auth refresh` from the danmaku path (mutates
  external credentials / races uploads); biliup owns refresh.
* Spike before adoption: throwaway `BILIUP_CONFIG_DIR`, login a test account,
  inspect layout/permissions/JSON; verify OS default config dir resolution and
  `auth list --json` redaction. If unreadable/encrypted/format drift → defer.

## Lease, snapshot, lifecycle (phase 1)

* Acquire at LiveSession start and freeze for the session. In
  `recording_begin_ffmpeg_attempt` next to `capture_options_for_room`: resolve
  the selector and load credentials **before** taking store/settings locks and
  outside UI/snapshot paths. Build credential snapshot → `start_session` →
  `LiveSessionConfig::with_credentials` only when the transport is built; core
  never uses `with_identity`/pre-fetched tokens.
* Ownership: crate `DanmakuLiveSession` owns the cookie for the session; value
  is dropped when stop/join drops the runtime. No app-wide cache, no disk copy,
  nothing while idle.
* Mid-session changes apply next session (R11). Deleting/changing the account
  does not tear down or re-key the current session in phase 1; a server-side
  rejection on reconnect degrades once. "Stop recording" is the immediate
  revocation lever. Phase 2 adds per-attempt re-acquire.
* Expiry surfaces as token-fetch failure or auth rejection → one anonymous
  fallback (always enabled, not configurable); core marks Degraded. If
  credentials could not be loaded at start, start anonymous and mark Degraded
  with `credential_unavailable`, without asking the crate to connect
  authenticated. Degraded persists for the session.

## Crate fix for credentialed paths (review H1)

* Carry the failure stage out of `authenticate` in
  `crates/bililiveloom-danmaku/src/live_session.rs`: failures **after the auth
  packet was sent and before any auth reply** (WS close/EOF, auth timeout,
  malformed reply, protocol error in that wait) become an auth-unconfirmed
  result, distinct from ordinary post-connect drops.
* Treat an attempt as an account-auth failure when credentials were used and the
  reason is either `AuthRejected` or auth-unconfirmed. With
  `anonymous_fallback` and `auth_mode == Authenticated`, set `Degraded` and retry
  once anonymously without consuming the retry budget. Do not degrade on
  `UpstreamClosed` after a successful auth reply, and do not degrade
  caller-supplied identities. `anonymous_fallback = false` keeps normal retry
  behavior.
* Tests: mock WS close/EOF before AUTH_REPLY with credentials → Degraded,
  attempts == 2 with max_retries(0), second token fetch has no Cookie; negative
  tests for post-auth close, anonymous close, and fallback disabled; keep
  existing AuthRejected tests.

## Persisted vs in-memory

| Data | Where |
|---|---|
| `DanmakuSession.auth: DanmakuAuthMode` (`Anonymous` default / `Authenticated` / `Degraded`) | Persist; replace the `String`; old `"anonymous"` deserializes into the enum |
| `auth_account_id`, `auth_account_label` (display snapshot at start) | Persist, serde defaults, additive; absent for anonymous |
| `auth_degraded_reason` | Persist on first degrade, never cleared; safe error text or fixed `credential_unavailable` |
| Cookie/SESSDATA/buvid3/tokens/refresh tokens | **Never** serialized/logged/evented; only in crate memory |

Mapping: mirror `LiveSessionStatus.auth_mode` into the session row on transport
updates and persist on change; a core-side Degraded due to load failure must not
be overwritten by a crate Anonymous status. `last_error` only carries
crate-generated safe reasons.

## Product / UI

* Global Settings "弹幕" card: account select `匿名（默认）` + usable accounts
  (label + UID; ignore `active`/`biliup_account`). Selecting is the opt-in.
  Hint: uses the selected biliup account's login cookie to fetch danmaku tokens;
  cookie is read into memory only, not stored in recording data; expiry/deletion/
  auth failure degrades the current session to anonymous; unrelated to upload
  account. Empty list → hint to log in on the account page. Keep the selection
  and show a warning if it becomes unusable; never auto-switch. Keep
  `recorder_danmaku` as the enable switch.
* Per-room (phase 2): tri-state inherit / anonymous / account next to
  `danmaku_enabled`; no per-room content flags (R12).
* Accounts page: no login-flow change; delete confirmation warns if the account
  is used for danmaku; never display cookies.
* Where `DanmakuSession` rows are shown, display 匿名 / 账户「label」 / 已降级为匿名
  and the degraded reason.

## Security / privacy / gates

No secret in logs, Debug, errors, snapshots, store, events or webhook payloads;
test serialized JSON for fixture secrets. No network on the UI thread: credential
load is a local read at session start (worker); token HTTP stays on the crate
transport worker. No automatic refresh/polling; auth/rate limits unchanged.
Webhook/automation gates untouched (`LoomEvent` unchanged). Accepted limits:
plaintext cookie in same-user process memory (no zeroize/keyring), reliance on
biliup file permissions, revoke latency until next session, transient
token-fetch errors degrading the whole session, biliup format drift. Fail closed
to anonymous.

## Phasing

* **Phase 0 (safe now):** H1 crate fix + tests; `DanmakuAuthMode` + persisted auth
  fields (enum serde compatible); provider trait + `BiliupAccountFileProvider`
  with fixture tests; run the biliup spike. No selector/UI yet; capture remains
  anonymous.
* **Phase 1 (minimal user-facing):** `recorder_danmaku_account_id`, settings
  picker + consent hint, session-start snapshot lease, fail-closed anonymous
  start, persisted status, delete warning. Optional `biliup_config_dir` setting
  only if the spike shows it is needed. No per-room, no refresh/revocation.
* **Phase 2:** per-room `danmaku_account`; per-attempt re-lease (crate
  callback) for refresh/revocation; live degraded status. **Phase 3:** upstream
  biliup export or app-owned login store (keyring only on explicit decision).

## Tests / real-room spike checklist

* Core/provider fixtures (no real network): missing/invalid fields, UID
  mismatch, legacy `cookies.json` ignored, traversal/symlink/oversize rejected,
  error strings without cookie; selection inherit/unknown/unusable; snapshots
  and store contain no fixture secret; old JSON compatibility; room override
  resolution.
* Real-room checklist: disposable `BILIUP_CONFIG_DIR`, login test account, verify
  layout/permissions; select → session shows account auth, non-zero WS uid, rows
  received; corrupt/expire → one anonymous fallback still receives rows + shows
  degraded; delete mid-session → current session ends normally, next anonymous/
  degraded; grep settings/accounts/store for cookie → none; request count ≤ one
  token fetch per attempt, one extra on degrade; re-test after biliup bumps.
