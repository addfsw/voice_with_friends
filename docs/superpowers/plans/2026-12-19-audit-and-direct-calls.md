# Audit Fixes, Optimizations, and 1-on-1 Direct Calls Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix all confirmed audit bugs, apply high-impact CPU/RAM/battery/size optimizations across all crates and Android, and simplify private chats to 1-on-1 with Telegram-style in-chat audio/video calls inside `#channel-view`.

**Architecture:** We harden and optimize the workspace bottom-up (`proto`/`nat` → `server` → `client` audio/net/video → `app` Rust core & 1-on-1 `channels` → vanilla JS/CSS frontend → Android Kotlin/Gradle). In the UI, `app.js` splits its shared call engine (`call.mode = "room" | "direct"`) from `#room-view` DOM rendering so `channels.js` drives a Telegram-style call stage (full-bleed peer video/avatar + self PiP + collapsed top chat bar) directly inside `#channel-view`, while gaming rooms (`#rooms-panel`/`#room-view`) remain untouched.

**Tech Stack:** Rust 2024 (MSRV 1.91), `quinn`, `tokio`, `ring`, `reqwest`, `opus`, `sonora`, `nnnoiseless`, `openh264`, `jpeg-encoder`, `windows 0.62`, `ndk`, Tauri 2 (`custom-protocol`), vanilla HTML/CSS/JS + WebCodecs (`node:test`), Android Kotlin + CameraX + ZXing + Gradle/R8.

**Spec:** `docs/superpowers/specs/2026-12-19-audit-and-direct-calls-design.md`

## Global Constraints

- User-facing language is natural Russian (`app/ui/`, `CmdResult<T>` in `app/src/`, disconnect reasons in `proto/src/lib.rs`, Android notifications/UI).
- Wire compatibility: keep `PROTOCOL_VERSION = 9` in `proto/src/lib.rs`; keep E2EE envelope `v1.` and `poich-`/`poidev-`/`channels.json` backward-compatible when reading legacy `"group": true` data.
- Real-time audio callbacks (`client/src/audio.rs`, `client/src/aaudio.rs`) MUST stay lock-free and allocation-free.
- Cross-platform gates: `#[cfg(desktop)]`, `#[cfg(windows)]`, `#[cfg(target_os = "android")]`; call `audio_ready()?` before touching audio in `app/src/lib.rs`; wrap all JNI entry points in `app/src/android.rs` with `std::panic::catch_unwind`; build all HTTP clients via `vwf_nat::http_client()` / `vwf_nat::http_client_https_only()`.
- Vanilla HTML/CSS/JS in `app/ui/` with no bundler/framework; IPC structs use `#[serde(rename_all = "camelCase")]`.
- Never read, modify, or commit local secret files (`*.jks`, `*KEYSTORE*`, `*SIGNING_PRIVATE_KEY*`, `*.der`); never rename `.github/workflows/android.yml`; never put `[android]`, `[windows]`, or `[release]` in commit messages.
- Every Rust task must keep `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test` green; every JS task must keep `node --test app/tests/*.test.cjs` green.

## Review Focus

1. **Legacy group-chat upgrade:** Existing `channels.json` and `poich-` / `poidev-` codes containing `"group": true` must load cleanly as 1-on-1 chats without losing keys/history, and `display_name_for_joiner()` must still prefer `inviter`. *(Pinned in Task 1 & Task 7)*
2. **Simultaneous 1-on-1 glare and rapid hangup/re-call:** Both users clicking Call simultaneously in the same chat, or ending a call while `end_channel_call` HTTP publish is slow/failing and immediately starting a new call, must never deadlock on `"Вызов…"`, leak a `HostedServer`, or kill the new call. *(Pinned in Task 7 & Task 9)*
3. **Hostile or corrupted inputs:** Remote peers sending malformed/2×2 video frames, `NaN`/`Inf` audio samples, 1 MiB whitespace chat floods, or alternating `Watch` bursts, and users saving `known_servers.txt` with a Windows Notepad UTF-8 BOM, must never crash, poison DSP, kick a sharer, or silently wipe TOFU pins. *(Pinned in Task 2, Task 3, Task 4 & Task 5)*
4. **Desktop Push-to-Talk override & rollback on direct calls:** When a PC user has `TxMode::PushToTalk`, entering a 1-on-1 call must temporarily activate `TxMode::Voice`, and ending or failing the call must always restore `TxMode::PushToTalk`. *(Pinned in Task 6 & Task 7)*
5. **Transient keyframe loss and hidden windows:** A >4 s gap without keyframes on a camera stream must recover instead of setting permanent `tile.failed = true`, and hidden windows must stop pushing video frames into Tauri IPC queues without dropping visible `screen-*` windows or outgoing desktop cameras. *(Pinned in Task 6 & Task 8)*

---

### Task 1: Workspace Build, `proto` Framing, and `nat` Hardening & Optimization

**Files:**
- Modify: `Cargo.toml:25-26,46-50`
- Modify: `app/Cargo.toml:6-8,15-18`
- Modify: `proto/src/lib.rs:169-174,317-327`
- Modify: `nat/src/lib.rs:46-61`
- Modify: `nat/src/mailbox.rs:215-296`
- Modify: `nat/src/channel.rs:62-235,313-475,490-560`
- Modify: `nat/src/rendezvous.rs:35-36,95-118,395-475,588-660`

**Interfaces:**
- Consumes: existing workspace crates (`ring`, `reqwest`, `tokio`, `postcard`).
- Produces:
  - `vwf_nat::http_client() -> anyhow::Result<reqwest::Client>` (cached in `OnceLock`)
  - `vwf_nat::http_client_https_only() -> anyhow::Result<reqwest::Client>` (cached in `OnceLock`, rejects `https -> http` redirects)
  - `vwf_nat::channel::ChannelCipher` (`new(&ChannelSecret)`, `topic(&self) -> &str`, `seal(&self, &ChannelEnvelope) -> anyhow::Result<String>`, `open(&self, &str) -> anyhow::Result<ChannelEnvelope>`)
  - `vwf_nat::rendezvous::HostRendezvous::subscribe_changes(&self) -> tokio::sync::watch::Receiver<()>` (clone of internal `changed` watch channel)

- [ ] **Step 1: Write failing tests in `nat/src/channel.rs`, `nat/src/mailbox.rs`, and `nat/src/rendezvous.rs`**

Add unit tests covering:
1. `nat/src/channel.rs::tests::pack_sync_batches_respects_wire_limit_at_boundary`: packs messages whose JSON sizes sit right near 2819 bytes and asserts every returned envelope passes `secret.seal(&env).unwrap().len() <= MAX_WIRE_BYTES`.
2. `nat/src/channel.rs::tests::extract_token_skips_earlier_false_prefix`: decodes `"Старый префикс poich- (или poich-bad), реальный: " + invite.encode()` and asserts decoded `secret` matches.
3. `nat/src/channel.rs::tests::subscribe_channel_stops_promptly_on_receiver_drop`: drops `out` receiver returned by `subscribe_channel(&Mailbox::memory(), &secret)` without sending any message and asserts the underlying memory subscription closes within 200 ms.
4. `nat/src/channel.rs::tests::legacy_group_invite_uses_inviter_name_for_1on1`: decodes a JSON invite containing `"group": true, "inviter": "Иван", "name": "Семья"` and asserts `display_name_for_joiner() == "Иван"` and re-encoded JSON omits `"group": true`.
5. `nat/src/mailbox.rs::tests::ntfy_200_eof_applies_backoff`: spins up a local TCP listener returning `HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n` immediately, subscribes for 400 ms, and asserts at most 2 HTTP requests were received (not a spin-loop).
6. `nat/src/rendezvous.rs::tests::host_status_watch_notifies_without_polling` and `find_host_falls_back_to_upnp_when_stun_fails` (testing the fallback helper cleanly without real internet).

- [ ] **Step 2: Run `cargo test -p vwf-nat` to confirm the new tests fail**

Run: `cargo test -p vwf-nat`
Expected: FAIL on the new tests.

- [ ] **Step 3: Implement Cargo/proto/nat fixes and optimizations**

1. `Cargo.toml`: remove line 26 (`nnoiseless = ...`); add `lto = "thin"` and `codegen-units = 1` under `[profile.release]`.
2. `app/Cargo.toml`: change `rust-version = "1.90"` to `rust-version.workspace = true`; change `crate-type = ["staticlib", "cdylib", "rlib"]` to `crate-type = ["cdylib", "rlib"]`.
3. `proto/src/lib.rs`: rewrite `write_msg` to serialize into a single `Vec<u8>` starting with 4 zero bytes (`postcard::to_extend`), patch the LE `u32` length prefix, and perform one `w.write_all(&buf).await`; rewrite `encode_announcement` to use `postcard::to_extend(announcement, DISCOVERY_REPLY_MAGIC.to_vec())`.
4. `nat/src/lib.rs`: cache the built `reqwest::Client` in `OnceLock` inside `http_client()` and add `pub fn http_client_https_only() -> anyhow::Result<reqwest::Client>` using `reqwest::redirect::Policy::custom` that errors if `attempt.url().scheme() != "https"`.
5. `nat/src/mailbox.rs`: in `ntfy_subscription`, track `let mut healthy = false; let connected_at = Instant::now();`, only reset `backoff = Duration::from_secs(1)` once an `"open"` or `"message"` event arrives and `connected_at.elapsed() >= Duration::from_secs(5)` (or set `healthy = true` on `"open"`/`"message"` and reset backoff only if `healthy && connected_at.elapsed() >= Duration::from_secs(5)`), and sleep `backoff` (selecting on `tx.closed()`) after breaking from the chunk loop while doubling `backoff` up to 30 s when `!healthy || connected_at.elapsed() < Duration::from_secs(5)`.
6. `nat/src/channel.rs`:
   - Add `ChannelCipher` caching derived `topic: String` and `aead::LessSafeKey`; use `seal_in_place_separate_tag` into a single pre-sized buffer (`12 + plaintext.len() + 16`) with zero `split_off` copies; route `ChannelSecret::seal`/`open`, `publish_envelope`, `recent_envelopes`, and `subscribe_channel` through `ChannelCipher`.
   - In `subscribe_channel`, select on `() = tx.closed() => break` alongside `rx.recv()`.
   - Rewrite `pack_sync_batches` to measure exact JSON byte length with a `CountingWriter` (`impl std::io::Write`) against worst-case 16-digit `id = (1u64 << 53) - 1` and threshold `2819` bytes in `O(n)` with zero crypto/base64, constructing each emitted batch once.
   - Update `extract_token` to yield all `match_indices(prefix)` candidates and make `ChannelInvite::decode` / `DeviceSyncInvite::decode` try each candidate in order.
   - Mark `group` on `ChannelInvite` and `SyncedChannel` with `#[serde(default, skip_serializing_if = "std::ops::Not::not")]`, always set `group: false` on new invites, and make `display_name_for_joiner()` always prefer non-empty `self.inviter`.
