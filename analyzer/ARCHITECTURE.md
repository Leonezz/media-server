# YAMS Analyzer Architecture

This document is the single source of truth for the crate boundaries, state ownership, registry injection, and data-flow invariants of `yams-analyzer`.

## 1. Four-Layer One-Way Dependency DAG

Every crate in `analyzer/` sits on a strict directed acyclic graph. Lower layers never depend on upper layers, and sibling renderers (`gpui`, future `tui`, `cli`) never depend on each other:

```
  wire-codec / codec-* / formats/* / client-*
                     ▲
                     │
               analyzer-core        (Fact model, Schema/FieldRegistry, Projection, Filter, WireInspect glue)
                ▲         ▲
                │         │
       analyzer-decode    analyzer-live   (Runtime adapters: OpenH264 pixel decode, live capture workers)
                ▲         ▲
                 \       /
               analyzer-app         (Pure Rust Sans-I/O engine: SessionState, AppCommand, AppEffect, AppEvent)
                     ▲
                     │
       analyzer-gpui / (future analyzer-tui) / analyzer-cli
```

Rules:
- `analyzer-core` owns immutable/append-only stream facts (`AnalysisSession`), schema metadata (`FieldRegistry`), projections (`LineageStack`, `TimelineModel`, `StageDataKind`, `ViewTarget`, `SemanticAction`), and deterministic query evaluation (`FilterExpr`). It has zero UI, async runtime, or pixel-decoder dependencies.
- `analyzer-app` is pure Rust (`analyzer-core` + `serde` + `tracing` only; zero GPUI, Tokio, OpenH264, or native OS dependencies). It owns multi-session workspace state, selection/navigation history, A/B sync linking, match stepping, filter/search, and emits `Vec<AppEffect>` for adapters to execute asynchronously.
- `analyzer-gpui` (and any future `analyzer-tui`) only binds `AppServices` (`CommandDispatcher`), reactive stores (`EngineStore`, `ViewportStore`), injected presenters (`PresenterRegistry`), dockable panel shells (`panels/`), and layout (`layout/workbench.rs`).

## 2. Four-Tier State Ownership

1. **Fact Model (`analyzer-core`)**:
   - `AnalysisSession` (tracks, frames, sub-units, packets with M:N `frame_id` + `extra_frame_ids`, signaling, `ProtocolStateEvent`, diagnostics, summary).
   - Updated strictly by ingest/live accumulators, read-only to UI.
2. **Engine / Headless Workspace State (`analyzer-app`)**:
   - Multi-session slots (`SessionSlot`: Primary / Secondary), `SessionState` (`anchor`, `layer_role`, `nav_history`, `sync_link`, `filter_input`, `filter_matches`, `filter_match_cursor`, `inspector_mode`, `timeline_axis`, `watch_snapshot`, active task generations `DecodeGen` / `TaskId`).
   - Mutated exclusively via `WorkspaceEngine::reduce(&mut self, AppCommand) -> Vec<AppEffect>` and `WorkspaceEngine::apply_event(&mut self, AppEvent)`.
3. **Ephemeral UI / Viewport State (`analyzer-gpui::stores::ViewportStore`)**:
   - Local pixel zoom (`pixel_zoom`), transient pixel hover probe, pending `ScrollRequest` consumption, `OverlayState` (command palette / modal visibility), drag-splitter positions. Never leaks into `analyzer-app` or `analyzer-core`.
4. **Effect & Render Caches (`EngineStore` / adapters)**:
   - Decoded RGBA frame handles (`DecodedFrame`, `gpui::RenderImage`) keyed by `(SessionId, FrameId, DecodeGen)`, in-flight `TaskId` cancellation guards so stale async completions are dropped safely.

## 3. Double Registry Injection

To scale codecs, protocols, fields, stage views, and inspector lenses without `match` sprawl inside UI shells:

1. **Data Field & Query Schema (`analyzer-core::schema::FieldRegistry`)**:
   - Static descriptors for built-in attributes (`frame.*`, `track.*`, `packet.*`, `signaling.*`) with types (`Int`, `Bool`, `Str`, `Enum`, `Timestamp`), category, human description, and autocomplete suggestions (`suggest(prefix)`).
   - Dynamic `syntax.<node_path>` fallback that resolves directly against the active `InspectView`'s `SyntaxTree::find_by_path(...)` values, enabling arbitrary protocol syntax filtering (`syntax.sps.pic_width_in_mbs_minus1 > 60`) with zero hardcoded UI logic.
