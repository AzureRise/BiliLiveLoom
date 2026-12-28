# Per-room monitor modes and attempt configuration snapshots — design

> **Superseded (2026-12-29, 0.1.0-alpha-1229 rebuild):** the Auto/Manual/Off monitor modes, skip-current-live, stop-monitoring, the room-config mode block and the monitor room were removed per user request. Every added room is now always polled; only a boolean auto-record switch remains (in the card's More menu; stopping a recording also turns auto_record off). This document is kept as the historical design record for that removed feature.

Status (2026-12-29): design task `task-13`; **Phase 1 + Phase 2 implemented**
in commit `9ba8e77` on `feat/monitor-modes` (merged on main); **Phase 3
hardening items shipped** on `feat/monitor-phase3` (see the Implementation
record below). Evidence below is
from main around `4eed736` (session-bound danmaku merged, legacy LiveStore
removal and legacy danmaku removal in progress); line numbers may have shifted
after those merges. Remaining gaps are listed at the end under "Implementation
record".

## Current behavior (summary)

* Pool room: `recording::Room { auto_record, overrides, ... }`
  (`recording/model.rs`), mirrored by `FfmpegManagedRoom` in
  `ffmpeg-rooms.json` (`models.rs`). `EffectiveConfig` (`recording/config.rs`)
  is re-resolved per poll/attempt.
* Every managed room is polled regardless of `auto_record`; auto-start only
  when `auto_record` and (effective monitor window, title keywords, global
  concurrency) allow it. `auto_record=false` skips auto-start and automatic
  fallback/retry but still polls and still does not stop an active recording.
* Manual stop is an in-memory barrier (`ffmpeg_manual_stop`) installed by
  `stop_room_recording`; it blocks auto start, commit, runtime fallback and
  immediate retry, and is cleared on a non-live poll, manual start,
  `auto_record=true` or room removal. Not persisted across restart.
* `LiveRoomInfo` has no live start time; a room already live at startup
  auto-starts on the first tick. "Offline" is only a poll observation; it does
  not end a recording by itself.
* Attempts store requested/actual engine and fallback reason; `FfmpegActive`
  caches output/segment/container/records root; danmaku content options are
  frozen on `DanmakuSession`. But content config is still re-resolved mid-chain
  for fallback, HTTPS→HTTP retry, immediate retry and `save_cover`.

## Decisions

1. **Three-state per-room monitor mode**: `Auto | Manual | Off`. Keep
   `auto_record` as the compatibility projection; add optional
   `monitor_mode: Option<MonitorMode>` and `skip_live: Option<SkipMarker>` to
   both `recording::Room` and `FfmpegManagedRoom` (serde defaults). Effective
   mode: `auto_record ? Auto : (monitor_mode == Off ? Off : Manual)`. Legacy
   rows: `auto_record:true → Auto`, `false → Manual`. No schema bump (additive);
   mirror `auto_record = (mode == Auto)` so older readers degrade gracefully.
2. **Authoritative state = recording store `Room`**; the mirror is written in
   the same mutation but not read back once the store is loaded.
   `recording_adopt_engine_rooms` must merge without clobbering `monitor_mode`/
   `skip_live` on existing rooms. If the store failed to load, fall back to
   legacy `auto_record` + in-memory barrier.
3. **No `RoomOverrides.monitor_mode` and no global default**: mode is explicit
   per-room intent. Changing a global default must not silently re-enable
   recording. The add-room switch still chooses initial Auto/Manual.
4. **"自动录制" switch = Auto ↔ Manual.** `Off` only through "停止监控". Do not
   touch `ExecutionGates` / `queue_paused`.
5. **本场跳过:** persisted skip marker plus transient stop barrier; valid only
   for Auto + live + not recording (cancels an in-flight auto start). Explicit
   manual start clears skip; re-enabling Auto clears skip; restart preserves
   skip. Keyed by Bilibili live start time; unkeyed fallback = until confirmed
   offline. Always-live rooms stay skipped until manual start / Auto toggle /
   a new live identity.
6. **停止监控** = mode `Off`: not polled, no new auto chain (start/retry); an
   active attempt keeps running through normal reap/finalize and keeps its
   one-shot fallback within the same session/snapshot. Explicit manual start is
   still allowed but leaves mode Off. Persists across restart. Distinct from
   Manual (still polled + live-start notifications), 本场跳过 (Auto, only this
   live), 停止录制 (ends attempt + skip), 移除房间 (stops attempt, removes pool
   room, clears state).
7. **Snapshot lifetime = domain LiveSession** (one recording session): resolved
   when a new session starts; stored on every attempt of that session. A
   fallback continuing the same session copies the parent snapshot verbatim;
   any attempt creating a new session (Auto, Manual, immediate Retry,
   HTTPS→HTTP retry with `session_id: None`) resolves fresh. Not used to resume
   after restart; old attempts have `config: None`.
8. **Fallback gating after a chain started:** only trigger=Manual bypass, live
   check, one-shot allowance and the skip/stop barrier matter. The current
   `auto_record`/monitor-window/title-keyword re-checks at fallback are removed
   for already-started chains (they still gate new auto starts). Immediate retry
   is a new auto chain and still requires mode Auto + no skip at that moment.
   Update tests/README accordingly.

## State / API sketch

```rust
// recording/monitor.rs (new, pure)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MonitorMode { #[default] Manual, Auto, Off }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkipMarker {
    pub live_started_at: Option<DateTime<Utc>>, // None = until confirmed offline
    pub skipped_at: DateTime<Utc>,
}
impl SkipMarker {
    // live_status==1 && (same start time, or current unknown, or current start
    // older than skipped_at (API correction) => still applies; a start time
    // after skipped_at means a new broadcast => does not apply.
    pub fn applies(&self, info: &LiveRoomInfo) -> bool;
}
```

Backend API (replaces/adjoins `set_room_auto_record`):

```rust
pub fn set_room_monitor_mode(&self, room_id: u32, mode: MonitorMode) -> Result<(), String>;
pub fn skip_current_live(&self, room_id: u32) -> Result<(), String>;
pub fn clear_skip_current_live(&self, room_id: u32) -> Result<(), String>;
// compat: set_room_auto_record(true) => Auto; false => Manual unless currently Off
```

* `set_room_monitor_mode`: persist store + mirror; Auto clears skip/barrier and
  pre-start allowance; leaving Auto cancels only non-manual in-flight start
  reservations (tag `StartReservation`/`StartGuard` with `manual: bool`); never
  touches `ffmpeg_active`; bump revision.
* `skip_current_live`: require store room, mode Auto, cached live, no active
  runtime (else `Err("正在录制，请使用停止录制")`); cancel in-flight start; marker
  from cached `live_started_at` if known else None; install barrier; persist.
* `clear_skip_current_live`: clear marker + barrier (no start).
* Central helpers update store, mirror and the `ffmpeg_manual_stop` barrier
  together. Barrier remains for commit/finalize classification and records
  `UserStopped`.

**Tick changes:** poll loop skips `mode == Off` rooms (no cache/notifications;
remove from `room_last_poll` so resume polls immediately). After each successful
poll call pure `observe_poll`: on live keep the marker if it applies; a new
`live_started_at` after the skip clears it. Non-live increments an in-memory
`offline_streak`; **confirmed offline at 2 consecutive successful non-live
polls** clears the marker/barrier (poll failures/missing cache do not count;
reset on live). Auto-start requires mode Auto, cached live, no applicable skip,
no barrier, not active/in-flight, then the existing effective window/title/
concurrency checks. Manual rooms are still polled and notified. Off rooms must
not render stale cached live status in the UI.

**Skip survives restart** via persisted `skip_live`: first poll compares the
live start time (same live → still skipped; new live while the app was down →
cleared). Unkeyed markers stay conservative until confirmed offline. Add
`#[serde(default)] pub live_started_at: Option<DateTime<Utc>>` to `LiveRoomInfo`
and parse `live_time` from Bilibili's `room/v1/Room/get_info` (treat
`0000-00-00 00:00:00`/unparsable as None; assume +08:00). Replace the current
"any non-live poll clears the barrier" rule with identity/confirmed-offline so
one transient 0 does not un-skip the same live.

