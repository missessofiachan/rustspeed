# `rustspeed` UI & Interaction Design Specification

Authoritative visual and interaction design reference for `rustspeed-gui` (`egui` / `eframe`).

## Visual Palette (Dracula-Inspired Trans Pride)

- **Panel Background**: Dracula `rgb(40, 42, 54)`
- **Card / Group Fill**: `rgb(52, 55, 70)` with `1px` border `rgb(98, 114, 164)`; text fields and sparkline use `rgb(33, 34, 44)`
- **Interactive Controls**: Inactive `rgb(68, 71, 90)`, Hovered `rgb(82, 87, 108)`, Selection `rgb(50, 105, 160)` with pink `rgb(245, 169, 184)` stroke
- **Pride Accents**: Blue `rgb(91, 206, 250)`, pink `rgb(245, 169, 184)`, and white, including the five-stripe header
- **Semantic Status Accents**:
  - **Active / Hooked**: Emerald `rgb(34, 197, 94)` (button fill `rgb(20, 83, 45)`)
  - **Paused / Idle**: Muted Slate `rgb(148, 163, 184)`
  - **Slow-Mo (`< 1.0x`)**: Sky Cyan `rgb(56, 189, 248)` (button fill `rgb(12, 74, 110)`)
  - **Turbo Hold**: Violet `rgb(192, 132, 252)` (button fill `rgb(88, 28, 135)`)
  - **Warning / Unhooked**: Amber `rgb(251, 191, 36)` (stroke `rgb(245, 158, 11)`)
  - **Destructive / Unhook Action**: Soft Coral `rgb(248, 113, 113)`

## Layout & Interaction Principles

1. **Single-Column Compact Window**: Default `470x660` (`min 410x500`), vertical scroll, `8x6` item spacing.
2. **At-a-Glance Telemetry First**:
   - Top header displays live mode badge (`PAUSED`, `ACTIVE`, `TURBO HOLD`, `SLOW-MO HOLD`) and `Always on Top` pin.
   - Telemetry card lists attached processes (`PRIMARY` and `CONTAINER` tags), per-process `Unhook`/`Rehook`, log-scaled progress bar (`0.05x..=20.0x` so `1.0x` sits near center), and rolling live-vs-target speed sparkline. Additional process telemetry and bulk actions are available in `Process details`.
3. **Zero-Friction Speed Control**:
   - Full-width `40px`-tall primary toggle button.
   - Logarithmic slider (`0.05x..=20.0x`, unclamped up to `50.0x`), fine step buttons, and 5 equal-width preset buttons.
4. **Collapsible Secondary Panels**:
   - Keep `Advanced Options`, `Saved Game Profiles` and `Global Hotkeys & Hold Modes` inside `CollapsingHeader`s so primary gameplay controls remain visible without scrolling. Safety warnings remain visible when relevant.
5. **Safe Rebinding & Hold Semantics**:
   - Momentary hold modes (`HoldTurbo`, `HoldSlowMo`) never overwrite saved per-game profiles.
   - `Esc` cancels active key capture; `Backspace`/`Delete` unbinds (`0`); `MouseLeft`/`MouseRight` are ignored during capture.