7. `nat/src/rendezvous.rs`:
   - In `discover()`, run `stun::servers()` concurrently via `FuturesUnordered` with a 1.5 s timeout on `resolve_v4`, returning as soon as 2 distinct servers succeed.
   - In `host_loop()`, publish `Signal::Host` without blocking `active` removal / `answered` recording on the 4 s `punch` task, and lower `ANSWERED_TTL` to `Duration::from_secs(2)` so 3 s guest retries are honored.
   - In `find_host()`, fall back to reachable UPnP `mapped` when `discover(socket)` returns `Err`, and pass `our_public` to `host_candidates(...)`.
   - Add `pub fn subscribe_changes(&self) -> tokio::sync::watch::Receiver<()>` on `HostRendezvous` (storing a `watch::Receiver<()>` cloned from `updates` so callers can `changed().await` and read `self.status()` without polling).

- [ ] **Step 4: Run tests and lints**

Run: `cargo test -p vwf-proto -p vwf-nat; cargo clippy -p vwf-proto -p vwf-nat --all-targets -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```powershell
git add Cargo.toml app/Cargo.toml proto/src/lib.rs nat/src/
git commit -m "fix(nat,proto): harden signaling, eliminate O(k^2) sealing and leaks, tune release profile"
```

---

### Task 2: `server` Hardening, DoS Fixes, and SFU Video/Voice Optimizations

**Files:**
- Modify: `server/src/lib.rs:27,181-186,289-435,528-595,638-715,789-885,908-1140,1185-1325`
- Modify: `client/tests/server_roundtrip.rs`

**Interfaces:**
- Consumes: `vwf_proto::read_msg_limited`, `vwf_proto::MAX_AVATAR_BYTES`, `vwf_proto::MAX_VIDEO_FRAME`.
- Produces: wire-compatible `vwf_server::Server` with bounded handshakes, rate-limited `Watch`/`WatchCamera`, zero-copy chunked `VideoPacket`, and byte-bounded video queues.

- [ ] **Step 1: Write failing tests in `server/src/lib.rs` and `client/tests/server_roundtrip.rs`**

Add tests:
1. `server/src/lib.rs::tests::watch_spam_is_rate_limited_and_keeps_sharer_connected`: verifies bursting >300 alternating `Watch` / `WatchCamera` messages from a guest does not disconnect the sharer.
2. `server/src/lib.rs::tests::failed_camera_layer_upgrade_keeps_current_layer_flowing`: sets a viewer on `current = Some(0), wanted = 2, cap = 2`, fills `camera_video`, calls `forward_camera` with a layer-2 keyframe, and asserts `sub.waiting_keyframe` remains `false` (layer 0 keeps streaming).
3. `server/src/lib.rs::tests::one_layer_camera_does_not_request_spurious_keyframes`: verifies a 1-layer camera with `wanted = 2` does not bump `cap` or emit `CameraKeyframeNeeded`.
4. `server/src/lib.rs::tests::recently_left_tracks_name_and_ip_separately`: two peers named `"Аноним"` from `10.0.0.1` and `10.0.0.2` leave; kicking or re-leaving one does not evict the other.
5. `client/tests/server_roundtrip.rs::oversized_client_msg_is_rejected_and_self_watch_still_works`: verifies a >100 KiB `ClientMsg::Chat` is dropped/rejected while a sharer watching their own screen still receives their own frame.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p vwf-server; cargo test -p vwf-client --test server_roundtrip`
Expected: FAIL on the new tests.

- [ ] **Step 3: Implement `server/src/lib.rs` fixes and optimizations**

1. Unify protocol-mismatch and rejection paths on `reject()`, wrapping `write_msg` + `send.finish()` + `conn.closed()` in one `tokio::time::timeout(Duration::from_secs(2), ...)` with explicit `conn.close(1u32.into(), reason.as_bytes())` on timeout/error, and wrap the full pre-join handshake before `drop(permit)` in an outer 12 s timeout.
2. Add `ClientMsg::Watch { .. } | ClientMsg::WatchCamera { .. }` to per-peer rate limiting in `Room::handle_command` (plus a general command burst limit covering `Chat` including whitespace-only bursts, `RequestKeyframe`, `RequestCameraKeyframe`, and invalid duplicate `Hello`/`Auth`).
3. Replace `vwf_proto::read_msg` on line 1286 with `vwf_proto::read_msg_limited(&mut recv, MAX_CLIENT_MSG)` where `MAX_CLIENT_MSG = vwf_proto::MAX_AVATAR_BYTES + 1024`. Check `CHAT_BURST` before `sanitize_chat` and remove `warn!` inside `room.lock()`.
4. Keep self-watch allowed in `Room::watch` (preserves "Посмотреть, что видят остальные"), enforce `MAX_CAMERA_FRAME = 1024 * 1024` for `VideoKind::Camera`, and bound per-peer screen/camera queues by total queued bytes (`MAX_PEER_VIDEO_BYTES = 16 * 1024 * 1024`) via an `Arc<AtomicUsize>` byte tracker (incremented on `try_send`, decremented on dequeue/drop).
5. Define `#[derive(Clone)] struct VideoPacket { prefix: Bytes, chunks: Arc<[Bytes]>, total_bytes: usize }` so `read_video_packet` keeps Quinn `Bytes` chunks without double-allocating/copying and `send_video` calls `stream.write_all_chunks(&mut bufs).await`.
6. In `receive_video`, move `stream.read_exact(&mut head)` off the `accept_uni()` loop (bounded by `MAX_IN_FLIGHT`), and read the full `VideoPacket` *before* awaiting `preceding` so streams download concurrently while preserving forwarding order.
7. In `forward_camera`: hoist `let now = Instant::now();`, guard cap raise with `sub.cap < sub.wanted.min(layers.saturating_sub(1))`, and set `sub.waiting_keyframe = true` only `if sub.current == Some(layer)`.
8. Key `recently_left` by `(String, IpAddr)`; in `Room::join`, compute `peers`/`avatars` excluding `active` and validate `fits_control_message(&welcome)` and `control.capacity()` *before* closing/removing `old`.
9. Hoist `let mut targets = Vec::new();` outside the voice datagram loop and skip `encode_server_voice` if `targets.is_empty()`; change `Peer.control` to `mpsc::Sender<Arc<ServerMsg>>` so broadcasts/avatars share one `Arc`.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test -p vwf-server; cargo test -p vwf-client --test server_roundtrip; cargo clippy -p vwf-server --all-targets -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```powershell
git add server/src/lib.rs client/tests/server_roundtrip.rs
git commit -m "fix(server): bound handshakes/queues, rate-limit Watch, zero-copy chunked video"
```

---

### Task 3: `client` Audio RT Pipeline, DSP, Jitter Buffer, and Android AAudio

**Files:**
- Modify: `client/Cargo.toml:13-68`
- Modify: `app/Cargo.toml:22-26`
- Modify: `client/src/audio.rs:1-490`
- Modify: `client/src/aaudio.rs:100-304`
- Modify: `client/src/resample.rs:1-95`
- Modify: `client/src/pipeline.rs:180-220,335-350,425-465,500-570,600-645,695-930`
- Modify: `client/src/jitter.rs:60-250`
- Modify: `client/src/cues.rs:45-87`
- Modify: `client/src/mic_test.rs:100-200`
- Modify: `client/src/call.rs:100-145,270-295,405-445,500-575`

**Interfaces:**
- Consumes: `vwf_proto::FRAME_SAMPLES`, `bytes::Bytes`, `ringbuf`.
- Produces:
  - `vwf_client::audio::AudioStreamConfig { channels: u16, sample_rate: u32 }` (removes `cpal` on Android)
  - `vwf_client::call::AudioSettings` gains `pub deafened: bool` (default `false`)
  - `vwf_client::pipeline::Mixer::push_packet(&self, id: PeerId, seq: u32, opus: Bytes)` (zero-copy `Bytes`)
  - `vwf-client` Cargo feature `cli` (default enabled; `[[bin]] poigrulkiny-cli` sets `required-features = ["cli"]`; `app/Cargo.toml` sets `vwf-client = { workspace = true, default-features = false }`)

- [ ] **Step 1: Write failing unit tests in `client/src/{pipeline,jitter,resample,aaudio_state}.rs`**