2. **UI Composition Stack (`Layout -> Zone Slots -> Base Presenters -> Contributors / Style Rules`)**:
   - **Zone Slot Contracts (`analyzer-gpui/src/slots/`)**:
     - `LaneSlot` (Zone 1 Timeline lanes sharing the time/frame x-axis)
     - `RowSlot` (Zone 2 List rows with uniform header + collapsible sub-rows)
     - `StageShell` (Zone 3 Stage container with `HeaderLeft`, `HeaderRight`, layered `Overlay`, and `Footer` slots)
   - **UI Presenter & Extension Registry (`analyzer-gpui::presenters::PresenterRegistry`)**:
     - Installed once at startup as a `gpui::Global` (`PresenterRegistry::install_defaults(cx)`).
     - Maps `StageDataKind` (`"video"`, `"audio"`, `"config"`, `"signaling"`, `"telemetry"`, `"flow"`) -> `StagePresenter`, `InspectorDataMode` (`HexAscii`, `RawText`, `BitLens`) -> `InspectorPresenter`, plus composable `TimelineLanePresenter`s (`video_bars`, `status_band`, `audio_pulses`, `event_pins`).
     - Supports **composition over inheritance**:
       - `VisualStyleRule` / `VisualStyleResolver`: cross-zone color & badge overrides by `FrameKind` / `SubUnitKind` / `InspectTarget` without editing panels.
       - `StageContributor`: injects localized widgets into `StageShell` slots without subclassing base `StagePresenter`s.

## 4. Sans-I/O Command / Effect / Event Loop & Adapters

UI interactions never spawn Tokio tasks or run decoders inside panel views:

```
  Panel / Keybinding
     │  AppCommand
     ▼
  AppServices::dispatch ──▶ EngineStore ──▶ WorkspaceEngine::reduce(&mut state, cmd)
                                                   │
                                      Vec<AppEffect> (DecodeFrame, OpenFileDialog,
                                                      StartLiveCapture, ExportReport, ...)
                                                   ▼
                                         EngineStore Effect Runner
                                      (analyzer-decode / analyzer-live / IO)
                                                   │  AppEvent (stamped with TaskId / DecodeGen)
                                                   ▼
                                         WorkspaceEngine::apply_event(&mut state, ev)
```

Generation tokens (`DecodeGen`, `TaskId`) live inside `SessionState` and accompany every asynchronous effect/event, guaranteeing stale decode results or slow probes never overwrite newer selections.

## 5. Multi-Dimensional Modeling & Extension Recipes

- **M:N Packet ↔ Frame Relations**: `PacketRecord::all_frame_ids()` yields `frame_id` followed by `extra_frame_ids`, handling both fragmentation (FU-A: multiple packets -> 1 frame) and aggregation (STAP-A / OBU / superframe: 1 packet -> multiple frames).
- **Multi-Clock Alignment**: `ClockDomain` (`ArrivalMicros`, `RtpClock { clock_rate }`, `MediaPts { timescale }`, `FrameIndex`) and `TimelineAxisMode` allow cross-layer alignment across transport arrival, RTP timestamps, and presentation PTS.
- **Protocol State & Cross-View Navigation**: `ProtocolStateEvent` records ICE/DTLS/RTMP/RTSP transitions in `AnalysisSession::state_events`. `ViewTarget` and `SemanticAction` (`actions_for_syntax_node`) let any `SyntaxNode` emit contextual jump actions (e.g. jump to referenced SPS/PPS, jump to byte offset, filter matching stream/SSRC).
- **A/B Comparison (`SyncLink`)**: `SessionSlot::Primary` and `SessionSlot::Secondary` support lockstep navigation across `SyncMode::{Pts, Dts, FrameIndex, ArrivalUs}`.

### Extension Recipe: Adding a New Codec / Field / Stage View

1. **Codec / Wire Parsing**: Implement `WireInspect` in `codec-*` or `formats/*` and wire into `analyzer-core::inspect`.
2. **Schema Fields**: Add static descriptors to `FieldRegistry::builtin()` in `analyzer-core::schema` if queryable metadata isn't already exposed via `syntax.<path>`.
3. **Stage Projection & Presenter**: Extend `StageDataKind` if a genuinely new media family is added, then implement `StagePresenter` in `analyzer-gpui/src/presenters/stage/` and register it in `PresenterRegistry::install_defaults`.