## Configuration snapshot

`AttemptConfigSnapshot` in `recording/config.rs` (or `recording/snapshot.rs`),
plain values with `#[serde(default)]`; `Default` mirrors `Settings::default`.
Do not serialize `Resolved`/sources or `EffectiveConfig` directly (scheduling
fields would mislead).

Fields: `captured_at, engine (preference), records_dir, quality,
stream_format, stream_codec, output_format, segment_mode, segment_minutes,
segment_size_mb, name_rule, save_cover, quality_retry,
record_retry_immediately, only_audio, custom_host, danmaku_enabled`.

* `RecordingAttempt.config: Option<AttemptConfigSnapshot>` (serde default,
  skip-if-none; set at `recording_begin_*`). Old stores deserialize `None`; no
  schema bump; do not validate snapshots (historical evidence, never drives
  resume). Provide a `summary()` helper for UI.
* **Frozen** at `start_room_attempt` from `EffectiveConfig::resolve`: all fields
  above. `records_root`, output path and degraded segment mode remain cached per
  runtime in `FfmpegActive`. Fallback reuses `proc.config`/session snapshot (no
  mid-chain `room_effective_config` for runtime fallback, HTTPS retry resolving
  a fresh snapshot for its new session, `save_cover`, retry decision). The
  Retry attempt itself snapshots fresh current settings.