Add tests:
1. `pipeline::tests::non_finite_capture_sample_does_not_poison_dsp`: feeds a frame containing `f32::NAN` and `f32::INFINITY` through `NoiseSuppressor` / `EchoCanceller` (on desktop) / `level_db` / `Agc` and asserts subsequent speech frames remain finite with normal level.
2. `pipeline::tests::short_opus_frame_does_not_bleed_previous_speaker`: mixes speaker A (full 20 ms tone) followed by speaker B sending a valid 10 ms (480-sample) Opus packet and asserts speaker B's tail `[480..960]` is silence, not speaker A's tone.
3. `pipeline::tests::echo_ref_receives_clamped_audio`: mixes two peers at high volume (`> 1.0` sum) and asserts samples pushed to `echo_ref` are all within `[-1.0, 1.0]`.
4. `resample::tests::zero_rate_does_not_hang_and_downsampling_attenuates_high_freq`: verifies `Resampler::new(0, 48000)` and `Resampler::new(48000, 0)` return immediately, and downsampling a 12 kHz sine from 48 kHz to 8 kHz attenuates the aliased energy by at least 15 dB vs raw decimation.
5. `jitter::tests::clock_drift_after_silence_does_not_inflate_delay`: pushes 50 packets, simulates 20 minutes of silence + 250 ms clock drift, pushes 20 packets, and asserts `delay_ms()` stays well below 100 ms (not pinned to 300 ms).
6. `aaudio_state::tests::failures_do_not_exhaust_reopen_while_stream_missing` (or test the retry policy helper): verifies 25 consecutive failures keep returning `Retry` with capped backoff instead of parking forever.

- [ ] **Step 2: Run `cargo test -p vwf-client --lib` to verify failures**

Run: `cargo test -p vwf-client --lib`
Expected: FAIL on the new tests.

- [ ] **Step 3: Implement audio, DSP, jitter, and Cargo fixes/optimizations**

1. `client/Cargo.toml` & `app/Cargo.toml`: make `clap` and `tracing-subscriber` optional behind `[features] default = ["cli"]; cli = ["dep:clap", "dep:tracing-subscriber"]`, add `required-features = ["cli"]` to `[[bin]] poigrulkiny-cli`; move `cpal.workspace = true` under `[target.'cfg(not(target_os = "android"))'.dependencies]`; define lightweight `AudioStreamConfig` in `client/src/audio.rs`; set `vwf-client = { workspace = true, default-features = false }` in `app/Cargo.toml`.
2. `client/src/audio.rs` & `client/src/aaudio.rs`:
   - Replace per-sample `try_push`/`try_pop` loops in RT callbacks and `MixerOutput` with batched `push_slice`/`pop_slice` using stack `[f32; 256]` buffers (and direct `push_slice(data)`/`pop_slice(data)` fast path when `channels == 1 && rate == SAMPLE_RATE`).
   - In `audio.rs` input callbacks, call `wakeup.wake()` only when `producer.occupied_len() >= FRAME_SAMPLES`.
   - In `aaudio.rs`: fast-path `PCM_Float && channels == 1` to avoid `write_bytes(0)` + 64 KB `scratch` copy; in `reopen()`, never set `handled = epoch` while `*slot` is `None` (cap backoff at 3 s and retry until `Reopen::Closed` or `open_stream` succeeds); treat `AudioError::Disconnected` in `Stream::start` by triggering `reopen` instead of failing call startup.
3. `client/src/resample.rs`: guard `from_rate == 0 || to_rate == 0` (passthrough/noop), and add a lightweight 2nd-order Butterworth biquad low-pass filter (`fc = 0.42 * to_rate`) applied before interpolation whenever `from_rate > to_rate`.
4. `client/src/pipeline.rs` & `client/src/cues.rs`:
   - Sanitize non-finite samples (`if !s.is_finite() { *s = 0.0; }`) immediately after `capture.pop_slice(&mut frame)` and after DSP before `level_db` / Opus encode.
   - Store `NoiseSuppressor` as `Option<NoiseSuppressor>` (reset on toggle-off like `EchoCanceller`).
   - In `Speaker::next_frame`, capture `let decoded = ...?;` and zero `out[decoded..].fill(0.0);`.
   - Clamp `out` to `[-1.0, 1.0]` **before** `tx.push_echo_ref(out)` (and again after `mix_monitor`).
   - In `Agc::process`, ramp down rapidly (over `<= 96` samples / 2 ms) when `to < from` for peak limiting.
   - Remove `eprintln!` from `vwf-mixer` and `vwf-encoder` hot loops (track atomic error counters instead).
   - Move `volume: f32` directly onto `Speaker` (seeded from `volumes` map on insert, updated by `set_volume`) and move incoming voice packets into a short-locked `Mutex<Vec<(PeerId, u32, Bytes, Instant)>>` inbox drained at the top of `mix_frame_at` — removing the 50 Hz `HashMap::clone()` and lock contention during Opus decoding.
   - Accept `Bytes` in `Mixer::push_packet` and `JitterBuffer::push` (zero-copy RX + `O(1)` FEC clone).
   - Early-return in `mix_monitor` when `!state.monitor()`; call `t.thread().unpark()` in `Transmitter::stop`, `MixerOutput::stop`, and `MicTest::drop` (skip 100 ms sleep in `mic_test.rs:192` when `stop` is true); cache pre-rendered `Cue` waveforms in `OnceLock` (`cues.rs`).
5. `client/src/jitter.rs`:
   - Store `(Instant, f64)` in `transit`, evicting samples older than `Duration::from_secs(12)` and resetting `transit` if gap since previous packet `> Duration::from_secs(5)`.
   - Replace per-packet `Vec<f64>` alloc+sort with a pre-allocated `[f64; HISTORY]` scratch computed lazily via a `dirty: bool` flag using `select_nth_unstable_by` (and skip p95 calculation completely for `Delay::Fixed`).
6. `client/src/call.rs`:
   - Add `pub deafened: bool` to `AudioSettings` and apply before audio starts.
   - Construct `opus::Encoder` before calling `self.input.tx.stop()` in `set_input`.
   - Release `Publication::slot` mutex while calling blocking `open(generation)`, then re-lock and drop if generation changed.
   - Cap initial `room.chat` to `CHAT_KEEP` and change `== CHAT_KEEP` to `while room.chat.len() >= CHAT_KEEP`.
   - Use `Ordering::Acquire` on `hanging_up.load(...)` and pass `Bytes` from `VoiceReceiver::recv` straight to `Mixer::push_packet`.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test -p vwf-client --lib; cargo clippy --workspace --all-targets -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```powershell
git add client/Cargo.toml app/Cargo.toml client/src/
git commit -m "fix(client-audio): batch ringbuf, fix AAudio/NaN/jitter/AEC3 bugs, reduce mixer contention"
```

---

### Task 4: `client` Network, Video Receiver, TOFU, Discovery, and CLI

**Files:**
- Modify: `client/src/net.rs:60-210,285-455,515-570,630-655`
- Modify: `client/src/net/video.rs:90-154`
- Modify: `client/src/known_servers.rs:15-80`
- Modify: `client/src/discovery.rs:50-85`
- Modify: `client/src/main.rs:445-470,520-550`
- Modify: `client/tests/invite.rs`

**Interfaces:**
- Consumes: `vwf_nat::http_client()` (cached from Task 1).
- Produces: hardened `connect_invite_as`, `resolve()` multi-addr, non-blocking `VideoReceiver`, safe `KnownServers`.

- [ ] **Step 1: Write failing tests in `client/src/known_servers.rs`, `client/src/net/video.rs`, `client/src/main.rs`, and `client/tests/invite.rs`**

Add tests:
1. `known_servers::tests::strips_utf8_bom_and_rejects_injection_and_preserves_corrupt_file`:
   - Writes `"\u{feff}# header\n1.2.3.4:47777 aa:bb\n"`, loads and asserts `known("1.2.3.4:47777") == Some("aa:bb")`.
   - Asserts `remember("host\nevil", "aa")` and `remember("#comment", "aa")` return `Err`.
   - Writes invalid UTF-8 bytes `[0xff, 0xfe]`, loads, and asserts `load` does not overwrite the file on subsequent operations (returns `Err` or read-only error).
2. `net::video::tests::keyframe_bypasses_stalled_previous_delta_stream`: unit test verifying that a stalled delta stream does not block reading or delivering a subsequent keyframe on the same lane.
3. `client/tests/invite.rs::wrong_cert_candidate_does_not_abort_real_host`: puts a decoy `vwf-server` with a different cert as an extra fast candidate alongside the real host and asserts `connect_invite_as` succeeds against the real host.
4. `main.rs::tests::meter_clamps_non_finite_and_positive_levels`: tests `meter_bar(f32::INFINITY)`, `meter_bar(f32::NAN)`, `meter_bar(12.0)` produce valid 30-char strings without panicking.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p vwf-client`
Expected: FAIL on the new tests.

- [ ] **Step 3: Implement fixes and optimizations**

1. `client/src/net.rs`:
   - Cache `quinn::ClientConfig` in a `OnceLock` inside `client_config()`.
   - In `connect_invite_as`, check `presented_fingerprint(&conn) == invite.fingerprint` **inside each `attempt` task** (closing wrong-cert connections and returning `Err` without winning the race or aborting the real host); cap punch-triggered candidates (`tried.len() < 16`) and skip `port == 0`, unspecified, or multicast addresses.
   - Change `resolve()` to return `Vec<SocketAddr>` and try all resolved addresses (IPv4/IPv6 fallback) in `connect_as` and `probe_address`.
   - Wrap the entire `open_bi` + `write_msg` + `read_msg` exchange in `handshake()` inside a single `timeout(Duration::from_secs(10), ...)`, and show the version-mismatch message only when the root cause is `postcard::Error`.
   - Select on `conn.closed()` in `Control` writer and `VideoSender` tasks; in `VideoSender`, encode the 11-byte header on stack and send via `stream.write_all_chunks(&mut [Bytes::copy_from_slice(&head), Bytes::from(frame.data)]).await`.
   - Return `None` when `ApplicationClosed.reason` is empty and map `ConnectionError::Reset` / transport errors to Russian messages.
2. `client/src/net/video.rs`:
   - Start `timeout_at(frame.deadline, frame.stream.read_to_end(MAX_VIDEO_FRAME))` concurrently *before* awaiting `preceding.done`; when `frame.header.keyframe` is true, skip awaiting `preceding.done`.
3. `client/src/known_servers.rs`:
   - Only initialize empty on `ErrorKind::NotFound`; on other I/O or UTF-8 errors, set a `read_only: bool` flag (or surface error on `remember()`/`save()`) so existing pins are never overwritten. Strip leading `'\u{feff}'`; reject empty, `#`-prefixed, or whitespace/control-containing `address` or `fingerprint` in `remember()`.
