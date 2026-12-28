# Recording-account credential bridge for danmaku — implementation design

Status (2026-12-28): design task `task-12`; **Phase 0 + Phase 1 implemented**
on branch `feat/danmaku-auth-bridge` (task-17). See "Implementation record" at
the end for the verified biliup 1.5.1 layout, what shipped, and what remains
unverified. The upload default `Settings.biliup_account` and biliup's active
account are never reused silently.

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

## Implementation record (2026-12-28, task-17)

**Spike evidence (biliup-cli 1.5.1, no real login, throwaway
`BILIUP_CONFIG_DIR`).** The binary is the Rust `biliup-cli` rewrite. Its
embedded guide states `<config_dir>` resolves to `$BILIUP_CONFIG_DIR` if set,
otherwise `dirs::config_dir()/biliup`, and managed accounts live at
`<config_dir>/accounts/<name>.json`. `schema auth import` states it "Copies
validated credential file into `<config_dir>/accounts/<name>.json` (0600)".
Running `biliup --json auth import <fake-cookies.json> --name test` with a
throwaway config dir and fake values (no network validation) produced:

* `<config_dir>/accounts/test.json` (0600 is Unix-only; on Windows the file
  was a normal file inheriting the directory's user-profile ACL) containing
  `cookie_info.cookies: [{name, value}]` with `SESSDATA`, `bili_jct`,
  `DedeUserID`, `DedeUserID__ckMd5`, `sid`; `token_info` with plaintext
  `access_token`/`refresh_token`/`mid`/`expires_in`; `sso: []`; `platform`.
* `<config_dir>/accounts.json`: `{active, accounts: {<name>: {name, uid,
  expires_at, created_at, updated_at}}}`. The active account was set by import
  and is deliberately never read by the bridge.
* `auth list`/`auth status --offline`/`auth export-meta` returned only redacted
  metadata (`credential_file: "<config_dir>/accounts/test.json"`, cookie
  names, UID, expiry, status). `auth import` failed fast offline with clear
  shape errors until `token_info` was present.

**Shipped (Phase 0 + Phase 1).**

* `DanmakuAuthMode {Anonymous, Authenticated, Degraded}` replaces session
  `auth: String`; old `"anonymous"` JSON loads as `Anonymous`; additive
  `auth_account_id` / `auth_account_label` / `auth_degraded_reason` are omitted
  when absent. `Degraded` is sticky per session; the first degrade reason wins.
* `Settings.recorder_danmaku_account_id` (`""` = anonymous default, validated
  to ≤128 chars/no control chars). It references the application `Account.id`
  and is never derived from `biliup_account` or biliup's active account.
* `recording_credentials.rs`: `RecordingCredentialProvider` trait and
  `BiliupAccountFileProvider` (read-only; `$BILIUP_CONFIG_DIR` → OS config dir
  + `biliup`; only `accounts/<backend_key>.json`; account-name validation plus
  Windows device-name rejection; symlink/reparse-point and non-regular-file
  rejection; 1 MiB cap enforced on metadata, handle and bounded read; only
  `SESSDATA` + positive `DedeUserID` + optional `buvid3` copied; `token_info`,
  `bili_jct`, access/refresh tokens never used; UID must equal `Account.uid`;
  fixed path-free, cookie-free errors; no cache/log/persist).
* Session-start lease: `recording_begin_ffmpeg_attempt` resolves the selector
  and reads the file once on the worker before the recording-store lock and
  only when capture is enabled. The non-secret snapshot is written on the new
  `DanmakuSession` row; the cookie-bearing lease moves into
  `LiveSessionConfig::with_credentials` only for a usable account, with
  `anonymous_fallback` forced on. Unavailable/invalid/deleted/unusable
  selection → anonymous transport + persisted `Degraded` with
  `credential_unavailable`; never another account. Crate status is mirrored
  into the row (Degraded never overwritten by anonymous; crate-side degrade
  records `auth_failed`).
* Desktop: Settings → 直播录制 → 弹幕 "弹幕采集账户" picker (匿名（默认） + usable
  accounts label/UID, consent/Cookie-lifetime hints, unusable selection kept
  with a warning, empty-account hint), account cards badge the selected
  danmaku account, account-delete confirmation warns when it is selected (the
  selection is kept; next session degrades), and the live room card shows
  匿名 / 账户「label」 / 已降级为匿名 + reason. Upload account UI/flows
  untouched; `recorder_danmaku` remains the enable switch.
* Not implemented (Phase 2+): per-room selection, per-attempt re-lease,
  live refresh/revocation, biliup export/keyring. Accepted limits unchanged:
  plaintext cookie in same-user memory, reliance on biliup file permissions,
  revoke latency until the next LiveSession, transient token-fetch errors
  degrade the session, coupling to biliup's private layout (re-test on bumps).

**Verified by tests (offline, fixtures only).** Provider parsing/boundary
tests (valid cookie, missing/invalid SESSDATA/DedeUserID, UID mismatch, legacy
`cookies.json` + registry ignored, traversal/device names, oversize, directory
and symlink when creatable, malformed, no secret/path in errors); fake-provider
lease tests (anonymous default never consults provider, unusable/unknown/failed
→ Degraded+anonymous without fallback, explicit usable → credentials);
serialization of `DanmakuSession`, `RecordingStore` and `AppSnapshot` contains
no fixture cookie/token; backend tests with a throwaway `BILIUP_CONFIG_DIR`
prove a selected account's file yields `Authenticated` + row metadata and a
missing file yields `Degraded` (`credential_unavailable`) with no cookie in
settings/store/snapshot; old `"anonymous"` and old settings load defaults;
desktop tests cover setting default/round-trip and compile the picker/delete
warning/live badges against the new enum.

**Not verified.** No real-account login was possible here: no real-network
authenticated danmaku run (non-zero WS uid, authenticated rows, server-side
expiry fallback) and no real biliup login/refresh. Authenticated capture is
wired and unit/integration tested on fixtures, but must still pass the
real-room checklist above before being treated as production-proven. Windows
file permissions are inherited ACLs, not biliup-enforced 0600.