* **Remain live:** tools paths/embedded asset resolution per spawn, all tool
  settings, per-room `monitor_interval_secs`, `handle_time_*`, `title_keywords`
  (new-start gates only), global/room `max_concurrent`, `wait_ms` pacing, poll
  cadence, fallback allowance trackers, room membership, skip barrier, mode.
  Content changes apply from the next **new recording session**, not the next
  fallback attempt; update README/room hints/`set_room_overrides` comment.
* **Danmaku:** keep existing freeze; `DanmakuSession.options` is the authority;
  snapshot only records `danmaku_enabled`, session link stays via
  `LiveSession.danmaku_session`. Do not duplicate content flags.
* Start flow: `start_engine_attempt`/`start_fallback_attempt`/
  `fetch_choice_for_start`/embedded `RecordingRequest::from_effective` switch
  from `EffectiveConfig` to `&AttemptConfigSnapshot` (+ settings only for
  tools/global). `FfmpegActive` gets `config`; persist the snapshot in the
  same store clone/save/swap as the attempt.

## UI

* `RecorderRoom` gains `monitor_mode` + `skip_current_live` (projection) for
  cards/monitor tab/screenshot fixtures.
* Card badges: recording / live / offline as today; mode badge Auto=自动,
  Manual=手动监控, Off=监控已停; Auto+skip+live → 本场已跳过. Keep the "自动录制"
  switch but tooltip: 开启自动监控；关闭后仍会检查开播状态，可手动录制; it calls
  `set_room_monitor_mode(Auto|Manual)`. Update empty-state hint.