4. `client/src/discovery.rs`: distinguish `Elapsed` vs `Err(_)` from `recv_from` (short 50 ms backoff / break on fatal socket error) and ignore `announcement.port == 0`.
5. `client/src/main.rs`: extract testable `meter_bar(level: f32) -> String` clamping finite levels to `-60.0..=0.0` (non-finite → `-60.0`) and `filled <= 30`; in `SimulatedNetwork`, block on `incoming.recv()` when `in_flight.is_empty()` and sleep until earliest `due` otherwise.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test -p vwf-client; cargo clippy -p vwf-client --all-targets -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```powershell
git add client/src/net.rs client/src/net/video.rs client/src/known_servers.rs client/src/discovery.rs client/src/main.rs client/tests/invite.rs
git commit -m "fix(client-net): verify invite cert per candidate, unblock keyframes, harden TOFU"
```

---

### Task 5: `client` Video Subsystem (Screen & Camera Bugs and Pipeline Optimizations)

**Files:**
- Modify: `client/src/screen/codec.rs:15-260`
- Modify: `client/src/screen/dxgi.rs:125-190`
- Modify: `client/src/screen/capture.rs:65-275`
- Modify: `client/src/screen/share.rs:30-240`
- Modify: `client/src/screen/view.rs:75-230`
- Modify: `client/src/camera/frame.rs:20-230`
- Modify: `client/src/camera/sharer.rs:70-240`
- Modify: `client/src/camera/windows.rs:145-455`
- Modify: `client/src/camera/android.rs:30-95`
- Modify: `client/src/camera/fake.rs:15-52`

**Interfaces:**
- Consumes: `openh264`, `jpeg-encoder`, `windows 0.62`.
- Produces:
  - `vwf_client::camera::I420::{from_nv12, from_planes, from_rgba}` returning `Option<I420>`
  - `vwf_client::camera::android::is_active() -> bool`
  - `vwf_client::screen::capture::PixelFormat { Rgba, Bgra }` on `Image`
  - `vwf_client::screen::codec::Scaler` (reusable scaler) and `H264Encoder::reencode_last(&mut self, keyframe: bool)`

- [ ] **Step 1: Write failing unit tests in `client/src/screen/{codec,view,share}.rs` and `client/src/camera/{frame,sharer}.rs`**

Add/update tests:
1. `screen::codec::tests::fit_enforces_minimum_16px`: asserts `fit(4, 4, 0) == (16, 16)` and `fit(1000, 4, 0).1 >= 16`.
2. `screen::codec::tests::h264_bgra_and_direct_yuv_jpeg_roundtrip`: encodes a `PixelFormat::Bgra` image via `H264Encoder::encode`, re-encodes via `reencode_last(true)`, decodes via `H264Decoder::decode` (direct YUV→JPEG), and verifies valid JPEG header (`0xFF 0xD8`) and dimensions.
3. `screen::view::tests::static_screen_gap_within_interval_schedules_retry`: sends frame 1, triggers keyframe ask at `t=0`, immediately sends delta frame 3 (`gap`, `final_loss` path), and asserts `request_keyframe` fires after `KEYFRAME_INTERVAL` without any further frames arriving.
4. `screen::view::tests::per_peer_queue_drops_old_frames_when_keyframe_arrives`: fills queue for peer 1, pushes a keyframe for peer 1 and a frame for peer 2, and asserts both peer 1's keyframe and peer 2's frame are decoded.
5. `camera::frame::tests::malformed_camera_planes_return_none` & `box_average_2x2_matches_flat_color` & `from_planes_stride2_fast_path`.
6. `camera::sharer::tests::drop_wakes_immediately_without_200ms_stall`: drops `CameraSharer` on an idle blocking source and asserts `drop` completes in `< 80 ms`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p vwf-client --lib`
Expected: FAIL on the new tests.

- [ ] **Step 3: Implement screen & camera fixes and optimizations**

1. `client/src/camera/frame.rs`:
   - Return `Option<Self>` from `from_nv12`, `from_planes`, `from_rgba` (reject malformed/zero-stride/under-sized planes instead of producing a `2×2` bomb); initialize `I420::new` Y plane to `16` (BT.601 black).
   - Specialize `uv_pixel_stride == 2` (`chunks_exact(2)`) and contiguous `y_stride == w` memcpy in `from_planes` / `from_nv12`.
   - Add reusable `scale_into(&self, dst: &mut I420, cols: &mut Vec<(usize, usize, u32)>)` (checking equality before alloc) + specialized 2×2 box-average path when `sw == dw * 2 && sh == dh * 2`.
2. `client/src/camera/windows.rs`:
   - Share `Arc<(Mutex<bool>, Condvar)>` flush state with `SampleCallback`; signal in `OnFlush`; wait up to 2 s in `WindowsCamera::drop` after `Flush(STREAM)`, then explicitly drop `reader: Option<IMFSourceReader>` before `_mf: MfSession`.
   - Sort candidate modes by format priority (`NV12 < YUY2/I420/IYUV/UYVY < MJPG < RGB`) + fps/height and iterate until native + `NV12` `SetCurrentMediaType` succeed; reject negative stride in `Format::current`.
3. `client/src/camera/android.rs` & `camera/sharer.rs`:
   - Add `pub fn is_active() -> bool`; in `push_frame`, clone `Arc<Latest>` and release `SINK` before locking `latest.state`, dropping evicted `Option<I420>` outside both locks; add `close()` wakeup on `Latest` called by `CameraSharer::drop`.
   - In `CameraSharer`, use `Ordering::Release` on `stop.store`, wake the `CameraSource` on `drop`, reuse per-layer scratch `I420` + `columns`, cascade `720p -> 360p -> 180p` when both layers encode on the same frame, and move `encoded` directly into `preview` without cloning when `viewers == 0`.
4. `client/src/screen/codec.rs`:
   - Clamp `fit()` minimum to `16` (`((w & !1).max(16), (h & !1).max(16))`), skip frames `< 16 px` cleanly.
   - Set `.vui(VuiConfig::bt601())` on `EncoderConfig` and `.background_detection(false)` for `width * height > 1280 * 720`; make `H264Encoder::yuv: Option<YUVBuffer>` lazy; support `PixelFormat::Bgra` via `YUVBuffer::read_bgra8`; add `reencode_last(&mut self, keyframe: bool)`.
   - Treat `FrameType::Invalid` as `Err`; pre-calculate NAL byte total and use `stream.write_vec(&mut data)`.
   - Add reusable `Scaler` owned by `Sharer` (caches `columns: Vec<(usize, usize, u32)>`, reuses output `Vec<u8>`, skips alpha channel `0..3`, runs on calling thread for small frames or persistent worker threads without per-frame OS thread spawning).
   - Rewrite `H264Decoder::decode` to validate `1..=4096` dimensions and encode `DecodedYUV` directly through a `jpeg_encoder::ImageBuffer` (`ColorType::Ycbcr`) with two 256-byte limited→full range LUTs, removing `self.rgb`.
5. `client/src/screen/dxgi.rs` & `capture.rs`:
   - Return `FrameOutcome::AccessLost` on `DXGI_ERROR_ACCESS_LOST` / `DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET` so `MonitorCapture::frame` resets `self.mode = None` and reopens DXGI (returning `Ok(None)` during UAC / falling back to GDI).
   - Output `PixelFormat::Bgra` directly from DXGI (removing the `pixel.swap(0, 2)` pass) and reuse a capture buffer.
   - In `WindowGdi::frame`, re-check `is_minimized()` on `capture_image()` error; compare GDI pixels against previous frame to return `Ok(None)` on static windows.
6. `client/src/screen/share.rs` & `view.rs`:
   - Pass future deadline `(now + frame_time).min(now + Duration::from_millis(50))` to `source.frame(...)`; clear `last`/encoder on `pause()`; pass clamped `fps` to `bitrate()`; use `reencode_last` for static-screen keyframes.
   - In `screen/view.rs`, always arm `self.retry = Some(due)` when `Stream::ask` is throttled; clear `waiting_keyframe = false` and `retry = None` only on `Ok(Some(_))`; make `Viewer::push` queue per-peer (max 3 frames per `PeerId`), dropping older queued entries for that peer when a keyframe arrives.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test -p vwf-client; cargo clippy --workspace --all-targets -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```powershell
git add client/src/screen/ client/src/camera/
git commit -m "fix(client-video): DXGI/MF/OpenH264 stability and zero-copy BGRA/YUV/Scaler optimizations"
```

---

### Task 6: `app` Core Backend — Atomic Storage, `HostedServer`, Updates, Video IPC, Desktop & JNI Hardening

**Files:**
- Create: `app/src/storage.rs`
- Modify: `app/src/lib.rs`
- Modify: `app/src/host.rs`
- Modify: `app/src/rooms.rs`
- Modify: `app/src/profile.rs`
- Modify: `app/src/screen.rs`
- Modify: `app/src/camera.rs`
- Modify: `app/src/selfupdate.rs`
- Modify: `app/src/update.rs`
- Modify: `app/src/shortcut.rs`
- Modify: `app/src/tray.rs`
- Modify: `app/src/android.rs`
- Modify: `app/tauri.conf.json`
- Modify: `app/Cargo.toml` (add `tempfile = "3"` if not already direct)

**Interfaces:**
- Consumes: `vwf_nat::http_client_https_only()`, `vwf_nat::rendezvous::HostRendezvous::subscribe_changes()`, `vwf_client::camera::android::is_active()`, `vwf_client::camera::I420::from_planes -> Option<I420>`.
- Produces:
  - `crate::storage::write_private_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()>`
  - `HostedServer::subscribe_internet(&self) -> Option<tokio::sync::watch::Receiver<...>>` and `impl Drop for HostedServer`
  - `AppState::begin_direct_tx_override(&self)` / `restore_direct_tx_override(&self)` (temporarily overrides `TxMode::PushToTalk` -> `TxMode::Voice` for 1-on-1 calls)
  - Tauri command `set_window_hidden(label: String, hidden: bool)` (or window visibility state in `Cameras`/`Screens`)
  - JNI entry point `Java_io_github_addfsw_poigrulkiny_PresenceService_nativeDeclineChannelCall`

- [ ] **Step 1: Write failing tests in `app/src/{storage,host,screen,selfupdate,lib}.rs`**

Add tests:
1. `storage::tests::atomic_write_replaces_without_leaving_temp_files`: writes twice, verifies contents and no leftover temp files.
2. `host::tests::dropping_hosted_server_releases_port`: starts `HostedServer`, drops it **without** calling `.stop().await`, and asserts binding the same UDP port succeeds shortly after.
3. `screen::tests::stale_viewer_token_cannot_close_reopened_viewer`: subscribes peer 5 with token 1, re-subscribes with token 2, calls `stop` with token 1, and asserts token 2 remains active.
4. `selfupdate::tests::verify_rejects_truncated_length` (test helper for `Content-Length` check) and `update::tests::https_client_rejects_downgrade`.
5. `lib::tests::direct_tx_override_switches_ptt_to_voice_and_restores`: sets `TxMode::PushToTalk`, calls `begin_direct_tx_override()`, asserts `TxMode::Voice`, calls `restore_direct_tx_override()`, asserts `TxMode::PushToTalk` (and asserts `Always` is left unchanged).

- [ ] **Step 2: Run `cargo test -p vwf-app --lib` to verify failures**

Run: `cargo test -p vwf-app --lib`
Expected: FAIL on the new tests.

- [ ] **Step 3: Implement `app` core backend fixes & optimizations**

1. Create `app/src/storage.rs` with `write_private_atomic(path: &Path, data: &[u8]) -> anyhow::Result<()>` creating a temp file in `path.parent()` (`0o600` on Unix via `tempfile::Builder`), writing, calling `sync_all()`, and atomically persisting to `path`. Switch `rooms.rs`, `profile.rs`, and `lib.rs` avatar file writes to it, mutating in-memory state only *after* persistence succeeds.
2. `app/src/host.rs`: implement `Drop for HostedServer` closing `self.endpoint` and aborting `self.task` if not stopped; set `max_peers = 2` in `HostedServer::start_ephemeral`; expose `wait_internet_ready(&self, timeout: Duration) -> InternetStatus` using `HostRendezvous::subscribe_changes()`; run sync cert/room disk I/O and `if_addrs` in `spawn_blocking`.
3. `app/src/screen.rs` & `app/src/camera.rs`:
   - Add per-peer monotonic viewer token `u64` in `Screens`, rejecting stale `subscribe_screen` / `stop`; tear down `screens.jpeg` `Viewer` when no `Sink::Jpeg` remains; use `Arc::try_unwrap(jpeg).unwrap_or_else(|a| (*a).clone())` in `screen::protocol`.
   - Remove sink from `Screens`/`Cameras` whenever `channel.send(...)` returns `Err`.
   - Track per-window visibility (`main_hidden: AtomicBool`, separate from `screen-*` windows); suppress Rust → WebView frame delivery for hidden `main` window (keeping `screen-*` windows and outgoing desktop camera/screen share streaming).
   - Move blocking `start_share`/`stop_share`/`start_camera`/`stop_camera`/`Viewer::drop` into `tokio::task::spawn_blocking` without holding `state.call` across blocking hardware init/join.
4. `app/src/selfupdate.rs` & `app/src/update.rs`:
   - Use `vwf_nat::http_client_https_only()` when `!custom_source`.
   - Cap initial `Vec::with_capacity` to `total.unwrap_or(0).min(8 * 1024 * 1024) as usize`, verify `data.len() as u64 == expected` when `Content-Length` is set, throttle `progress` callback to integer percent or `>= 100 ms`.
   - Stage in `tempfile::NamedTempFile::new_in(&dir)` instead of predictable `.poigrulkiny-update-<pid>.exe`; run `verify` + `replace_self` in `spawn_blocking`; return `anyhow::Result<()>` from `restart()` before `std::process::exit(0)`.
5. `app/src/lib.rs`, `tray.rs`, `shortcut.rs`, `tauri.conf.json`:
   - In `on_desktop_window_event`: call `api.prevent_close()`, hide window immediately, guard with `shutting_down: AtomicBool`, spawn async task to send `CallEnd` if in a channel call + `mgr.stop_all()` + `shutdown(&app).await` + `app.exit(0)`.
   - On `CallEvent::Ended { lost: false }`, spawn Rust task to clear `state.call` and call `call.hang_up().await` if still current generation.
   - Add `begin_direct_tx_override` / `restore_direct_tx_override` on `AppState`.
   - Enforce consistent lock ordering (`state.host` before `state.rooms`) in `start_server`, `delete_room`, `set_room_lan`, `update_room`, `set_internet` (and persist `rooms.update` before `server.set_internet`).
   - Validate/register global shortcut before mutating `state.tx`/`state.ptt_key`; validate `open_url` with `reqwest::Url::parse`; call `camera::forget(&events, Some(p.id))` on `!p.camera`; log warning if `Mailbox::from_env()` falls back to memory; move blocking `set_input_device`/`set_output_device`/`MicTest::drop`/file commands to `spawn_blocking`; move `shortcut.rs:70-75` inside worker thread, balance `CoUninitialize()`, strip `,0` suffix on `DisplayIcon`; add `base-uri 'none'; form-action 'self'` to CSP in `app/tauri.conf.json`.
6. `app/src/android.rs`:
   - Early-return in `nativeCameraFrame` if `!vwf_client::camera::android::is_active()`, use checked arithmetic, handle `Option<I420>` from `from_planes`.
   - Move `env.new_string` inside `catch_unwind` and call `env.exception_clear()` whenever JNI calls fail.
   - Cache parsed `PresenceConfigInput` (adding `device_id: String` and `signal_url: String`, matched in `channels.rs:PresenceConfig`) + `ChannelCipher` in a `Mutex` keyed by config string equality; treat `CallDecline` as `PresenceVerdict::CallStop` (1-on-1).
   - Add `Java_io_github_addfsw_poigrulkiny_PresenceService_nativeDeclineChannelCall(config_json, channel_id, call_id)` that seals and publishes `ChannelPayload::CallDecline` directly via `vwf_nat::http_client()` inside `catch_unwind` (using `user_id`/`device_id`/`signal_url` from `config_json`) so lock-screen Decline works without launching `MainActivity`.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test -p vwf-app --lib; cargo clippy --workspace --all-targets -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```powershell