* Menu order: 手动切割 / 房间录制配置 / — / 本场跳过（下播后恢复） (Auto, live,
  not recording, not skipped; no confirm; toast "已跳过本场自动录制；手动开始或
  重新开播后恢复") or 恢复本场自动录制 (when skipped) / 停止监控（不中断录像）
  (mode != Off; description "不再检查开播并停止自动录制；当前录像会继续录到结束";
  no confirm) / 刷新 / 查看历史 / 移除. When Off: 恢复自动监控 + 改为手动监控.
* Stop-recording dialog description: "已写入的录制文件会保留。本次直播结束前不会
  再自动录制；手动开始、重新开播或重新开启自动监控后恢复。" Buttons 继续录制 /
  停止录制; remove-dialog unchanged.
* Monitor tab: 自动监控 / 手动监控 / 监控已停, suffix `· 本场已跳过`; Off rooms show
  未监控; buttons unchanged. Room config sheet has a **监控方式** block
  (Phase 3): it shows the room's authoritative mode, edits a local draft, and
  saves through a separate `set_room_monitor_mode` call only when the draft
  differs from the mode captured at open time (never via `RoomOverrides`).
  The override fields keep their session-scoped snapshot hints. Dashboard may
  show mode label.
* Attempts tab: show config snapshot summary from `attempt.config` (e.g.
  `配置快照：FFmpeg · MKV · 按时间 120 分钟 · 画质 10000 · 仅音频否 · 弹幕否 ·
  保存到 <dir>`; fallback shows inherited snapshot; old attempts show
  `旧记录未保存配置快照`). Formatting in core so the history/UI redesign can reuse
  it. Do not build on `snapshot.live` or standalone danmaku.
* Screenshots: add `RecorderRoom` fields, `LiveRoomInfo.live_started_at`, and
  fixture states (Auto+skip, Off while recording). `06-live-rooms-dark`/
  `07-live-monitor-light` change.

## Tests

* Pure (`monitor.rs`, config/store): legacy Room JSON → Auto/Manual; roundtrip
  with new fields; effective mode; keyed/unkeyed SkipMarker applies/clears;
  transient one-offline-poll then same live → still skipped; two confirmed
  offline polls → cleared; new `live_started_at` after `skipped_at` → cleared;
  older/missing → kept; skip persists across store save/load; `live_time`
  parsing; old attempt without `config` → None; snapshot roundtrip with schema 1.
* Backend: `Off` during active attempt → still active, no new auto start, mode
  persisted, reap finalizes Completed, fallback still allowed on live failure;
  Manual keeps polling/notifications but no auto start; skip cancels a blocked
  auto start and late commit cannot spawn; manual start while skipped clears
  marker; stop_room_recording still stops + sets skip; identity rules; restart
  resumes unskipped Auto rooms and skips Off/skipped; `record_retry_immediately`
  does not spawn after mode switched Manual/Off; snapshot immutability: change
  segment/records dir/save_cover/only_audio/quality mid-attempt then trigger
  embedded→FFmpeg fallback → same `config`, old segment args/output root;
  fallback attempt config == parent; immediate Retry fresh; manual stop still
  blocks fallback; tool path change used by fallback spawn.
* Rewrite tests relying on old fallback gating (`mesio` fallback test, etc.),
  README/doc claims, and `set_room_auto_record` compat tests. Screenshot harness
  compile/run.

## Risks / coordination

* Two persisted copies (store + `ffmpeg-rooms.json`) can diverge on crash; store
  wins once loaded and mirror is for old readers. If unified storage removes
  `ffmpeg-rooms.json`, only the mirror writer is dropped.
* `live_time` may be rewritten by a reconnect/restart (newer than skipped_at)
  and could clear a skip mid-broadcast; the "newer than skipped_at" guard
  mitigates noise. Missing `live_time` falls back to confirmed-offline only.
* Fallback-gate change is intentional: turning auto off no longer stops the
  fallback of an active auto chain (consistent with "停止监控不中断录像"); must
  be documented/tested.
* Snapshots are immutable evidence, never used for resume; malformed hand-edited
  values only affect UI formatting.
* Off stops polling → stale live cache; every UI surface must derive live from
  mode. Immediate Retry/new auto chains require current Auto. Explicit manual
  start while Off is allowed and leaves mode Off.
* History/UI redesign: expose snapshot + mode via `RecorderRoom`/attempt; avoid
  legacy LiveStore or standalone danmaku dependencies.

## Phasing

1. **Phase 1 (minimal useful): Auto/Manual/Off + 本场跳过.** `live_started_at` +
   `live_time` parse; `MonitorMode`/`SkipMarker` + Room/mirror fields + store
   compat/merge; pure state helpers + tests; backend API with store
   authoritative; tick poll/auto-start/clear logic; `RecorderRoom` projection;
   card badges/switch/menu/dialogs/toasts; monitor tab; screenshot fixtures.
   Keep existing fallback/retry behavior in Phase 1 (so "stop monitoring"
   initially stops new chains only; Phase 2 is needed for the full "不中断"
   guarantee).
2. **Phase 2: snapshot.** `AttemptConfigSnapshot` + `RecordingAttempt.config` +
   `from_effective`/`summary`; thread through start/fallback/https-retry/failed
   attempt; `FfmpegActive.config`; replace mid-chain re-resolutions; change
   fallback gating (decision 8) + rewrite tests; attempts-tab snapshot line;
   README/settings/room hints.
3. **Phase 3 (hardening):** merge barrier/skip cleanup if `ffmpeg-rooms.json` is
   removed by unified storage; "监控方式" block in the room config sheet via a
   separate `set_room_monitor_mode` call (not overrides) — **shipped**;
   `Settings.default_room_monitor_mode` at add time — **deliberately not
   added** (decision 3); diagnostics/screenshots — **shipped** (dedicated
   HTTPS→HTTP fresh-snapshot test, regenerated screenshots).

## Implementation record (commit `9ba8e77`)

Shipped Phase 1 + Phase 2: `recording/monitor.rs` (`MonitorMode { Auto, Manual,
Off }`, `SkipMarker`, `observe_poll`, `project_recorder_room`); Room and
`FfmpegManagedRoom` optional `monitor_mode`/`skip_live` (schema stays 2;
`auto_record` is the compatibility projection); `LiveRoomInfo.live_started_at`
from `live_time`; backend `set_room_monitor_mode` / `skip_current_live` /
`clear_skip_current_live`; tick/auto-start/skip/offline logic; Off keeps active
attempts and runtime fallback; fallback no longer re-checks Auto/monitor
window/title gates for an already-started chain; `AttemptConfigSnapshot` on
`RecordingAttempt.config` frozen at each new LiveSession and copied to runtime
fallback attempts; `FfmpegActive.config` drives fallback/HTTPS-retry/save-cover/
retry decisions; tools, scheduling, concurrency, title keywords remain live.
Desktop: card mode badges/switch/menu, monitor tab labels, stop dialog copy,
attempts snapshot summary, screenshot fixtures for Auto+skip and Off-while-
recording. Tests: pure mode/skip/identity/parse/store round-trips, backend
tick/Off/Manual/skip/in-flight cancellation/restart/retry/snapshot immutability
tests, desktop form/projection tests. Full workspace was green on the branch
(core 411, desktop 9+9) before the later size/auth merges.

Phase 3 hardening on `feat/monitor-phase3`: the room config sheet now has a
**监控方式** three-way block (自动监控 / 手动监控 / 停止监控) showing the
authoritative mode from the recorder snapshot (store fallback) and saving a
local draft through the separate `set_room_monitor_mode(room_id, mode)` call
only when it differs from the mode captured when the sheet opened. Overrides
are saved only when changed; a failed overrides save keeps the sheet open with
both drafts, and a failed mode save after a successful overrides save keeps
the sheet open with an error that says the other configuration was saved.
Cancel discards. The add-room switch still chooses the initial Auto/Manual
mode (no global default change). Dedicated backend test
`https_http_retry_snapshots_fresh_settings_and_keeps_parent_snapshot` drives
the tick's HTTPS→HTTP retry start with a TLS-failure log seam: the retry
attempt's `config` has the new `save_cover`/format/segment/quality/records_dir
while the parent attempt keeps its frozen snapshot, and a room switched to
Manual at retry time gets no retry attempt. Screenshot fixtures include the
config-sheet mode draft, and the screenshots in `docs/screenshots` were
regenerated after Phase 2a.

Deliberate non-goals / still open: no `Settings::default_room_monitor_mode`
and no global default mode (decision 3 — a global default change must not
silently re-enable recording; the add-room switch only seeds the initial
Auto/Manual mode); per-room mode is not part of the `RoomOverrides` JSON and
is available only through the explicit Backend API and UI; the history tab
still shows video rows only.