git add app/src/ app/tauri.conf.json app/Cargo.toml
git commit -m "fix(app): atomic storage, HostedServer Drop, async close, update security, video backpressure"
```

---

### Task 7: `app/src/channels.rs` & `qr.rs` — 1-on-1 Direct Chats, Signaling Fixes, and Glare Resolution

**Files:**
- Modify: `app/src/channels.rs:1-1694`
- Modify: `app/src/qr.rs:1-45`
- Modify: `app/src/lib.rs` (command handler updates if needed)

**Interfaces:**
- Consumes: `crate::storage::write_private_atomic`, `HostedServer::wait_internet_ready`, `AppState::begin_direct_tx_override`/`restore_direct_tx_override`, `vwf_nat::channel::ChannelCipher`.
- Produces:
  - 1-on-1 `ChannelSummary` (no `group` field), `create_channel(name: String, simple_mode: Option<bool>)`
  - Events emitted to frontend:
    - `"channel-message"`, `"channel-ack"`, `"channel-synced"`
    - `"channel-call-incoming"` (`ActiveChannelCall`)
    - `"channel-call-host-switch"` (`HostSwitchEvent`, NEVER emitted to originating device)
    - `"channel-call-glare-join"` (`ActiveChannelCall`, emitted when simultaneous call tie-breaker picks remote peer as host)
    - `"channel-call-answered-elsewhere"`, `"channel-call-ended"`
  - `ChannelCallStarted` & `answer_channel_call` (cold-start tolerant) & `end_channel_call` (always restores PTT override and stops host cleanly).

- [ ] **Step 1: Write failing unit tests in `app/src/channels.rs` and `app/src/qr.rs`**

Add tests:
1. `channels::tests::call_host_switch_ignores_own_device_echo`: sends `CallHostSwitch` with `env.device_id == profile.device_id` and asserts `"channel-call-host-switch"` is NOT emitted (fixes C1).
2. `channels::tests::own_user_call_offer_does_not_ring_second_device`: sends `CallOffer` with `env.sender_id == profile.user_id` and a different `device_id` and asserts `"channel-call-incoming"` is NOT emitted.
3. `channels::tests::send_message_failure_does_not_persist_or_advance_last_sync`: uses a failing/unreachable mailbox and asserts failed `send_message` leaves channel history and `last_sync_ms` untouched (fixes H17).
4. `channels::tests::legacy_group_channel_loads_cleanly_as_direct`: writes legacy `channels.json` containing `"group": true`, reloads `ChannelManager`, and asserts channel loads intact.
5. `channels::tests::glare_tie_breaker_emits_glare_join_only_for_higher_user_id`: tests two managers calling the same channel concurrently — lower `user_id` stays host, higher `user_id` receives `"channel-call-glare-join"`.
6. `channels::tests::active_call_expires_after_ttl`: verifies stale `active_calls` older than `ACTIVE_CALL_TTL_MS` are pruned and not returned.
7. `qr::tests::large_device_sync_falls_back_to_low_ec_or_none`: tests `render_svg_optional` returns `Some(svg)` for medium payloads with `EcLevel::L` and `None` (no error) past V40 limit.

- [ ] **Step 2: Run `cargo test -p vwf-app --lib` to verify failures**

Run: `cargo test -p vwf-app --lib`
Expected: FAIL on the new tests.

- [ ] **Step 3: Implement `app/src/channels.rs` and `app/src/qr.rs`**

1. Remove `group` from `StoredChannel`, `ChannelSummary`, and `create_channel` (legacy JSON fields are ignored naturally by serde); simplify `CallDecline` and `end_channel_call` to 1-on-1 semantics (always terminates the call).
2. Fix `C1`: ignore `CallHostSwitch` when `env.device_id == profile.device_id`.
3. Fix `C3`: stop any previous `state.host` before storing a new ephemeral server in `start_channel_call` / `answer_channel_call`, call `crate::shutdown(&app).await` + publish `CallEnd` if `connect_call_params` fails in either function.
4. Fix `H15`: in `run_channel_subscription`, call `subscribe_channel` **first**, wait for `ChannelEvent::Open`, then fetch `recent_envelopes` and publish `SyncReq` (re-running catch-up sync on subsequent `ChannelEvent::Open` reconnects); in `answer_channel_call`, if `active_call` doesn't match `call_id`, perform a direct `recent_envelopes` fetch for that channel before returning `"звонок уже завершён"`.
5. Fix `H16` & `H17`: use `crate::storage::write_private_atomic` for `channels.json` and `<id>.jsonl`; in `send_message`, call `publish_envelope` **before** committing `"sent"` to memory/disk and advancing `last_sync_ms`; mutate memory only after disk save succeeds.
6. Implement glare detection in `CallOffer`: track `outgoing_call: Option<(String, u64)>` (channel_id, call_id) in `InnerState`; when `CallOffer` arrives from the remote user on a channel where we have an active unanswered `outgoing_call`, compare `profile.user_id` vs `env.sender_id` — if `profile.user_id > env.sender_id`, emit `"channel-call-glare-join"` with the remote offer (else keep our offer).
7. Add `OFFER_TTL_MS` / `ACTIVE_CALL_TTL_MS` pruning, spawn `SyncReq` reply batching in a separate task (no HoL blocking), add `needs_sync: bool` for newly synced/joined channels so `since_ms == 0` requests history, update `qr.rs` with `EcLevel::L` fallback + `render_svg_optional` so `device_sync_invite` never fails at 16+ channels.
8. Optimizations & PTT override: replace the 100 ms STUN polling loop (`1330-1338`) with `server.wait_internet_ready(Duration::from_millis(1800)).await`; call `state.begin_direct_tx_override()` on `start_channel_call`/`answer_channel_call` and `state.restore_direct_tx_override()` on `end_channel_call` / `shutdown`; remove `list.clone()` in `mark_delivered_locked`/`merge_sync_batch_locked`, bound `seen_ids` alongside `MAX_MEMORY_MESSAGES`, make disk-heavy Tauri commands `async fn` using `spawn_blocking`, and emit typed payloads without double JSON serialization.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test -p vwf-app --lib; cargo clippy --workspace --all-targets -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```powershell
git add app/src/channels.rs app/src/qr.rs app/src/lib.rs
git commit -m "feat(channels): simplify to 1-on-1 direct chats, fix CallHostSwitch/sync/glare/persistence bugs"
```

---

### Task 8: Frontend Core (`screen-view.js`, `viewer.js`, `app.js`, `style.css`) — Shared Call Engine, Bug Fixes & Optimizations

**Files:**
- Modify: `app/ui/screen-view.js`
- Modify: `app/ui/viewer.js`
- Modify: `app/ui/app.js`
- Modify: `app/ui/style.css`
- Modify: `app/tests/screen-view.test.cjs`
- Modify: `app/tests/ui-room.test.cjs`

**Interfaces:**
- Consumes: Tauri commands from Tasks 6–7 (`subscribe_camera`, `set_window_hidden`, etc.).
- Produces:
  - `window.DirectCallHost` in `app.js`:
    - `start(joined, { channelId, channelName, video, hosting }) -> Promise<void>`
    - `finish(reason?) -> void` (cleans shared `call` state without switching to `#connect-view`)
    - `toggleMic()`, `toggleDeafen()`, `toggleCamera()`, `flipCamera()`, `setPeerVolume(peerId, percent)`, `getPeer()`, `isActive()`
    - Callback hook `window.onDirectCallUpdate(event)` invoked on `peer-joined`, `peer-updated`, `peer-left`, `peer-avatar`, `local-status`, `reconnecting`, `reconnected`, `ended`, `camera-changed`

- [ ] **Step 1: Write failing JS tests in `app/tests/screen-view.test.cjs` and `app/tests/ui-room.test.cjs`**

Add tests:
1. `screen-view.test.cjs`:
   - `ожидание опорного кадра не срабатывает как зависание декодера`: feeds delta packets for >5 s without a keyframe, asserts `onFail` / JPEG fallback is NOT triggered.
   - `переполнение decodeQueueSize сбрасывает поток до опорного кадра`: mocks `decoder.decodeQueueSize = 5`, sends a delta packet, asserts `decoder.decode` is skipped and `request_camera_keyframe` is called.
   - `stop очищает обработчик канала и сбрасывает размеры холста`: calls `view.stop()` and asserts `channel.onmessage === null`, `canvas.width === 0`, `canvas.height === 0`.
   - `ошибка загрузки JPEG продолжает очередь pending`: fires `img` error while `pending` is set and asserts the pending frame starts loading.
2. `ui-room.test.cjs`:
   - `имена __proto__ и toString не ломают громкость и пароли`: asserts `savedVolumes()` and `savedPasswords()` use null-prototype objects / `Object.hasOwn`.

- [ ] **Step 2: Run `node --test app/tests/*.test.cjs` to verify failures**

Run: `node --test app/tests/screen-view.test.cjs app/tests/ui-media.test.cjs app/tests/ui-room.test.cjs`
Expected: FAIL on the new tests.

- [ ] **Step 3: Implement `screen-view.js`, `viewer.js`, `app.js`, and `style.css` changes**

1. `app/ui/screen-view.js`:
   - Use `canvas.getContext("2d", { alpha: false })`; cache `webCodecsWorks()` promise at module scope.
   - Update `firstPacket`/`lastPacket` only *after* calling `decoder.decode(...)` (not on dropped delta frames waiting for a keyframe).
   - Before decoding a delta frame, if `decoder.decodeQueueSize > 3`, call `askKeyframe()` and return.
   - For cameras, do NOT fail permanently on transient watchdog/decode errors when WebCodecs is supported: reset decoder and `askKeyframe()` (only call `onFail()` when `!webCodecsWorks()`).
   - Keep `channel` reference and clear `channel.onmessage = null` in `stop()`, reset `canvas.width = 0; canvas.height = 0;`, splice `timers`, and drain `pending` inside JPEG `onError()`.
2. `app/ui/viewer.js`: store `view` and `fpsTimer` and clean up on `pagehide`; make `Escape` call `appWindow.setFullscreen(false)` directly inside `try/catch`; cache DOM elements and throttle `mousemove` wakeups.
3. `app/ui/app.js`:
   - Introduce `call.mode = null | "room" | "direct"` and `window.DirectCallHost` cleanly separating shared call lifecycle (`applyJoinedCore`, `startCamera`, `stopCameraCapture`, `mic`/`deafen`, `statusTimer`, `reconnecting`, `avatars.clear()`) from `#room-view` DOM rendering (`renderPeers`, `renderDock`, `cameraTiles`, `showView("room")`). When `call.mode === "direct"`, route all call/peer/status/reconnect/end events to `window.onDirectCallUpdate?.(...)` without touching `#room-view` or jumping to `#connect-view`.
   - Fix `avatars.clear()` on `leaveRoom` / `DirectCallHost.finish`; switch `savedVolumes`, `volumesBeforeMute`, `savedPasswords` to null-prototype objects and use `Object.hasOwn(THEMES, ...)` / `Object.hasOwn(AUDIO_ROUTES, ...)`.
   - Disarm `.danger-item.armed` in `closeMenus()`; remove `renderRooms()` from 5 s `renderJoin()` LAN ticks (skip `#my-rooms` rebuild while a room menu is open).
   - Fix `openScreenView` (`sv.pendingPeer` cleanup), `openCameraMenu`/`openDeviceMenu` (`menuGen` cancellation), `leave()` re-entrancy + `call.reconnecting = false`, `formValues()` preserving saved devices before `loadDevices()` completes, `init()` `Promise.allSettled`, `selectRoomBg` allowing re-selecting saved `"image"`, `CSS.escape` + validating `accent`/`roomBg` from `localStorage`, `try/finally` around `bitmap.close()`, `#mic-btn`/`#sound-btn`/`renderPeers` `if (!call.me) return` guards, `installUpdate` `availableUpdate.apk` check.
   - Expand `window.onAndroidBack` to close `#appearance-page`, `#settings`, `#help`, `#room-sheet`, `#invite-sheet`, `#qr-sheet`, `#wizard-sheet`, open `.menu`, `#manual-form`, `#screen-view`, and `window.onChannelsBack?.()`.
   - Optimizations: gate `refreshLan()` / `checkRecent()` on `!$("connect-view").hidden && !$("rooms-panel").hidden && !document.hidden` (trigger immediately on Rooms tab select); pause `refreshStatus`, `refreshQuality`, `refreshDiagnostics`, `refreshInternet` when `document.hidden` or target panels are hidden + add in-flight guards + cache `vad`; notify Rust `set_window_hidden("main", document.hidden)` on `visibilitychange`; skip `loadDevices()` on Android; throttle `refreshCameraPill`; incremental `renderChat()` with cached `Intl.DateTimeFormat`; patch `#peers` rows in-place without breaking range drags and remove `renderPeers()` from `share-viewers`; cache `sv-stage` rect on pinch gestures + account for `--zoom`.
4. `app/ui/style.css`: remove `backdrop-filter: blur(6px)` on `.peers.tiles .tile-name` (use `rgba(8, 9, 12, 0.72)`), switch `.meter-fill` to `width: 100%; transform-origin: left; transform: scaleX(0);`, fix `.toast` `z-index: 120` and `terminal` scanlines `z-index: 5`, zoom-safe `calc(100vw / var(--zoom, 1) - 32px)`, consolidate dead `.peers.tiles` duplicates.

- [ ] **Step 4: Run JS tests**

Run: `node --test app/tests/screen-view.test.cjs app/tests/ui-media.test.cjs app/tests/ui-room.test.cjs`
Expected: PASS (all tests green).

- [ ] **Step 5: Commit**

```powershell
git add app/ui/screen-view.js app/ui/viewer.js app/ui/app.js app/ui/style.css app/tests/
git commit -m "fix(ui-core): split direct-call engine, harden WebCodecs/races, optimize polling and DOM"
```

---

### Task 9: Frontend 1-on-1 Direct Chats & Telegram-Style In-Chat Call UI (`index.html`, `channels.js`, `channels.css`)

**Files:**
- Modify: `app/ui/index.html:58-87,157-190,749-835`
- Modify: `app/ui/channels.js`
- Modify: `app/ui/channels.css`
- Create: `app/tests/channels-direct.test.cjs`

**Interfaces:**
- Consumes: `window.DirectCallHost` & `window.onDirectCallUpdate` (Task 8), `createScreenView` (`screen-view.js`), 1-on-1 commands & events from `app/src/channels.rs` (Task 7).
- Produces: complete Telegram-style 1-on-1 chat & in-chat call UI inside `#channel-view`, with full test coverage in `app/tests/channels-direct.test.cjs`.

- [ ] **Step 1: Write failing JS tests in `app/tests/channels-direct.test.cjs`**

Add tests using `node:vm` (matching `ui-room.test.cjs` style):
1. `звонок 1-на-1 запускается внутри чата без перехода в room-view`: starts a video call, asserts `DirectCallHost.start` is called (never `enterRoom`/`showView("room")`), `#ch-call-stage` is shown, and remote video subscribes on `layer: 2`.
2. `переключение звонка дожидается завершения предыдущего end_channel_call`: asserts starting call B while call A is active awaits `end_channel_call` for A *before* calling `start_channel_call` for B (regression test for C2).
3. `channel-call-host-switch безопасно завершает звонок при отмене или ошибке`: covers both hangup mid-switch (calls `disconnect` without TypeError) and reject mid-switch (exits call stage cleanly).
4. `glare-join автоматически переключается на входящий оффер без зависания`: receives `channel-call-glare-join` and switches cleanly via `answer_channel_call`.
5. `повторное сообщение и channel-ack не дергают syncAndroidPresence и патчат галочки точечно`: verifies `syncAndroidPresence` is NOT called on message/ACK arrival and ACK updates only the target message's icon.

- [ ] **Step 2: Run `node --test app/tests/channels-direct.test.cjs` to verify failures**

Run: `node --test app/tests/channels-direct.test.cjs`
Expected: FAIL.

- [ ] **Step 3: Implement Telegram-style 1-on-1 `#channel-view`, `channels.js`, and `channels.css`**

1. `app/ui/index.html`:
   - Remove `#qr-ch-group` («Семейная группа») and update empty-state/labels to personal 1-on-1 chats; fix raw backticks on line 826 to `<code>poich-…</code>` / `<code>poidev-…</code>`; make `#incoming-call-overlay` badge icon dynamically switchable (`#inc-icon`).
   - Inside `<main id="channel-view">`, add:
     - `#ch-call-bar` (collapsed top bar shown when call is active & minimized: green pulse dot, `#ch-call-bar-label`, quick `#ch-call-bar-mic`, `#ch-call-bar-end`).
     - `#ch-waiting-banner` (compact banner shown when a 2nd incoming 1-on-1 call arrives during an active call: caller name + Ответить / Отклонить).
     - `#ch-call-stage` (Telegram-style full-area overlay inside `#channel-view`):
       - `#ch-call-remote` containing `<canvas id="ch-call-remote-canvas" hidden>` + `#ch-call-remote-fallback` (big avatar + pulse ring + name + `#ch-call-status` timer/state).
       - `#ch-call-self-pip` (hidden unless `call.camera`): `<canvas id="ch-call-self-canvas" hidden>`, clickable to cycle corners (`pos-br`, `pos-bl`, `pos-tr`, `pos-tl`).
       - `#ch-call-top`: `#ch-call-minimize` (`← Чат` + `#ch-call-unread` badge), title + `#ch-call-timer`, Android `#ch-call-flip` (front/back camera), Desktop `#ch-call-opts-btn` + `#ch-call-opts-menu` (camera/mic/output device selectors + peer volume slider 0–200%).
       - `#ch-call-controls`: 5 circular Telegram buttons (`#ch-call-audio-btn` route/deafen, `#ch-call-cam-btn`, `#ch-call-mic-btn`, `#ch-call-chat-btn`, `#ch-call-end-btn` red hangup).
   - Add a thin `#home-active-call-bar` at top of `#connect-view` when user navigated Back from an active 1-on-1 call so one tap returns straight into `#ch-call-stage`.
2. `app/ui/channels.css`:
   - Change `.channel-view { height: 100dvh }` to `height: 100%; position: relative; overflow: hidden;` (`H27`).
   - Style `#ch-call-stage` (dark full-bleed background, `object-fit: cover` / toggleable `contain` video, mirrored PiP with rounded corners & shadow, translucent gradient top/bottom chrome, Telegram-style circular control buttons with active/muted/danger states, collapsed `#ch-call-bar`, `#ch-waiting-banner`, mobile safe-area padding).
3. `app/ui/channels.js`:
   - Remove all `group` branches and `#room-view` transitions; connect calls exclusively through `window.DirectCallHost` inside `#channel-view`.
   - Manage two `createScreenView` instances (`remoteView` on `layer: 2`, `selfView` on `layer: 0`), reacting to `window.onDirectCallUpdate` and `document.visibilitychange`.
   - Serialize all call transitions with `chState.callBusy` and an awaited `pendingEndCall` promise (eliminating `C2` & `H23`); pass final target route to `prepareAudio(route)` once before `invoke`.
   - Handle `channel-call-host-switch` with pre-`await` snapshot, cancel check, and error teardown; handle `channel-call-glare-join`; handle 2nd incoming call with `#ch-waiting-banner`.
   - Fix `openChannel` with monotonic `openSeq`, message merging, and active-call safety (`H25`).
   - Incremental `renderChannelMessages` (append new messages, patch ACK checkmarks by `data-msg-id`), `!e.isComposing` + safe draft restore in `#ch-input`, `startRingtone` `ctx.state === "running"` guard + 90 s auto-dismiss, `#qr-sheet` generation guard + disable `#qr-device-copy` until loaded + clear `#qr-join-input` + two-step armed delete + backdrop/`Escape` dismiss, revert toggles in `catch`, call `syncAndroidPresence()` ONLY on init/create/join/delete/sync/toggle (never from `refreshChannels()`), guard `refreshWizard()` when `#wizard-sheet` is hidden.
   - Wire `window.onChannelsBack()`: if `#ch-call-stage` is visible and not minimized → minimize to chat; else handle incoming overlay / wizard / QR / `#channel-view` back.

- [ ] **Step 4: Run all JS and Rust tests**

Run: `node --test app/tests/*.test.cjs; cargo test -p vwf-app --lib`
Expected: PASS (all tests green).

- [ ] **Step 5: Commit**

```powershell
git add app/ui/index.html app/ui/channels.js app/ui/channels.css app/tests/channels-direct.test.cjs
git commit -m "feat(ui-channels): Telegram-style 1-on-1 in-chat calls, remove group chats, fix races"
```

---

### Task 10: Android Native Hardening, Battery/QR Optimizations, and APK Size Reduction

**Files:**
- Create: `app/gen/android/app/src/main/res/xml/data_extraction_rules.xml`
- Modify: `app/gen/android/app/src/main/AndroidManifest.xml`
- Modify: `app/gen/android/app/build.gradle.kts`
- Modify: `app/gen/android/app/proguard-rules.pro`
- Modify: `app/gen/android/app/src/main/res/values/themes.xml`
- Modify: `app/gen/android/app/src/main/java/io/github/addfsw/poigrulkiny/PresenceService.kt`
- Modify: `app/gen/android/app/src/main/java/io/github/addfsw/poigrulkiny/ChatNotifier.kt`
- Modify: `app/gen/android/app/src/main/java/io/github/addfsw/poigrulkiny/IncomingCallActivity.kt`
- Modify: `app/gen/android/app/src/main/java/io/github/addfsw/poigrulkiny/QrScannerActivity.kt`
- Modify: `app/gen/android/app/src/main/java/io/github/addfsw/poigrulkiny/CameraCapture.kt`
- Modify: `app/gen/android/app/src/main/java/io/github/addfsw/poigrulkiny/CallAudio.kt`
- Modify: `app/gen/android/app/src/main/java/io/github/addfsw/poigrulkiny/CallService.kt`
- Modify: `app/gen/android/app/src/main/java/io/github/addfsw/poigrulkiny/MainActivity.kt`
- Modify: `app/gen/android/app/src/main/java/io/github/addfsw/poigrulkiny/BootReceiver.kt`

**Interfaces:**
- Consumes: `nativeInspectEnvelope` and `nativeDeclineChannelCall` from `app/src/android.rs` (Task 6); `androidBridge.callStarted(title, hostingLan)` from `app/ui/app.js` (Task 8).
- Produces: hardened Android foreground services, thread-safe `ChatNotifier`, lock-screen background call decline, optimized QR/camera, and smaller APK config.

- [ ] **Step 1: Implement `ChatNotifier.kt`, `CallService.kt`, `CallAudio.kt`, and `CameraCapture.kt`**

1. `ChatNotifier.kt`: convert to thread-safe `@Synchronized` process-wide singleton `ChatNotifier.get(context)` holding `context.applicationContext`; create notification channel once in `init`; post channel notifications via `manager.notify(channelId, CHANNEL_NOTIF_ID, notification)` (with `requestCode = channelId.hashCode()`); clear via `manager.activeNotifications` (cancelling all chat/channel tags).
2. `CallService.kt`: expose `@Volatile var isActive: Boolean = false` (set `true` on start, `false` in `onDestroy`); acquire `PARTIAL_WAKE_LOCK` with `setReferenceCounted(false)` and 12-hour timeout; only acquire `MulticastLock` when `EXTRA_HOSTING == true`; create notification channel once in `onCreate`.
3. `CallAudio.kt`: use `context.applicationContext`; request `AudioFocusRequest` (`USAGE_VOICE_COMMUNICATION`, `CONTENT_TYPE_SPEECH`, `AUDIOFOCUS_GAIN_TRANSIENT_EXCLUSIVE`) in `start()`, re-apply route on `AUDIOFOCUS_GAIN`, abandon in `stop()`; register `ACTION_SCO_AUDIO_STATE_UPDATED` receiver on API < 31 to keep `scoStarted`/`isBluetoothScoOn` synced; check return boolean of `setCommunicationDevice(target)` with speaker fallback and skip if `communicationDevice?.id == target.id`; include `TYPE_USB_DEVICE` and `TYPE_HEARING_AID` in `HEADSETS`; acquire proximity wake lock only when target device is actually `TYPE_BUILTIN_EARPIECE`.
4. `CameraCapture.kt`: set initial `setTargetRotation(activity.display.rotation)` and attach an `OrientationEventListener` (enabled while capturing, disabled in `stop()`) to update `analysis?.targetRotation`; constrain `CONTROL_AE_TARGET_FPS_RANGE` to `Range(15, 30)` via `Camera2Interop.Extender` when supported; verify `planes.size >= 3 && planes[0].pixelStride == 1 && buffer.isDirect && buffer.position() == 0` (slicing/copying to a reusable direct buffer if needed) and catch `Throwable` (including `UnsatisfiedLinkError`).

- [ ] **Step 2: Implement `PresenceService.kt`, `IncomingCallActivity.kt`, `QrScannerActivity.kt`, `MainActivity.kt`, and `BootReceiver.kt`**

1. `PresenceService.kt`:
   - Replace shared `running` boolean with `generation = AtomicLong(0)` (`val myGen = generation.incrementAndGet()`; loop while `generation.get() == myGen`; only clear `activeConnection` if `activeConnection === conn`) and dispatch `conn.disconnect()` onto a background executor (never on UI thread) (`C4`, `H29`).
   - Always call `startForeground(...)` at the top of `onStartCommand()` **before** checking `!enabled || !hasChannels(config)` (if disabled/empty, immediately call `stopForeground(STOP_FOREGROUND_REMOVE)` and `stopSelf()`) (`C5`).
   - Register `ConnectivityManager.registerDefaultNetworkCallback` to sleep when offline and reconnect immediately on network switch; call `stopSelf()` if `buildSubscribeUrl` returns `null` or non-HTTPS; persist `lastId` in SharedPreferences (or use `since=60s` on cold reconnect) and URL-encode topics (`H31`).
   - Track `@Volatile var activeRingCallId: Long = 0L`; remove direct `startActivity(fullIntent)` from `showIncomingCallNotification()`; add `.setContentIntent(fullPending)`; when `CallService.isActive`, post a quiet non-fullscreen notification instead of launching `IncomingCallActivity`; silence `CHANNEL_RING` sound/vibration when `IncomingCallActivity` handles ringing (or use `CallStyle.forIncomingCall` on API 31+); handle `ACTION_DECLINE_CALL` via a non-exported `PendingIntent.getService` action in `PresenceService` that cancels ring notification/activity and calls `nativeDeclineChannelCall(config, channelId, callId)` on a background thread without launching `MainActivity`.
   - Skip JNI inspection for `text`/`call_offer` (or pause duplicate processing) while `MainActivity.isForeground`.
2. `IncomingCallActivity.kt`: override `onNewIntent()`, add 90 s auto-dismiss timeout (removed in `onDestroy`), add `FLAG_KEEP_SCREEN_ON`, respect `AudioManager.ringerMode` and `NotificationManager.currentInterruptionFilter` + `VibrationAttributes.USAGE_RINGTONE` (API 33+) / `AudioAttributes.USAGE_NOTIFICATION_RINGTONE` (API 28–32), cancel ring/notification inside `onDismissSucceeded()` (keep activity open on `onDismissCancelled()`), route "Отклонить" straight to `PresenceService.ACTION_DECLINE_CALL`, verify `PresenceService.activeRingCallId` after registering `cancelReceiver`, convert pixel dimensions to `dp` and apply `WindowInsets` (`systemBars() or displayCutout()`).
3. `QrScannerActivity.kt`: store `cameraProvider`, `preview`, `analysis`; guard `addListener` with `!isFinishing && !isDestroyed`; unbind only `provider.unbind(preview, analysis)` (never `unbindAll()`, `H32`); call `analysis?.clearAnalyzer()` and unbind before `executor.shutdown()` in `onDestroy()`; add `DEFAULT_FRONT_CAMERA` fallback; set `ResolutionSelector` targeting `1280×720`, reuse a single `ByteArray`, crop `PlanarYUVLuminanceSource` to center 60%, throttle to ~100 ms intervals, `buffer.rewind()` inside `try/catch`; convert layout sizes to `dp` + `WindowInsets`.
4. `MainActivity.kt`:
   - Generate an in-process random `internalToken` in `companion object` and attach/verify it on internal `EXTRA_CHANNEL_ACTION`, `EXTRA_LEAVE`, and `EXTRA_OPEN_CHAT` intents (`H34`).
   - Deduplicate `syncPresence(configJson, enabled)` so unchanged config skips SharedPreferences write and `startForegroundService()`.
   - In `onNewIntent`, store `pendingChannelAction = action` and let JS pull via `takeChannelAction()` (mirroring `pendingInvite`).
   - Add `canUseFullScreenIntent()` (API 34+) to wizard permissions & `requestWizardStep("fsi")`; track previously requested permissions in prefs to open app settings when permanently denied; wrap external `startActivity` calls in `try/catch (ActivityNotFoundException)`.
   - Guard `shareApp()` with `AtomicBoolean` + APK length/mtime reuse + `alive` check; use `applicationContext` and `finally { updating.set(false) }` in `installUpdate()`; guard all remaining UI-thread bridge lambdas with `if (!alive) return@runOnUiThread`; accept optional `hostingLan: Boolean = false` in `callStarted` (keep 1-arg overload for compatibility).
   - Remove obsolete `< 28` SDK branches across Kotlin files.

- [ ] **Step 3: Update `AndroidManifest.xml`, `data_extraction_rules.xml`, `themes.xml`, `build.gradle.kts`, and `proguard-rules.pro`**

1. Create `app/gen/android/app/src/main/res/xml/data_extraction_rules.xml` excluding `poigrulkiny_presence.xml` from cloud backup and device transfer.
2. `AndroidManifest.xml`: add `android:allowBackup="false"` and `android:dataExtractionRules="@xml/data_extraction_rules"` on `<application>`, remove unused `CHANGE_WIFI_STATE`.
3. `themes.xml`: change parent to `Theme.AppCompat.DayNight.NoActionBar`.
4. `build.gradle.kts`: remove `com.google.android.material:material` and duplicate `androidx.lifecycle:lifecycle-process`, add `androidResources { localeFilters += listOf("ru", "en") }`, bump `sourceCompatibility`/`targetCompatibility`/`jvmTarget` to Java 11.
5. `proguard-rules.pro`: add explicit `-keepattributes InnerClasses`, `-keep public class io.github.addfsw.poigrulkiny.MainActivity$AndroidBridge { @android.webkit.JavascriptInterface public <methods>; }`, and `-keepclasseswithmembers,includedescriptorclasses class * { native <methods>; }`.

- [ ] **Step 4: Run full workspace verification**

Run:
1. `cargo fmt --check`
2. `cargo clippy --workspace --all-targets -- -D warnings`
3. `cargo test`
4. `node --test app/tests/*.test.cjs`
5. If Android target/Gradle is installed locally, run Android check / Gradle `:app:compileUniversalReleaseKotlin`; otherwise verify Kotlin syntax/imports carefully.
Expected: All Rust and JS checks PASS with 0 errors and 0 warnings.

- [ ] **Step 5: Commit**

```powershell
git add app/gen/android/
git commit -m "fix(android): fix PresenceService crashes/races, CallAudio/Camera/QR bugs, reduce APK size"
```

---

## Plan Self-Review Notes

- **Spec coverage:** Every item in Spec §5 (1-on-1 chats, Telegram-style `#ch-call-stage` + PiP + collapsed bar, PTT override, glare/collision handling, legacy compatibility), §6 (`C1–C5`, `H1–H34`, and all listed M/L fixes across `proto`, `nat`, `server`, `client`, `app`, `ui`, `android`), and §7 (video/audio/backend/UI/Android/build optimizations) maps cleanly to Tasks 1–10.
- **Interface consistency:** Verified cross-task contracts: `vwf_nat::http_client_https_only()` (Task 1 → Task 6), `HostRendezvous::subscribe_changes()` (Task 1 → Task 6 → Task 7), `I420::from_planes -> Option<I420>` & `android::is_active()` (Task 5 → Task 6), `storage::write_private_atomic` & `begin_direct_tx_override`/`restore_direct_tx_override` (Task 6 → Task 7), `PresenceConfig.device_id` (Task 7 → Task 6 `android.rs` → Task 10 `PresenceService.kt`), `window.DirectCallHost` / `window.onDirectCallUpdate` (Task 8 → Task 9), `nativeDeclineChannelCall` & `callStarted(title, hostingLan)` (Task 6 & Task 8 → Task 10).
- **Review Focus:** All 5 high-risk failure modes are pinned with concrete tests in Tasks 1–9.
